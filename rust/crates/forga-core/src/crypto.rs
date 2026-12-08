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

/** Encrypt with AES-256-GCM: `v1.<iv>.<tag>.<ciphertext>` (Base64url), Nest `encryptSecret`. */
pub fn encrypt_secret(plain: &str, key: &[u8; 32]) -> Option<String> {
    use rand::RngCore;
    let mut iv = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut iv);
    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    let sealed = cipher.encrypt(Nonce::from_slice(&iv), plain.as_bytes()).ok()?;
    // aes-gcm appends the 16-byte tag to the ciphertext.
    let (data, tag) = sealed.split_at(sealed.len().checked_sub(16)?);
    Some(format!(
        "v1.{}.{}.{}",
        URL_SAFE_NO_PAD.encode(iv),
        URL_SAFE_NO_PAD.encode(tag),
        URL_SAFE_NO_PAD.encode(data)
    ))
}

/** Decrypt a file from Nest `encryptBytes` (version byte `1`, 12 bytes IV, 16 bytes tag, ciphertext). */
pub fn decrypt_bytes(stored: &[u8], key: &[u8; 32]) -> Option<Vec<u8>> {
    if stored.len() < 29 || stored[0] != 1 {
        return None;
    }
    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    let mut sealed = stored[29..].to_vec();
    sealed.extend_from_slice(&stored[13..29]);
    cipher.decrypt(Nonce::from_slice(&stored[1..13]), sealed.as_ref()).ok()
}

/** Encrypt a file like Nest `encryptBytes` (version byte `1`, 12 bytes IV, 16 bytes tag, ciphertext). */
pub fn encrypt_bytes(plain: &[u8], key: &[u8; 32]) -> Option<Vec<u8>> {
    use rand::RngCore;
    let mut iv = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut iv);
    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    let sealed = cipher.encrypt(Nonce::from_slice(&iv), plain).ok()?;
    let (data, tag) = sealed.split_at(sealed.len().checked_sub(16)?);
    let mut out = Vec::with_capacity(1 + 12 + 16 + data.len());
    out.push(1);
    out.extend_from_slice(&iv);
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_roundtrip_and_wrong_key() {
        let key = [7u8; 32];
        let stored = encrypt_secret("fpa_geheim", &key).unwrap();
        assert!(stored.starts_with("v1."));
        assert_eq!(decrypt_secret(&stored, &key).as_deref(), Some("fpa_geheim"));
        assert_eq!(decrypt_secret(&stored, &[8u8; 32]), None);
    }

    #[test]
    fn decrypts_nest_file_layout() {
        // version byte 1, 12 bytes IV, 16 bytes tag, ciphertext (Nest `encryptBytes`)
        let key = [3u8; 32];
        let iv = [9u8; 12];
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let sealed = cipher.encrypt(Nonce::from_slice(&iv), b"%PDF-1.7".as_ref()).unwrap();
        let (data, tag) = sealed.split_at(sealed.len() - 16);
        let mut file = vec![1u8];
        file.extend_from_slice(&iv);
        file.extend_from_slice(tag);
        file.extend_from_slice(data);
        assert_eq!(decrypt_bytes(&file, &key).as_deref(), Some(b"%PDF-1.7".as_ref()));
        assert_eq!(decrypt_bytes(&file[..20], &key), None);
    }

    #[test]
    fn encrypt_bytes_roundtrip() {
        let key = [5u8; 32];
        let stored = encrypt_bytes(b"%PDF-access", &key).unwrap();
        assert_eq!(stored[0], 1);
        assert_eq!(decrypt_bytes(&stored, &key).as_deref(), Some(b"%PDF-access".as_ref()));
    }

    #[test]
    fn files_are_encrypted_and_wrong_key_or_damaged_data_fails() {
        let key = [11u8; 32];
        let stored = encrypt_bytes(b"%PDF-1.7 Inhalt", &key).unwrap();
        assert!(!String::from_utf8_lossy(&stored).contains("PDF"));
        assert_eq!(decrypt_bytes(&stored, &key).as_deref(), Some(b"%PDF-1.7 Inhalt".as_ref()));
        assert_eq!(decrypt_bytes(&stored, &[12u8; 32]), None);
        assert_eq!(decrypt_bytes(b"kaputt", &key), None);
    }

    #[test]
    fn stored_secrets_of_another_key_or_damaged_cannot_be_read() {
        let stored = encrypt_secret("fit_secret", &[1u8; 32]).unwrap();
        assert!(!stored.contains("fit_secret"));
        assert_eq!(decrypt_secret(&stored, &[1u8; 32]).as_deref(), Some("fit_secret"));
        assert_eq!(decrypt_secret(&stored, &[2u8; 32]), None);
        assert_eq!(decrypt_secret("damaged", &[1u8; 32]), None);
    }

    #[test]
    fn server_key_needs_32_bytes_in_base64() {
        use base64::engine::general_purpose::STANDARD;
        assert_eq!(server_key(None), None);
        assert_eq!(server_key(Some("")), None);
        assert_eq!(server_key(Some(&STANDARD.encode([7u8; 16]))), None);
        assert_eq!(server_key(Some(&STANDARD.encode([7u8; 32]))), Some([7u8; 32]));
    }
}
