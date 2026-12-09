//! `.forgabackup` file format (Nest `backup-format.ts` / `backup-file.ts`), version 1.
//!
//! Layout: `"FORGABAK" | u32 header length | header JSON | frames`.
//! Each frame is at most 1 MiB: `u32` (bit 31 = last, bits 0–30 = length) then plain data, or when encrypted
//! nonce (12) + ciphertext + GCM tag (16). AAD binds the SHA-256 of the header bytes, the frame index and the
//! last-frame flag. Payload entries: `u16 name | name | (u32 len + data)* | u32 0`, ended by empty name;
//! `checksums.json` is last among named entries.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use unicode_normalization::UnicodeNormalization;

pub const MAGIC: &[u8] = b"FORGABAK";
pub const FORMAT_VERSION: u32 = 1;
pub const CHUNK_SIZE: usize = 1024 * 1024;
const FINAL: u32 = 0x8000_0000;
const MAX_HEADER: usize = 64 * 1024;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
const KEY_CHECK_MSG: &[u8] = b"forga-backup key check";
const PASSPHRASE_ID_SALT: &[u8] = b"forga-backup passphrase id";

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ScryptParams {
    #[serde(rename = "N")]
    pub n: u32,
    pub r: u32,
    pub p: u32,
}

pub const DEFAULT_SCRYPT: ScryptParams = ScryptParams {
    n: 1 << 17,
    r: 8,
    p: 1,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupEncryption {
    pub cipher: String,
    pub kdf: String,
    pub chunk_size: usize,
    #[serde(rename = "N")]
    pub n: u32,
    pub r: u32,
    pub p: u32,
    pub salt: String,
    pub key_check: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupFileHeader {
    pub format: u32,
    pub app: String,
    pub app_version: String,
    pub instance: String,
    pub instance_id: String,
    pub created_at: String,
    pub trigger: String,
    pub passphrase_id: Option<String>,
    pub encryption: Option<BackupEncryption>,
}

#[derive(Debug, Clone)]
pub struct BackupError {
    pub code: String,
    pub detail: Option<String>,
}

impl BackupError {
    pub fn new(code: impl Into<String>, detail: impl Into<Option<String>>) -> Self {
        Self {
            code: code.into(),
            detail: detail.into(),
        }
    }

    pub fn coded(code: &'static str) -> Self {
        Self::new(code, None)
    }

    pub fn corrupt(detail: impl Into<String>) -> Self {
        Self::new("backup.corrupt", Some(detail.into()))
    }
}

impl std::fmt::Display for BackupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.detail {
            Some(d) => write!(f, "{}: {d}", self.code),
            None => write!(f, "{}", self.code),
        }
    }
}

impl std::error::Error for BackupError {}

fn log_n(n: u32) -> Result<u8, BackupError> {
    if n == 0 || !n.is_power_of_two() {
        return Err(BackupError::corrupt("scrypt parameters"));
    }
    Ok(n.trailing_zeros() as u8)
}

fn derive_key(passphrase: &str, salt: &[u8], params: ScryptParams) -> Result<[u8; 32], BackupError> {
    let normalized: String = passphrase.nfc().collect();
    let log_n = log_n(params.n)?;
    let scrypt_params = scrypt::Params::new(log_n, params.r, params.p, 32)
        .map_err(|_| BackupError::corrupt("scrypt parameters"))?;
    let mut key = [0u8; 32];
    scrypt::scrypt(normalized.as_bytes(), salt, &scrypt_params, &mut key)
        .map_err(|_| BackupError::corrupt("scrypt failed"))?;
    Ok(key)
}

fn key_check(key: &[u8; 32]) -> String {
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(KEY_CHECK_MSG);
    B64.encode(&mac.finalize().into_bytes()[..16])
}

/// Fingerprint of a passphrase (e.g. `3F9AC21B`).
pub fn passphrase_id(passphrase: &str, params: ScryptParams) -> Result<String, BackupError> {
    let hash = derive_key(passphrase, PASSPHRASE_ID_SALT, params)?;
    let mut mac = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(&hash).expect("HMAC accepts any key length");
    mac.update(b"id");
    Ok(hex::encode(mac.finalize().into_bytes())[..8].to_uppercase())
}

pub struct NewHeader {
    pub header: BackupFileHeader,
    pub key: Option<[u8; 32]>,
}

