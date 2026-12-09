//! Password hashing compatible with Nest (`scrypt$N$r$p$salt$hash`, Base64).

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use rand::RngCore;
use scrypt::{scrypt, Params};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

const N_LOG2: u8 = 15; // 2^15
const R: u32 = 8;
const P: u32 = 1;
const LEN: usize = 32;

pub fn hash_password(password: &str) -> anyhow::Result<String> {
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let params = Params::new(N_LOG2, R, P)?;
    let mut hash = [0u8; LEN];
    scrypt(password.as_bytes(), &salt, &params, &mut hash)?;
    Ok(format!(
        "scrypt${}${}${}${}${}",
        1u32 << N_LOG2,
        R,
        P,
        B64.encode(salt),
        B64.encode(hash)
    ))
}

pub fn verify_password(password: &str, stored: &str) -> bool {
    let parts: Vec<&str> = stored.split('$').collect();
    if parts.len() != 6 || parts[0] != "scrypt" {
        return false;
    }
    let n: u32 = match parts[1].parse() {
        Ok(v) => v,
        Err(_) => return false,
    };
    let r: u32 = match parts[2].parse() {
        Ok(v) => v,
        Err(_) => return false,
    };
    let p: u32 = match parts[3].parse() {
        Ok(v) => v,
        Err(_) => return false,
    };
    let salt = match B64.decode(parts[4]) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let expected = match B64.decode(parts[5]) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let log_n = n.trailing_zeros() as u8;
    if 1u32 << log_n != n {
        return false;
    }
    let params = match Params::new(log_n, r, p) {
        Ok(p) => p,
        Err(_) => return false,
    };
    let mut actual = vec![0u8; expected.len()];
    if scrypt(password.as_bytes(), &salt, &params, &mut actual).is_err() {
        return false;
    }
    bool::from(actual.as_slice().ct_eq(expected.as_slice()))
}

/** Random secret for sessions (Base64URL without padding), matching Nest `generateSecret`. */
pub fn generate_secret() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/** SHA-256 hex of a secret (sessions / tokens / setup token compare). */
pub fn hash_secret(secret: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(secret.as_bytes());
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let h = hash_password("sehr-geheim-123").unwrap();
        assert!(h.starts_with("scrypt$32768$8$1$"));
        assert!(verify_password("sehr-geheim-123", &h));
        assert!(!verify_password("wrong", &h));
    }

    /// Hash produced independently (Python hashlib.scrypt); stored hashes must keep verifying.
    #[test]
    fn verifies_known_hash() {
        let stored = "scrypt$32768$8$1$AAECAwQFBgcICQoLDA0ODw==$hoMWAykequGfaIJp5twRyaCA+LT2jU0hcDX6mNBDHM8=";
        assert!(verify_password("known-answer-pw", stored));
        assert!(!verify_password("other", stored));
    }
}
