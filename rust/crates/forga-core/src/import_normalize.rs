//! Import key normalization matching Nest `libs/core/core-api/src/lib/imports/parse.ts`.

/// Headers + data rows after CSV / sheet parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTable {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

/// Normalized form of a blank cell (`normalizeHeading` never produces `#`).
pub const BLANK_MAPPING: &str = "#empty";

/// Lowercase, umlauts transcribed, everything but letters and digits removed.
pub fn normalize_heading(text: &str) -> String {
    text.to_lowercase()
        .replace('ä', "ae")
        .replace('ö', "oe")
        .replace('ü', "ue")
        .replace('ß', "ss")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

/// What remembered mappings compare: headings like `normalize_heading`, and `BLANK_MAPPING` for blank.
pub fn mapping_normalized(value: &str) -> String {
    let n = normalize_heading(value);
    if n.is_empty() {
        BLANK_MAPPING.to_string()
    } else {
        n
    }
}

/// `TT.MM.JJJJ` / `JJJJ-MM-TT` / `TT.MM.JJ` → `JJJJ-MM-TT`.
pub fn parse_date(text: &str) -> Option<String> {
    let value = text.trim();
    if regex_is_iso_date(value) {
        return Some(value.to_string());
    }
    let parts: Vec<&str> = value.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let (d, m, y) = (parts[0], parts[1], parts[2]);
    if !d.chars().all(|c| c.is_ascii_digit())
        || !m.chars().all(|c| c.is_ascii_digit())
        || !y.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    if d.is_empty() || m.is_empty() || !(y.len() == 2 || y.len() == 4) {
        return None;
    }
    let year = if y.len() == 2 {
        let n: u32 = y.parse().ok()?;
        if n > 30 {
            format!("19{y}")
        } else {
            format!("20{y}")
        }
    } else {
        y.to_string()
    };
    Some(format!(
        "{year}-{:0>2}-{:0>2}",
        m.parse::<u32>().ok()?,
        d.parse::<u32>().ok()?
    ))
}

fn regex_is_iso_date(value: &str) -> bool {
    if value.len() != 10 {
        return false;
    }
    let b = value.as_bytes();
    b[4] == b'-'
        && b[7] == b'-'
        && value[..4].chars().all(|c| c.is_ascii_digit())
        && value[5..7].chars().all(|c| c.is_ascii_digit())
        && value[8..].chars().all(|c| c.is_ascii_digit())
}

/// Words of a name, lowercase and sorted, so "Mustermann Max" equals "Max, Mustermann".
pub fn name_key(text: &str) -> String {
    let lower = text.to_lowercase();
    let mut words: Vec<&str> = lower
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| !w.is_empty())
        .collect();
    words.sort_unstable();
    words.join(" ")
}

/// The only candidate whose name key equals `wanted`; `None` if there is no such candidate or several.
/// Used as the fallback of the person lookup in imports when nobody matches among the members on the event date.
pub fn unique_by_name<T>(wanted: &str, candidates: impl IntoIterator<Item = (String, T)>) -> Option<T> {
    if wanted.is_empty() {
        return None;
    }
    let mut found = None;
    for (key, item) in candidates {
        if key == wanted {
            if found.is_some() {
                return None;
            }
            found = Some(item);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_heading_umlauts_and_punct() {
        assert_eq!(normalize_heading("Straße"), "strasse");
        assert_eq!(normalize_heading("Pers.-Nr."), "persnr");
    }

    #[test]
    fn mapping_normalized_blank() {
        assert_eq!(mapping_normalized("   "), BLANK_MAPPING);
        assert_eq!(mapping_normalized("Straße"), "strasse");
    }

    #[test]
    fn parse_date_german_and_iso() {
        assert_eq!(parse_date("1.5.2000").as_deref(), Some("2000-05-01"));
        assert_eq!(parse_date("2000-05-01").as_deref(), Some("2000-05-01"));
        assert_eq!(parse_date("01.05.85").as_deref(), Some("1985-05-01"));
        assert_eq!(parse_date("morgen"), None);
    }

    #[test]
    fn unique_by_name_rejects_none_and_ambiguous() {
        let c = |keys: &[&str]| keys.iter().enumerate().map(|(i, k)| (k.to_string(), i)).collect::<Vec<_>>();
        assert_eq!(unique_by_name("a b", c(&["a b", "c d"])), Some(0));
        assert_eq!(unique_by_name("a b", c(&["a b", "a b"])), None);
        assert_eq!(unique_by_name("a b", c(&["c d"])), None);
        assert_eq!(unique_by_name("", c(&[""])), None);
        assert_eq!(name_key("Müller, Anna"), name_key("Anna Müller"));
    }
}