/// Prepares the header and key of a new backup file.
pub fn new_header(
    fields: HeaderFields<'_>,
    passphrase: Option<&str>,
    params: ScryptParams,
) -> Result<NewHeader, BackupError> {
    if passphrase.is_none() {
        return Ok(NewHeader {
            header: BackupFileHeader {
                format: FORMAT_VERSION,
                app: "f.orga".into(),
                app_version: fields.app_version.into(),
                instance: fields.instance.into(),
                instance_id: fields.instance_id.into(),
                created_at: fields.created_at.into(),
                trigger: fields.trigger.into(),
                passphrase_id: None,
                encryption: None,
            },
            key: None,
        });
    }
    let passphrase = passphrase.unwrap();
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let key = derive_key(passphrase, &salt, params)?;
    let encryption = BackupEncryption {
        cipher: "aes-256-gcm".into(),
        kdf: "scrypt".into(),
        chunk_size: CHUNK_SIZE,
        n: params.n,
        r: params.r,
        p: params.p,
        salt: B64.encode(salt),
        key_check: key_check(&key),
    };
    Ok(NewHeader {
        header: BackupFileHeader {
            format: FORMAT_VERSION,
            app: "f.orga".into(),
            app_version: fields.app_version.into(),
            instance: fields.instance.into(),
            instance_id: fields.instance_id.into(),
            created_at: fields.created_at.into(),
            trigger: fields.trigger.into(),
            passphrase_id: fields.passphrase_id.map(str::to_string),
            encryption: Some(encryption),
        },
        key: Some(key),
    })
}

pub struct HeaderFields<'a> {
    pub app_version: &'a str,
    pub instance: &'a str,
    pub instance_id: &'a str,
    pub created_at: &'a str,
    pub trigger: &'a str,
    pub passphrase_id: Option<&'a str>,
}

pub fn encode_header(header: &BackupFileHeader) -> Result<Vec<u8>, BackupError> {
    let json = serde_json::to_vec(header).map_err(|e| BackupError::corrupt(e.to_string()))?;
    let mut out = Vec::with_capacity(MAGIC.len() + 4 + json.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(json.len() as u32).to_be_bytes());
    out.extend_from_slice(&json);
    Ok(out)
}

fn additional_data(header_hash: &[u8; 32], index: u64, final_frame: bool) -> [u8; 41] {
    let mut data = [0u8; 41];
    data[..32].copy_from_slice(header_hash);
    data[32..40].copy_from_slice(&index.to_be_bytes());
    data[40] = if final_frame { 1 } else { 0 };
    data
}

struct FrameWriter {
    file: tokio::fs::File,
    key: Option<[u8; 32]>,
    header_hash: [u8; 32],
    pending: Vec<u8>,
    index: u64,
}

impl FrameWriter {
    fn new(file: tokio::fs::File, header_bytes: &[u8], key: Option<[u8; 32]>) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(header_bytes);
        Self {
            file,
            key,
            header_hash: hasher.finalize().into(),
            pending: Vec::new(),
            index: 0,
        }
    }

    async fn write_all(&mut self, data: &[u8]) -> Result<(), BackupError> {
        self.pending.extend_from_slice(data);
        while self.pending.len() >= CHUNK_SIZE {
            let chunk: Vec<u8> = self.pending.drain(..CHUNK_SIZE).collect();
            self.emit(&chunk, false).await?;
        }
        Ok(())
    }

    async fn finish(mut self) -> Result<(), BackupError> {
        let rest = std::mem::take(&mut self.pending);
        self.emit(&rest, true).await?;
        self.file.flush().await.map_err(|e| BackupError::new("backup.targetNotWritable", Some(e.to_string())))?;
        self.file.sync_all().await.map_err(|e| BackupError::new("backup.targetNotWritable", Some(e.to_string())))?;
        Ok(())
    }

    async fn emit(&mut self, data: &[u8], final_frame: bool) -> Result<(), BackupError> {
        let word = (data.len() as u32) | if final_frame { FINAL } else { 0 };
        let mut frame = Vec::with_capacity(4 + data.len() + if self.key.is_some() { NONCE_LEN + TAG_LEN } else { 0 });
        frame.extend_from_slice(&word.to_be_bytes());
        if let Some(key) = &self.key {
            let mut nonce = [0u8; NONCE_LEN];
            rand::thread_rng().fill_bytes(&mut nonce);
            let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| BackupError::corrupt("cipher"))?;
            let aad = additional_data(&self.header_hash, self.index, final_frame);
            let sealed = cipher
                .encrypt(
                    Nonce::from_slice(&nonce),
                    Payload {
                        msg: data,
                        aad: &aad,
                    },
                )
                .map_err(|_| BackupError::corrupt("encrypt"))?;
            let (ciphertext, tag) = sealed.split_at(sealed.len().saturating_sub(TAG_LEN));
            frame.extend_from_slice(&nonce);
            frame.extend_from_slice(ciphertext);
            frame.extend_from_slice(tag);
        } else {
            frame.extend_from_slice(data);
        }
        self.file
            .write_all(&frame)
            .await
            .map_err(|e| BackupError::new("backup.targetNotWritable", Some(e.to_string())))?;
        self.index += 1;
        Ok(())
    }
}

pub struct PayloadWriter {
    frames: FrameWriter,
    pub checksums: HashMap<String, Checksum>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checksum {
    pub sha256: String,
    pub size: u64,
}

impl PayloadWriter {
    fn new(frames: FrameWriter) -> Self {
        Self {
            frames,
            checksums: HashMap::new(),
        }
    }

