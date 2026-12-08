//! Password strength checks (Nest `password-policy.ts`, L24).

use crate::error::{ApiResult, ForgaError};

const COMMON_PASSWORDS: &[&str] = &[
    "1234567890", "0123456789", "0987654321", "1234512345", "1122334455", "1qaz2wsx3edc", "zaq12wsxcde",
    "1q2w3e4r5t", "1q2w3e4r5t6y", "q1w2e3r4t5", "qwertyuiop", "qwertzuiop", "asdfghjkl1", "asdfghjklö",
    "yxcvbnm123", "zxcvbnm123", "abcdefghij", "abcdefg123", "abc1234567", "a1b2c3d4e5", "iloveyou12",
    "iloveyou123", "trustno1234", "passw0rd123", "p@ssw0rd123", "pa55w0rd12", "qwerty123456", "qwertz123456",
    "123456789a", "a123456789", "1234567890a", "123456789q", "1234qwer12", "qwer123456", "q123456789",
    "aaaaaa1111", "11111111111", "superman123", "batman1234", "hallo12345", "hallo123456", "schatz1234",
    "ficken1234", "ichliebedich", "ichliebedich1", "lieblingsmensch", "meinpasswort", "meinpasswort1",
    "keinpasswort", "neuespasswort", "passwortneu1", "startstart", "startstart1", "internet123",
    "computer123", "whatever123", "football123", "fussball123", "baseball123", "basketball", "basketball1",
    "sonnenschein", "sonnenschein1", "schmetterling", "blumenwiese", "gummibaerchen", "schokolade1",
];

const COMMON_WORDS: &[&str] = &[
    "password", "passwort", "kennwort", "passwd", "admin", "administrator", "root", "login", "welcome",
    "willkommen", "hallo", "hello", "geheim", "secret", "changeme", "letmein", "master", "test", "testtest",
    "qwertz", "qwerty", "asdfgh", "dragon", "monkey", "sunshine", "princess", "starwars", "pokemon",
    "football", "fussball", "schalke", "bayern", "borussia", "dortmund", "sommer", "winter", "herbst",
    "fruehling", "frühling", "januar", "februar", "dezember", "montag", "freitag", "feuerwehr",
    "feuerwehrmann", "feuerwehrfrau", "florian", "einsatz", "brandschutz", "atemschutz", "loeschzug",
    "löschzug", "feuer", "wasser", "blaulicht", "kommandant", "gruppenfuehrer", "gruppenführer",
    "jugendfeuerwehr", "forga", "f.orga", "iloveyou", "ichliebedich", "schatz", "schatzi", "mausi", "hase",
    "familie", "deutschland",
];

fn core(value: &str) -> String {
    let lower = value.to_lowercase();
    let trimmed: String = lower
        .chars()
        .skip_while(|c| !c.is_alphabetic())
        .collect();
    trimmed
        .chars()
        .rev()
        .skip_while(|c| !c.is_alphabetic())
        .collect::<String>()
        .chars()
        .rev()
        .collect()
}

fn trivial(password: &str) -> bool {
    let chars: Vec<char> = password.chars().collect();
    if chars.iter().collect::<std::collections::HashSet<_>>().len() <= 2 {
        return true;
    }
    let codes: Vec<u32> = password.to_lowercase().chars().map(|c| c as u32).collect();
    if codes.len() < 2 {
        return false;
    }
    let steps: std::collections::HashSet<i32> = codes
        .windows(2)
        .map(|w| w[1] as i32 - w[0] as i32)
        .collect();
    steps.len() == 1 && matches!(steps.iter().next(), Some(1 | -1 | 0))
}

/// Why a new password is refused, or `None`.
pub fn password_problem(password: &str, personal: &[&str]) -> Option<&'static str> {
    let lower = password.to_lowercase();
    if COMMON_PASSWORDS.contains(&lower.as_str()) || COMMON_WORDS.contains(&core(password).as_str()) || trivial(password)
    {
        return Some("auth.passwordCommon");
    }
    let own: Vec<String> = personal
        .iter()
        .flat_map(|value| {
            let text = value.trim().to_lowercase();
            if text.len() < 3 {
                return Vec::new();
            }
            let mut parts = vec![core(text.split('@').next().unwrap_or(""))];
            parts.extend(
                text.split(|c: char| matches!(c, ' ' | '.' | '@' | '_' | '-'))
                    .filter(|p| p.len() >= 4)
                    .map(str::to_string),
            );
            parts
        })
        .filter(|v| !v.is_empty())
        .collect();
    let password_core = core(password);
    if own.iter().any(|v| password_core == *v) {
        return Some("auth.passwordPersonal");
    }
    None
}

pub fn assert_password_allowed(password: &str, personal: &[&str]) -> ApiResult<()> {
    match password_problem(password, personal) {
        Some(code) => Err(ForgaError::bad_request(code)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_frequent_passwords_frequent_words_with_digits_and_trivial_runs() {
        for password in ["1234567890", "Qwertzuiop", "Feuerwehr112!", "Sommer2026", "aaaaaaaaaaaa", "abcdefghijkl"] {
            assert_eq!(password_problem(password, &[]), Some("auth.passwordCommon"), "{password}");
        }
    }

    #[test]
    fn refuses_the_username_name_or_e_mail_address_with_digits() {
        assert_eq!(password_problem("Kommandant.Ahorn2026", &["kommandant.ahorn"]), Some("auth.passwordPersonal"));
        assert_eq!(
            password_problem("Mustermann1990", &["max", "Max Mustermann", "max@example.org"]),
            Some("auth.passwordPersonal")
        );
    }

    #[test]
    fn accepts_other_passwords() {
        assert_eq!(password_problem("sehr-geheim-123", &["admin", "Admin"]), None);
        assert_eq!(password_problem("Leiter Kaffee Wolke 7", &[]), None);
        assert!(password_problem("Xk9!mQp2vL7#", &["admin"]).is_none());
    }
}
