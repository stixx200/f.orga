//! TOTP compatible with Nest `libs/core/core-api/src/lib/security/totp.ts`.

use hmac::{Hmac, Mac};
use sha1::Sha1;
use subtle::ConstantTimeEq;

type HmacSha1 = Hmac<Sha1>;

const BASE32: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
pub const TOTP_PERIOD_SECONDS: u64 = 30;
pub const TOTP_WINDOW: i64 = 1;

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