    async fn write_raw(&mut self, data: &[u8]) -> Result<(), BackupError> {
        self.frames.write_all(data).await
    }

    pub async fn entry_bytes(&mut self, name: &str, data: &[u8]) -> Result<(), BackupError> {
        let name_bytes = name.as_bytes();
        let mut head = Vec::with_capacity(2 + name_bytes.len());
        head.extend_from_slice(&(name_bytes.len() as u16).to_be_bytes());
        head.extend_from_slice(name_bytes);
        self.write_raw(&head).await?;
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut offset = 0;
        while offset < data.len() {
            let end = (offset + CHUNK_SIZE).min(data.len());
            let chunk = &data[offset..end];
            hasher.update(chunk);
            size += chunk.len() as u64;
            let mut segment = Vec::with_capacity(4 + chunk.len());
            segment.extend_from_slice(&(chunk.len() as u32).to_be_bytes());
            segment.extend_from_slice(chunk);
            self.write_raw(&segment).await?;
            offset = end;
        }
        self.write_raw(&0u32.to_be_bytes()).await?;
        self.checksums.insert(
            name.to_string(),
            Checksum {
                sha256: hex::encode(hasher.finalize()),
                size,
            },
        );
        Ok(())
    }

    pub async fn entry_reader<R: AsyncRead + Unpin>(
        &mut self,
        name: &str,
        mut reader: R,
    ) -> Result<(), BackupError> {
        let name_bytes = name.as_bytes();
        let mut head = Vec::with_capacity(2 + name_bytes.len());
        head.extend_from_slice(&(name_bytes.len() as u16).to_be_bytes());
        head.extend_from_slice(name_bytes);
        self.write_raw(&head).await?;
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = reader
                .read(&mut buf)
                .await
                .map_err(|e| BackupError::new("backup.dumpFailed", Some(e.to_string())))?;
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            hasher.update(chunk);
            size += n as u64;
            let mut segment = Vec::with_capacity(4 + n);
            segment.extend_from_slice(&(n as u32).to_be_bytes());
            segment.extend_from_slice(chunk);
            self.write_raw(&segment).await?;
        }
        self.write_raw(&0u32.to_be_bytes()).await?;
        self.checksums.insert(
            name.to_string(),
            Checksum {
                sha256: hex::encode(hasher.finalize()),
                size,
            },
        );
        Ok(())
    }

    pub async fn finish(mut self) -> Result<(), BackupError> {
        let json = serde_json::to_vec(&self.checksums).map_err(|e| BackupError::corrupt(e.to_string()))?;
        self.entry_bytes("checksums.json", &json).await?;
        self.write_raw(&0u16.to_be_bytes()).await?;
        self.frames.finish().await
    }
}

/// Opens a `.part` writer for `path` (header already written). Caller fills entries then [`finish_backup_file`].
pub async fn begin_backup_file(
    path: &Path,
    header: &BackupFileHeader,
    key: Option<[u8; 32]>,
) -> Result<(PathBuf, PayloadWriter), BackupError> {
    let part = PathBuf::from(format!("{}.part", path.display()));
    let header_bytes = encode_header(header)?;
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts
        .open(&part)
        .await
        .map_err(|e| BackupError::new("backup.targetNotWritable", Some(e.to_string())))?;
    file.write_all(&header_bytes)
        .await
        .map_err(|e| BackupError::new("backup.targetNotWritable", Some(e.to_string())))?;
    file.flush()
        .await
        .map_err(|e| BackupError::new("backup.targetNotWritable", Some(e.to_string())))?;
    drop(file);
    let file = tokio::fs::OpenOptions::new()
        .append(true)
        .open(&part)
        .await
        .map_err(|e| BackupError::new("backup.targetNotWritable", Some(e.to_string())))?;
    Ok((part, PayloadWriter::new(FrameWriter::new(file, &header_bytes, key))))
}

/// Finishes entries, syncs and renames `part` → `path`. Removes `part` on failure.
pub async fn finish_backup_file(path: &Path, part: PathBuf, writer: PayloadWriter) -> Result<u64, BackupError> {
    let result = async {
        writer.finish().await?;
        let meta = tokio::fs::metadata(&part)
            .await
            .map_err(|e| BackupError::new("backup.targetNotWritable", Some(e.to_string())))?;
        tokio::fs::rename(&part, path)
            .await
            .map_err(|e| BackupError::new("backup.targetNotWritable", Some(e.to_string())))?;
        Ok(meta.len())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&part).await;
    }
    result
}

/// Writes a backup as `<path>.part`, renames on success. Returns size in bytes.
pub async fn write_backup_file(
    path: &Path,
    header: &BackupFileHeader,
    key: Option<[u8; 32]>,
    entries: Vec<(String, Vec<u8>)>,
) -> Result<u64, BackupError> {
    let (part, mut writer) = match begin_backup_file(path, header, key).await {
        Ok(v) => v,
        Err(e) => return Err(e),
    };
    let result = async {
        for (name, data) in &entries {
            writer.entry_bytes(name, data).await?;
        }
        finish_backup_file(path, part.clone(), writer).await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&part).await;
    }
    result
}

