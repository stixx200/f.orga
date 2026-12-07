//! TOTP compatible with Nest `libs/core/core-api/src/lib/security/totp.ts`.

use hmac::{Hmac, Mac};
use rand::{thread_rng, Rng, RngCore};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

type HmacSha1 = Hmac<Sha1>;

const BASE32: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
pub const TOTP_DIGITS: u32 = 6;
pub const TOTP_PERIOD_SECONDS: u64 = 30;
pub const TOTP_WINDOW: i64 = 1;
/// Recovery codes: no 0/O and 1/I/L (Nest `RECOVERY_ALPHABET`).
const RECOVERY_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

pub fn base32_encode(data: &[u8]) -> String {
    let mut bits: u32 = 0;
    let mut value: u32 = 0;
    let mut output = String::new();
    for &byte in data {
        value = (value << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            output.push(BASE32[((value >> (bits - 5)) & 31) as usize] as char);
            bits -= 5;
        }
    }
    if bits > 0 {
        output.push(BASE32[((value << (5 - bits)) & 31) as usize] as char);
    }
    output
}

pub fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let clean: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '=' && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let mut bits: u32 = 0;
    let mut value: u32 = 0;
    let mut bytes = Vec::new();
    for ch in clean.bytes() {
        let index = BASE32.iter().position(|&b| b == ch)? as u32;
        value = (value << 5) | index;
        bits += 5;
        if bits >= 8 {
            bytes.push(((value >> (bits - 8)) & 0xff) as u8);
            bits -= 8;
        }
    }
    Some(bytes)
}

/// New random secret (160 bits, Base32) — Nest `generateTotpSecret`.
pub fn generate_totp_secret() -> String {
    let mut bytes = [0u8; 20];
    thread_rng().fill_bytes(&mut bytes);
    base32_encode(&bytes)
}

/// `otpauth://` URI for authenticator apps — Nest `otpauthUri`.
pub fn otpauth_uri(issuer: &str, account: &str, secret: &str) -> String {
    let label = urlencoding_path(&format!("{issuer}:{account}"));
    format!(
        "otpauth://totp/{label}?secret={secret}&issuer={}&algorithm=SHA1&digits={TOTP_DIGITS}&period={TOTP_PERIOD_SECONDS}",
        urlencoding_query(issuer),
    )
}

fn urlencoding_path(value: &str) -> String {
    // Nest uses `encodeURIComponent` for the label path segment.
    urlencoding_query(value)
}

fn urlencoding_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Ten recovery codes like `7KQ2-MX9V` (Nest `generateRecoveryCodes`).
pub fn generate_recovery_codes(count: usize) -> Vec<String> {
    let mut rng = thread_rng();
    (0..count)
        .map(|_| {
            let chars: String = (0..8)
                .map(|_| {
                    let i = rng.gen_range(0..RECOVERY_ALPHABET.len());
                    RECOVERY_ALPHABET[i] as char
                })
                .collect();
            format!("{}-{}", &chars[..4], &chars[4..])
        })
        .collect()
}

/// SHA-256 hex of the normalised recovery code (Nest `hashRecoveryCode`).
pub fn hash_recovery_code(code: &str) -> String {
    let normalized: String = code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    hex::encode(hasher.finalize())
}

fn hotp(key: &[u8], counter: u64) -> String {
    let mut message = [0u8; 8];
    message.copy_from_slice(&counter.to_be_bytes());
    let mut mac = HmacSha1::new_from_slice(key).expect("HMAC key");
    mac.update(&message);
    let hash = mac.finalize().into_bytes();
    let offset = (hash[hash.len() - 1] & 0x0f) as usize;
    let binary = ((hash[offset] as u32 & 0x7f) << 24)
        | ((hash[offset + 1] as u32) << 16)
        | ((hash[offset + 2] as u32) << 8)
        | (hash[offset + 3] as u32);
    format!("{:06}", binary % 1_000_000)
}

pub fn time_step(at_ms: u64) -> u64 {
    at_ms / 1000 / TOTP_PERIOD_SECONDS
}

pub fn totp(secret: &str, at_ms: u64) -> Option<String> {
    let key = base32_decode(secret)?;
    Some(hotp(&key, time_step(at_ms)))
}

pub fn verify_totp(secret: &str, code: &str, at_ms: u64, last_step: Option<i64>) -> Option<u64> {
    let clean: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    if clean.len() != 6 || !clean.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let key = base32_decode(secret)?;
    let current = time_step(at_ms) as i64;
    for step in (current - TOTP_WINDOW)..=(current + TOTP_WINDOW) {
        if let Some(last) = last_step {
            if step <= last {
                continue;
            }
        }
        let expected = hotp(&key, step as u64);
        if bool::from(expected.as_bytes().ct_eq(clean.as_bytes())) {
            return Some(step as u64);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_vector() {
        // Nest tests use secret "12345678901234567890" as ASCII in some vectors;
        // here we only check roundtrip encode path with a known base32.
        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"; // "12345678901234567890"
        let at = 59_000u64;
        assert_eq!(totp(secret, at).as_deref(), Some("287082"));
    }
}
