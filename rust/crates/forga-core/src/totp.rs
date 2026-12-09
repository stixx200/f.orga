//! TOTP compatible with Nest `libs/core/core-api/src/lib/security/totp.ts`.

use hmac::{Hmac, KeyInit, Mac};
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

/// JavaScript `encodeURIComponent` (the label of the address).
fn urlencoding_path(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `URLSearchParams` (application/x-www-form-urlencoded): a space becomes `+`.
fn urlencoding_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => out.push(b as char),
            b' ' => out.push('+'),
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

    const SECRET: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"; // ASCII "12345678901234567890"

    /// RFC 6238, Appendix B (SHA-1): the last six digits of the eight-digit test values.
    #[test]
    fn matches_the_rfc6238_vectors() {
        for (seconds, expected) in [
            (59u64, "287082"),
            (1_111_111_109, "081804"),
            (1_111_111_111, "050471"),
            (1_234_567_890, "005924"),
            (2_000_000_000, "279037"),
            (20_000_000_000, "353130"),
        ] {
            assert_eq!(totp(SECRET, seconds * 1000).as_deref(), Some(expected), "at {seconds} s");
        }
    }

    #[test]
    fn base32_round_trips_the_secret() {
        let seed = b"12345678901234567890";
        assert_eq!(base32_encode(seed), SECRET);
        assert_eq!(base32_decode(SECRET).as_deref(), Some(&seed[..]));
    }

    #[test]
    fn accepts_one_time_step_of_clock_difference_and_refuses_older_ones() {
        let now = 1_111_111_111_000u64;
        let step = time_step(now);
        let code = |at: u64| totp(SECRET, at).unwrap();
        assert_eq!(verify_totp(SECRET, &code(now), now, None), Some(step));
        assert_eq!(verify_totp(SECRET, &code(now - 30_000), now, None), Some(step - 1));
        assert_eq!(verify_totp(SECRET, &code(now + 30_000), now, None), Some(step + 1));
        assert_eq!(verify_totp(SECRET, &code(now - 60_000), now, None), None);
        assert_eq!(verify_totp(SECRET, "12345", now, None), None);
    }

    #[test]
    fn refuses_a_code_of_a_time_step_that_was_already_used() {
        let now = 1_234_567_890_000u64;
        let code = totp(SECRET, now).unwrap();
        let step = verify_totp(SECRET, &code, now, None).expect("first use");
        assert_eq!(verify_totp(SECRET, &code, now, Some(step as i64)), None);
    }

    #[test]
    fn builds_the_address_for_authenticator_apps() {
        assert_eq!(
            otpauth_uri("f.orga FF Musterstadt", "admin", "ABC"),
            "otpauth://totp/f.orga%20FF%20Musterstadt%3Aadmin?secret=ABC&issuer=f.orga+FF+Musterstadt&algorithm=SHA1&digits=6&period=30"
        );
    }

    #[test]
    fn creates_ten_distinct_recovery_codes_hashed_independent_of_case_and_dashes() {
        let codes = generate_recovery_codes(10);
        assert_eq!(codes.len(), 10);
        let distinct: std::collections::HashSet<_> = codes.iter().collect();
        assert_eq!(distinct.len(), 10);
        for code in &codes {
            let bytes = code.as_bytes();
            assert_eq!(bytes.len(), 9);
            assert_eq!(bytes[4], b'-');
            assert!(code.chars().filter(|c| *c != '-').all(|c| c.is_ascii_uppercase() && c != 'I' && c != 'O' || c.is_ascii_digit() && c != '0' && c != '1'));
        }
        assert_eq!(hash_recovery_code(&codes[0]), hash_recovery_code(&codes[0].to_lowercase().replace('-', " ")));
    }
}