/// Header of a backup file without reading the rest; `None` for other files.
pub async fn read_file_header(path: &Path) -> Option<Value> {
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let mut start = [0u8; 12];
    file.read_exact(&mut start).await.ok()?;
    if &start[..8] != MAGIC {
        return None;
    }
    let length = u32::from_be_bytes([start[8], start[9], start[10], start[11]]) as usize;
    if !(2..=MAX_HEADER).contains(&length) {
        return None;
    }
    let mut json = vec![0u8; length];
    file.read_exact(&mut json).await.ok()?;
    let header: Value = serde_json::from_slice(&json).ok()?;
    (header.get("app").and_then(Value::as_str) == Some("f.orga")).then_some(header)
}

struct ByteReader<R> {
    inner: R,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
}

impl<R: AsyncRead + Unpin> ByteReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            pos: 0,
            eof: false,
        }
    }

    async fn fill(&mut self, need: usize) -> Result<(), BackupError> {
        while self.buf.len().saturating_sub(self.pos) < need && !self.eof {
            let mut chunk = vec![0u8; 256 * 1024];
            let n = self
                .inner
                .read(&mut chunk)
                .await
                .map_err(|e| BackupError::corrupt(e.to_string()))?;
            if n == 0 {
                self.eof = true;
                break;
            }
            if self.pos > 0 {
                self.buf.drain(..self.pos);
                self.pos = 0;
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
        Ok(())
    }

    async fn read_exact(&mut self, count: usize) -> Result<Option<Vec<u8>>, BackupError> {
        self.fill(count).await?;
        let available = self.buf.len() - self.pos;
        if available < count {
            return Ok(None);
        }
        let out = self.buf[self.pos..self.pos + count].to_vec();
        self.pos += count;
        Ok(Some(out))
    }

    async fn at_end(&mut self) -> Result<bool, BackupError> {
        self.fill(1).await?;
        Ok(self.buf.len() == self.pos)
    }
}

async fn read_header_bytes<R: AsyncRead + Unpin>(
    reader: &mut ByteReader<R>,
) -> Result<(BackupFileHeader, Vec<u8>), BackupError> {
    let magic = reader
        .read_exact(MAGIC.len())
        .await?
        .ok_or_else(|| BackupError::coded("backup.notABackup"))?;
    if magic.as_slice() != MAGIC {
        return Err(BackupError::coded("backup.notABackup"));
    }
    let length_bytes = reader
        .read_exact(4)
        .await?
        .ok_or_else(|| BackupError::corrupt("header length"))?;
    let length = u32::from_be_bytes([length_bytes[0], length_bytes[1], length_bytes[2], length_bytes[3]]) as usize;
    if !(2..=MAX_HEADER).contains(&length) {
        return Err(BackupError::corrupt("header length"));
    }
    let json = reader
        .read_exact(length)
        .await?
        .ok_or_else(|| BackupError::corrupt("header truncated"))?;
    let header: BackupFileHeader =
        serde_json::from_slice(&json).map_err(|_| BackupError::corrupt("header not readable"))?;
    if header.format != FORMAT_VERSION || header.app != "f.orga" {
        return Err(BackupError::coded("backup.unknownFormat"));
    }
    let mut bytes = Vec::with_capacity(MAGIC.len() + 4 + json.len());
    bytes.extend_from_slice(&magic);
    bytes.extend_from_slice(&length_bytes);
    bytes.extend_from_slice(&json);
    Ok((header, bytes))
}

/// Opened backup: decrypted payload chunks via [`OpenedBackup::next_chunk`].
pub struct OpenedBackup<R: AsyncRead + Unpin> {
    pub header: BackupFileHeader,
    reader: ByteReader<R>,
    key: Option<[u8; 32]>,
    header_hash: [u8; 32],
    chunk_size: usize,
    index: u64,
    done: bool,
    pending: Vec<u8>,
}

impl<R: AsyncRead + Unpin> OpenedBackup<R> {
    pub async fn open(source: R, passphrase: Option<&str>) -> Result<Self, BackupError> {
        let mut reader = ByteReader::new(source);
        let (header, bytes) = read_header_bytes(&mut reader).await?;
        let mut key = None;
        let mut chunk_size = CHUNK_SIZE;
        if let Some(encryption) = &header.encryption {
            let passphrase = passphrase.ok_or_else(|| BackupError::coded("backup.passphraseRequired"))?;
            if encryption.cipher != "aes-256-gcm" || encryption.kdf != "scrypt" || encryption.chunk_size > CHUNK_SIZE * 16 {
                return Err(BackupError::coded("backup.unknownFormat"));
            }
            if encryption.n > (1 << 20) || encryption.r > 32 || encryption.p > 16 {
                return Err(BackupError::corrupt("scrypt parameters"));
            }
            let salt = B64
                .decode(&encryption.salt)
                .map_err(|_| BackupError::corrupt("salt"))?;
            let derived = derive_key(
                passphrase,
                &salt,
                ScryptParams {
                    n: encryption.n,
                    r: encryption.r,
                    p: encryption.p,
                },
            )?;
            let expected = B64
                .decode(&encryption.key_check)
                .map_err(|_| BackupError::corrupt("keyCheck"))?;
            let actual = B64.decode(key_check(&derived)).unwrap_or_default();
            if expected.len() != actual.len() || !bool::from(expected.ct_eq(&actual)) {
                return Err(BackupError::coded("backup.wrongPassphrase"));
            }
            key = Some(derived);
            chunk_size = encryption.chunk_size;
        }
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        Ok(Self {
            header,
            reader,
            key,
            header_hash: hasher.finalize().into(),
            chunk_size,
            index: 0,
            done: false,
            pending: Vec::new(),
        })
    }

    async fn next_frame(&mut self) -> Result<Option<Vec<u8>>, BackupError> {
        if self.done {
            return Ok(None);
        }
        let word_bytes = self
            .reader
            .read_exact(4)
            .await?
            .ok_or_else(|| BackupError::corrupt("file truncated"))?;
        let word = u32::from_be_bytes([word_bytes[0], word_bytes[1], word_bytes[2], word_bytes[3]]);
        let final_frame = (word & FINAL) != 0;
        let length = (word & !FINAL) as usize;
        if length > self.chunk_size {
            return Err(BackupError::corrupt("frame too large"));
        }
        let data = if let Some(key) = &self.key {
            let nonce = self
                .reader
                .read_exact(NONCE_LEN)
                .await?
                .ok_or_else(|| BackupError::corrupt("file truncated"))?;
            let encrypted = self
                .reader
                .read_exact(length)
                .await?
                .ok_or_else(|| BackupError::corrupt("file truncated"))?;
            let tag = self
                .reader
                .read_exact(TAG_LEN)
                .await?
                .ok_or_else(|| BackupError::corrupt("file truncated"))?;
            let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| BackupError::corrupt("cipher"))?;
            let aad = additional_data(&self.header_hash, self.index, final_frame);
            let mut sealed = encrypted;
            sealed.extend_from_slice(&tag);
            cipher
                .decrypt(
                    Nonce::from_slice(&nonce),
                    Payload {
                        msg: &sealed,
                        aad: &aad,
                    },
                )
                .map_err(|_| BackupError::corrupt(format!("frame {} changed", self.index)))?
        } else {
            self.reader
                .read_exact(length)
                .await?
                .ok_or_else(|| BackupError::corrupt("file truncated"))?
        };
        self.index += 1;
        if final_frame {
            if !self.reader.at_end().await? {
                return Err(BackupError::corrupt("data after the end"));
            }
            self.done = true;
        }
        Ok(Some(data))
    }

    pub async fn read_payload_bytes(&mut self, count: usize) -> Result<Option<Vec<u8>>, BackupError> {
        while self.pending.len() < count {
            match self.next_frame().await? {
                Some(chunk) if !chunk.is_empty() => self.pending.extend_from_slice(&chunk),
                Some(_) => {}
                None => break,
            }
        }
        if self.pending.len() < count {
            return Ok(None);
        }
        let out = self.pending.drain(..count).collect();
        Ok(Some(out))
    }
}

