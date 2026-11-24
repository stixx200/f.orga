//! AES-256-GCM secret storage compatible with Nest `server-key.ts`.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

pub fn server_key(value: Option<&str>) -> Option<[u8; 32]> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    let key = base64::engine::general_purpose::STANDARD
        .decode(value)
        .ok()?;
    if key.len() != 32 {
        return None;
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&key);
    Some(out)
}

/** Decrypt `v1.<iv>.<tag>.<ciphertext>` (Base64url). */
pub fn decrypt_secret(stored: &str, key: &[u8; 32]) -> Option<String> {
    let mut parts = stored.split('.');
    let version = parts.next()?;
    let iv_b64 = parts.next()?;
    let tag_b64 = parts.next()?;
    let data_b64 = parts.next()?;
    if version != "v1" || parts.next().is_some() {
        return None;
    }
    let iv = URL_SAFE_NO_PAD.decode(iv_b64).ok()?;
    let tag = URL_SAFE_NO_PAD.decode(tag_b64).ok()?;
    let data = URL_SAFE_NO_PAD.decode(data_b64).ok()?;
    if iv.len() != 12 || tag.len() != 16 {
        return None;
    }
    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    let mut ciphertext = data;
    ciphertext.extend_from_slice(&tag);
    let nonce = Nonce::from_slice(&iv);
    let plain = cipher.decrypt(nonce, ciphertext.as_ref()).ok()?;
    String::from_utf8(plain).ok()
}
