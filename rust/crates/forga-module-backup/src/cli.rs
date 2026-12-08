//! Command line for backup files without a running f.orga (`forga-server backup info|decrypt`).
//!
//! * `backup info <file>` prints the header (installation, version, time, encryption).
//! * `backup decrypt <file> [<folder>]` decrypts and unpacks `manifest.json`, `database.dump` (pg_dump custom format)
//!   and `settings.json` into the folder (default: the file name without `.forgabackup`) and checks all checksums.
//!
//! The passphrase comes from `FORGA_BACKUP_PASSPHRASE` or is asked for (without echo on a terminal, otherwise one line
//! from standard input).

use std::fs::File;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use crate::format::{open_backup_file, read_file_header, read_payload, BackupError, EntrySink};

const USAGE: &str = "Usage: forga-server backup info <file> | decrypt <file> [<folder>]";

struct FileSink(File);

impl EntrySink for FileSink {
    fn write(&mut self, chunk: &[u8]) -> Result<(), BackupError> {
        self.0
            .write_all(chunk)
            .map_err(|e| BackupError::new("backup.targetNotWritable", Some(e.to_string())))
    }

    fn end(&mut self) -> Result<(), BackupError> {
        self.0
            .sync_all()
            .map_err(|e| BackupError::new("backup.targetNotWritable", Some(e.to_string())))
    }
}

/// Runs `backup <args>` (the arguments after `backup`); returns the exit code.
pub async fn run(args: &[String]) -> i32 {
    let command = args.first().map(String::as_str);
    let file = args.get(1);
    match (command, file) {
        (Some("info"), Some(file)) => info(Path::new(file)).await,
        (Some("decrypt"), Some(file)) => decrypt(Path::new(file), args.get(2).map(PathBuf::from)).await,
        _ => {
            println!("{USAGE}");
            if command.is_some() {
                1
            } else {
                0
            }
        }
    }
}

async fn info(file: &Path) -> i32 {
    let Some(mut header) = read_file_header(file).await else {
        eprintln!("{} is not a backup of f.orga.", file.display());
        return 1;
    };
    // The key check and salt are not printed: only cipher and key derivation.
    if let Some(encryption) = header.get("encryption").filter(|e| !e.is_null()).cloned() {
        header["encryption"] = serde_json::json!({ "cipher": encryption["cipher"], "kdf": encryption["kdf"] });
    }
    println!("{}", serde_json::to_string_pretty(&header).unwrap_or_default());
    0
}

async fn decrypt(file: &Path, folder: Option<PathBuf>) -> i32 {
    let Some(header) = read_file_header(file).await else {
        eprintln!("{} is not a backup of f.orga.", file.display());
        return 1;
    };
    let encrypted = header.get("encryption").is_some_and(|e| !e.is_null());
    let passphrase = if encrypted {
        match passphrase() {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("Failed: {e}");
                return 1;
            }
        }
    } else {
        None
    };
    let target = folder.unwrap_or_else(|| default_folder(file));
    if let Err(e) = std::fs::create_dir_all(&target) {
        eprintln!("Failed: {e}");
        return 1;
    }
    match unpack(file, passphrase.as_deref(), &target).await {
        Ok(entries) => {
            for (name, size) in entries {
                println!("{} ({size} bytes)", target.join(name).display());
            }
            println!("All checksums match.");
            0
        }
        Err(e) => {
            eprintln!("Failed: {e}");
            1
        }
    }
}

fn default_folder(file: &Path) -> PathBuf {
    let name = file.to_string_lossy();
    PathBuf::from(name.strip_suffix(".forgabackup").unwrap_or(&name).to_string())
}

async fn unpack(file: &Path, passphrase: Option<&str>, target: &Path) -> Result<Vec<(String, u64)>, BackupError> {
    let mut opened = open_backup_file(file, passphrase).await?;
    let target = target.to_path_buf();
    let entries = read_payload(&mut opened, |name| {
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') {
            return Err(BackupError::corrupt(format!("Unexpected entry {name}")));
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options
            .open(target.join(name))
            .map_err(|e| BackupError::new("backup.targetNotWritable", Some(e.to_string())))?;
        Ok(Box::new(FileSink(file)) as Box<dyn EntrySink + Send>)
    })
    .await?;
    let mut list: Vec<(String, u64)> = entries.into_iter().map(|(name, c)| (name, c.size)).collect();
    list.sort();
    Ok(list)
}