pub trait EntrySink {
    fn write(&mut self, chunk: &[u8]) -> Result<(), BackupError>;
    fn end(&mut self) -> Result<(), BackupError>;
}

pub struct BufferSink {
    limit: usize,
    data: Vec<u8>,
}

impl BufferSink {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            data: Vec::new(),
        }
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn into_data(self) -> Vec<u8> {
        self.data
    }
}

impl EntrySink for BufferSink {
    fn write(&mut self, chunk: &[u8]) -> Result<(), BackupError> {
        if self.data.len() + chunk.len() > self.limit {
            return Err(BackupError::corrupt("entry too large"));
        }
        self.data.extend_from_slice(chunk);
        Ok(())
    }

    fn end(&mut self) -> Result<(), BackupError> {
        Ok(())
    }
}

pub struct DiscardSink;

impl EntrySink for DiscardSink {
    fn write(&mut self, _chunk: &[u8]) -> Result<(), BackupError> {
        Ok(())
    }
    fn end(&mut self) -> Result<(), BackupError> {
        Ok(())
    }
}

/// Reads payload entries and hands each to a sink; checks checksums.
pub async fn read_payload<R, F>(
    opened: &mut OpenedBackup<R>,
    mut sink_for: F,
) -> Result<HashMap<String, Checksum>, BackupError>
where
    R: AsyncRead + Unpin,
    F: FnMut(&str) -> Result<Box<dyn EntrySink + Send>, BackupError>,
{
    let mut computed: HashMap<String, Checksum> = HashMap::new();
    let mut stored: Option<HashMap<String, Checksum>> = None;
    loop {
        let head = opened
            .read_payload_bytes(2)
            .await?
            .ok_or_else(|| BackupError::corrupt("payload truncated"))?;
        let name_length = u16::from_be_bytes([head[0], head[1]]) as usize;
        if name_length == 0 {
            break;
        }
        let name_bytes = opened
            .read_payload_bytes(name_length)
            .await?
            .ok_or_else(|| BackupError::corrupt("payload truncated"))?;
        let name = String::from_utf8(name_bytes).map_err(|_| BackupError::corrupt("entry name"))?;
        if computed.contains_key(&name) || stored.is_some() {
            return Err(BackupError::corrupt(format!("unexpected entry {name}")));
        }
        let is_checksums = name == "checksums.json";
        let mut checksums_sink = if is_checksums {
            Some(BufferSink::new(1024 * 1024))
        } else {
            None
        };
        let mut owned_sink = if is_checksums {
            None
        } else {
            Some(sink_for(&name)?)
        };
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        loop {
            let length_bytes = opened
                .read_payload_bytes(4)
                .await?
                .ok_or_else(|| BackupError::corrupt("payload truncated"))?;
            let length = u32::from_be_bytes([length_bytes[0], length_bytes[1], length_bytes[2], length_bytes[3]]) as usize;
            if length == 0 {
                break;
            }
            let data = opened
                .read_payload_bytes(length)
                .await?
                .ok_or_else(|| BackupError::corrupt("payload truncated"))?;
            hasher.update(&data);
            size += data.len() as u64;
            if let Some(sink) = &mut checksums_sink {
                sink.write(&data)?;
            } else if let Some(sink) = &mut owned_sink {
                sink.write(&data)?;
            }
        }
        if let Some(sink) = &mut owned_sink {
            sink.end()?;
        }
        if let Some(sink) = checksums_sink {
            stored = Some(
                serde_json::from_slice(sink.data()).map_err(|_| BackupError::corrupt("checksums not readable"))?,
            );
        } else {
            computed.insert(
                name,
                Checksum {
                    sha256: hex::encode(hasher.finalize()),
                    size,
                },
            );
        }
    }
    if !opened.pending.is_empty() {
        return Err(BackupError::corrupt("data after the payload"));
    }
    while !opened.done {
        match opened.next_frame().await? {
            Some(chunk) if chunk.is_empty() => {}
            Some(_) => return Err(BackupError::corrupt("data after the payload")),
            None => return Err(BackupError::corrupt("file truncated")),
        }
    }
    let stored = stored.ok_or_else(|| BackupError::corrupt("checksums missing"))?;
    let names: std::collections::HashSet<_> = stored.keys().chain(computed.keys()).cloned().collect();
    for name in names {
        let s = stored.get(&name);
        let c = computed.get(&name);
        if s.map(|x| (&x.sha256, x.size)) != c.map(|x| (&x.sha256, x.size)) {
            return Err(BackupError::corrupt(format!("checksum of {name}")));
        }
    }
    Ok(computed)
}

/// Opens a backup file from disk.
pub async fn open_backup_file(path: &Path, passphrase: Option<&str>) -> Result<OpenedBackup<tokio::fs::File>, BackupError> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| BackupError::new("backup.fileMissing", Some(e.to_string())))?;
    OpenedBackup::open(file, passphrase).await
}

/// Reads only `manifest.json` (stops after that entry; does not verify later checksums).
pub async fn read_manifest(path: &Path, passphrase: Option<&str>) -> Result<Value, BackupError> {
    let mut opened = open_backup_file(path, passphrase).await?;
    let head = opened
        .read_payload_bytes(2)
        .await?
        .ok_or_else(|| BackupError::corrupt("payload truncated"))?;
    let name_length = u16::from_be_bytes([head[0], head[1]]) as usize;
    if name_length == 0 {
        return Err(BackupError::corrupt("manifest"));
    }
    let name_bytes = opened
        .read_payload_bytes(name_length)
        .await?
        .ok_or_else(|| BackupError::corrupt("payload truncated"))?;
    let name = String::from_utf8(name_bytes).map_err(|_| BackupError::corrupt("manifest"))?;
    if name != "manifest.json" {
        return Err(BackupError::corrupt("manifest"));
    }
    let mut data = Vec::new();
    loop {
        let length_bytes = opened
            .read_payload_bytes(4)
            .await?
            .ok_or_else(|| BackupError::corrupt("payload truncated"))?;
        let length = u32::from_be_bytes([length_bytes[0], length_bytes[1], length_bytes[2], length_bytes[3]]) as usize;
        if length == 0 {
            break;
        }
        let chunk = opened
            .read_payload_bytes(length)
            .await?
            .ok_or_else(|| BackupError::corrupt("payload truncated"))?;
        if data.len() + chunk.len() > 1024 * 1024 {
            return Err(BackupError::corrupt("entry too large"));
        }
        data.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&data).map_err(|_| BackupError::corrupt("manifest"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::tempdir;

    const FAST: ScryptParams = ScryptParams {
        n: 1 << 12,
        r: 8,
        p: 1,
    };
    const PASSPHRASE: &str = "richtig-lange-passphrase";

    fn fields() -> HeaderFields<'static> {
        HeaderFields {
            app_version: "0.1.0",
            instance: "test",
            instance_id: "abc",
            created_at: "2026-10-28T02:30:00.000Z",
            trigger: "manual",
            passphrase_id: Some("ABCD1234"),
        }
    }

    #[tokio::test]
    async fn round_trips_encrypted_and_plain() {
        let dir = tempdir().unwrap();
        let dump = vec![0xABu8; 2 * CHUNK_SIZE + 12345];

        for passphrase in [Some(PASSPHRASE), None] {
            let path = dir.path().join(if passphrase.is_some() { "a.forgabackup" } else { "b.forgabackup" });
            let NewHeader { mut header, key } = new_header(fields(), passphrase, FAST).unwrap();
            if passphrase.is_none() {
                header.passphrase_id = None;
            }
            write_backup_file(
                &path,
                &header,
                key,
                vec![
                    ("manifest.json".into(), br#"{"format":1}"#.to_vec()),
                    ("database.dump".into(), dump.clone()),
                    ("settings.json".into(), b"{}".to_vec()),
                ],
            )
            .await
            .unwrap();

            let opened = open_backup_file(&path, passphrase).await.unwrap();
            let entries = {
                let mut opened = open_backup_file(&path, passphrase).await.unwrap();
                read_payload(&mut opened, |_| Ok(Box::new(DiscardSink))).await.unwrap()
            };
            assert_eq!(
                entries.keys().cloned().collect::<std::collections::BTreeSet<_>>(),
                ["database.dump", "manifest.json", "settings.json"]
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            );
            assert_eq!(entries["database.dump"].size, dump.len() as u64);
            if passphrase.is_some() {
                assert_eq!(opened.header.encryption.as_ref().unwrap().cipher, "aes-256-gcm");
                let file_bytes = tokio::fs::read(&path).await.unwrap();
                assert!(!file_bytes.windows(64).any(|w| w == &dump[..64]));
            } else {
                assert!(opened.header.encryption.is_none());
            }
            assert_eq!(read_file_header(&path).await.unwrap()["instance"], "test");
            let manifest = read_manifest(&path, passphrase).await.unwrap();
            assert_eq!(manifest["format"], 1);
        }
    }

    #[tokio::test]
    async fn refuses_wrong_passphrase_and_not_a_backup() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("c.forgabackup");
        let NewHeader { header, key } = new_header(fields(), Some(PASSPHRASE), FAST).unwrap();
        write_backup_file(
            &path,
            &header,
            key,
            vec![
                ("manifest.json".into(), b"{}".to_vec()),
                ("database.dump".into(), b"dump".to_vec()),
            ],
        )
        .await
        .unwrap();
        assert_eq!(
            open_backup_file(&path, Some("falsche-passphrase-123"))
                .await
                .err()
                .unwrap()
                .code,
            "backup.wrongPassphrase"
        );
        assert_eq!(open_backup_file(&path, None).await.err().unwrap().code, "backup.passphraseRequired");
        let other = dir.path().join("other.forgabackup");
        tokio::fs::write(&other, b"PGDMP not a backup").await.unwrap();
        assert!(read_file_header(&other).await.is_none());
        assert_eq!(open_backup_file(&other, None).await.err().unwrap().code, "backup.notABackup");
    }

    #[test]
    fn passphrase_fingerprint_stable() {
        let id = passphrase_id(PASSPHRASE, FAST).unwrap();
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()) && id.len() == 8);
        assert_eq!(passphrase_id(PASSPHRASE, FAST).unwrap(), id);
        assert_ne!(passphrase_id("eine-andere-passphrase", FAST).unwrap(), id);
    }

    // ----- cases of the Nest spec `backup-format.spec.ts` -----

    use std::sync::{Arc, Mutex};

    /// Collects an entry in memory so the content can be compared.
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl EntrySink for Shared {
        fn write(&mut self, chunk: &[u8]) -> Result<(), BackupError> {
            self.0.lock().unwrap().extend_from_slice(chunk);
            Ok(())
        }
        fn end(&mut self) -> Result<(), BackupError> {
            Ok(())
        }
    }

    /// A dump larger than two frames.
    fn big_dump() -> Vec<u8> {
        use rand::RngCore;
        let mut dump = vec![0u8; 2 * CHUNK_SIZE + 12345];
        rand::thread_rng().fill_bytes(&mut dump);
        dump
    }

    async fn write_sample(dir: &std::path::Path, name: &str, passphrase: Option<&str>, dump: &[u8]) -> PathBuf {
        let path = dir.join(name);
        let NewHeader { header, key } = new_header(fields(), passphrase, FAST).unwrap();
        write_backup_file(
            &path,
            &header,
            key,
            vec![
                ("manifest.json".into(), br#"{"format":1}"#.to_vec()),
                ("database.dump".into(), dump.to_vec()),
                ("settings.json".into(), b"{}".to_vec()),
            ],
        )
        .await
        .unwrap();
        path
    }

    async fn read_all(path: &Path, passphrase: Option<&str>) -> Result<HashMap<String, Vec<u8>>, BackupError> {
        let mut opened = open_backup_file(path, passphrase).await?;
        let buffers: Arc<Mutex<HashMap<String, Arc<Mutex<Vec<u8>>>>>> = Arc::default();
        let registry = buffers.clone();
        read_payload(&mut opened, move |name| {
            let buffer: Arc<Mutex<Vec<u8>>> = Arc::default();
            registry.lock().unwrap().insert(name.to_string(), buffer.clone());
            Ok(Box::new(Shared(buffer)) as Box<dyn EntrySink + Send>)
        })
        .await?;
        let collected = buffers.lock().unwrap().iter().map(|(name, data)| (name.clone(), data.lock().unwrap().clone())).collect();
        Ok(collected)
    }

    fn code_of<T>(result: Result<T, BackupError>) -> String {
        match result {
            Ok(_) => "none".into(),
            Err(error) => error.code.to_string(),
        }
    }

    #[tokio::test]
    async fn round_trip_returns_the_dump_unchanged_and_hides_it_in_an_encrypted_file() {
        let dir = tempdir().unwrap();
        let dump = big_dump();
        let encrypted = write_sample(dir.path(), "a.forgabackup", Some(PASSPHRASE), &dump).await;
        assert!(tokio::fs::metadata(&encrypted).await.unwrap().len() > dump.len() as u64);
        let entries = read_all(&encrypted, Some(PASSPHRASE)).await.unwrap();
        assert_eq!(entries["database.dump"], dump);
        assert_eq!(entries["settings.json"], b"{}");
        assert!(!tokio::fs::read(&encrypted).await.unwrap().windows(64).any(|w| w == &dump[..64]));

        let plain = write_sample(dir.path(), "b.forgabackup", None, &dump).await;
        assert_eq!(read_all(&plain, None).await.unwrap()["database.dump"], dump);
        assert!(open_backup_file(&plain, None).await.unwrap().header.encryption.is_none());
    }

    #[tokio::test]
    async fn detects_changed_truncated_and_extended_files() {
        let dir = tempdir().unwrap();
        let dump = big_dump();
        let path = write_sample(dir.path(), "d.forgabackup", Some(PASSPHRASE), &dump).await;
        let original = tokio::fs::read(&path).await.unwrap();

        let mut flipped = original.clone();
        let middle = flipped.len() / 2;
        flipped[middle] ^= 0x01;
        tokio::fs::write(&path, &flipped).await.unwrap();
        assert_eq!(code_of(read_all(&path, Some(PASSPHRASE)).await), "backup.corrupt");

        tokio::fs::write(&path, &original[..original.len() - 100]).await.unwrap();
        assert_eq!(code_of(read_all(&path, Some(PASSPHRASE)).await), "backup.corrupt");

        tokio::fs::write(&path, [original.clone(), b"more".to_vec()].concat()).await.unwrap();
        assert_eq!(code_of(read_all(&path, Some(PASSPHRASE)).await), "backup.corrupt");

        // The header is bound to every frame: changing the instance in the plain header breaks the file.
        let text = String::from_utf8_lossy(&original).replacen("\"instance\":\"test\"", "\"instance\":\"tost\"", 1);
        assert_ne!(text.as_bytes(), original.as_slice(), "the header holds the instance");
        let changed: Vec<u8> = text.chars().map(|c| c as u32 as u8).collect();
        tokio::fs::write(&path, &changed).await.unwrap();
        assert_eq!(code_of(read_all(&path, Some(PASSPHRASE)).await), "backup.corrupt");

        tokio::fs::write(&path, &original).await.unwrap();
        assert_eq!(read_all(&path, Some(PASSPHRASE)).await.unwrap()["database.dump"], dump);
    }

    #[tokio::test]
    async fn detects_a_changed_unencrypted_file_by_the_checksums() {
        let dir = tempdir().unwrap();
        let path = write_sample(dir.path(), "e.forgabackup", None, &big_dump()).await;
        let mut changed = tokio::fs::read(&path).await.unwrap();
        let at = changed.len() - 2 * 1024;
        changed[at] ^= 0x01;
        tokio::fs::write(&path, &changed).await.unwrap();
        assert_eq!(code_of(read_all(&path, None).await), "backup.corrupt");
    }

    #[test]
    fn the_passphrase_fingerprint_is_eight_upper_case_hex_digits() {
        let id = passphrase_id(PASSPHRASE, FAST).unwrap();
        assert_eq!(id.len(), 8);
        assert!(id.chars().all(|c| c.is_ascii_digit() || ('A'..='F').contains(&c)));
    }
}