fn passphrase() -> Result<String, String> {
    if let Ok(value) = std::env::var("FORGA_BACKUP_PASSPHRASE") {
        if !value.is_empty() {
            return Ok(value);
        }
    }
    eprint!("Passphrase: ");
    let _ = std::io::stderr().flush();
    let hidden = EchoOff::new();
    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line).map_err(|e| e.to_string());
    drop(hidden);
    if hidden_active() {
        eprintln!();
    }
    read?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// Whether standard input is a terminal (then the typed characters are not echoed).
fn hidden_active() -> bool {
    unsafe { libc::isatty(0) == 1 }
}

/// Switches the echo of the terminal off until dropped; does nothing when standard input is not a terminal.
struct EchoOff(Option<libc::termios>);

impl EchoOff {
    fn new() -> Self {
        if !hidden_active() {
            return Self(None);
        }
        unsafe {
            let mut term: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut term) != 0 {
                return Self(None);
            }
            let saved = term;
            term.c_lflag &= !libc::ECHO;
            libc::tcsetattr(0, libc::TCSANOW, &term);
            Self(Some(saved))
        }
    }
}

impl Drop for EchoOff {
    fn drop(&mut self) {
        if let Some(saved) = self.0 {
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, &saved);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{new_header, write_backup_file, HeaderFields, NewHeader, ScryptParams};
    use tempfile::tempdir;

    const FAST: ScryptParams = ScryptParams { n: 1 << 12, r: 8, p: 1 };

    async fn write(path: &Path, passphrase: Option<&str>) {
        let NewHeader { header, key } = new_header(
            HeaderFields {
                app_version: "1.0.0",
                instance: "test",
                instance_id: "abc",
                created_at: "2026-10-28T02:30:00.000Z",
                trigger: "manual",
                passphrase_id: None,
            },
            passphrase,
            FAST,
        )
        .unwrap();
        write_backup_file(
            path,
            &header,
            key,
            vec![
                ("manifest.json".into(), br#"{"format":1}"#.to_vec()),
                ("database.dump".into(), b"PGDMP-bytes".to_vec()),
                ("settings.json".into(), b"{}".to_vec()),
            ],
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn decrypts_plain_and_encrypted_files_and_refuses_others() {
        let dir = tempdir().unwrap();
        let plain = dir.path().join("plain.forgabackup");
        write(&plain, None).await;
        let target = dir.path().join("out");
        let entries = unpack(&plain, None, &target.clone()).await;
        assert!(entries.is_err(), "target folder does not exist yet");
        std::fs::create_dir_all(&target).unwrap();
        let entries = unpack(&plain, None, &target).await.unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(std::fs::read(target.join("database.dump")).unwrap(), b"PGDMP-bytes");

        let secret = dir.path().join("secret.forgabackup");
        write(&secret, Some("richtig-lange-passphrase")).await;
        let target = dir.path().join("secret");
        std::fs::create_dir_all(&target).unwrap();
        assert_eq!(unpack(&secret, None, &target).await.unwrap_err().code, "backup.passphraseRequired");
        assert_eq!(unpack(&secret, Some("falsch-falsch-falsch"), &target).await.unwrap_err().code, "backup.wrongPassphrase");
        unpack(&secret, Some("richtig-lange-passphrase"), &target).await.unwrap();
        assert_eq!(std::fs::read(target.join("settings.json")).unwrap(), b"{}");

        let other = dir.path().join("other.forgabackup");
        std::fs::write(&other, b"PGDMP").unwrap();
        assert_eq!(run(&["info".into(), other.to_string_lossy().into()]).await, 1);
        assert_eq!(run(&["info".into(), plain.to_string_lossy().into()]).await, 0);
        assert_eq!(run(&[]).await, 0);
        assert_eq!(run(&["bogus".into()]).await, 1);
        assert_eq!(default_folder(Path::new("/x/a.forgabackup")), PathBuf::from("/x/a"));
    }

    /// Files written by the former Node server (`tests/fixtures`, scrypt N = 2^12) stay readable.
    #[tokio::test]
    async fn reads_files_written_by_the_node_server() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let dir = tempdir().unwrap();
        for (name, passphrase) in [("node-plain", None), ("node-encrypted", Some("node-made-passphrase"))] {
            let file = fixtures.join(format!("{name}.forgabackup"));
            assert_eq!(run(&["info".into(), file.to_string_lossy().into()]).await, 0);
            let target = dir.path().join(name);
            std::fs::create_dir_all(&target).unwrap();
            let entries = unpack(&file, passphrase, &target).await.unwrap();
            assert_eq!(entries.len(), 3);
            assert_eq!(std::fs::read(target.join("database.dump")).unwrap(), vec![7u8; 2000]);
            assert_eq!(std::fs::read(target.join("manifest.json")).unwrap(), br#"{"format":1}"#);
        }
    }
}
