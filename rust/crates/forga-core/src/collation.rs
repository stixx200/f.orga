//! Approximation of `String.prototype.localeCompare` (ICU): punctuation before digits before letters, letters
//! case-insensitive with umlauts after their base letter; on a tie lower case comes first.

use std::cmp::Ordering;

fn fold(c: char) -> (u8, char) {
    if c.is_alphabetic() {
        let base = match c {
            'ä' | 'Ä' => 'a',
            'ö' | 'Ö' => 'o',
            'ü' | 'Ü' => 'u',
            'é' | 'è' | 'ê' | 'É' => 'e',
            other => other.to_lowercase().next().unwrap_or(other),
        };
        (2, base)
    } else if c.is_numeric() {
        (1, c)
    } else {
        (0, c)
    }
}

pub fn locale_compare(a: &str, b: &str) -> Ordering {
    let ka: Vec<(u8, char)> = a.chars().map(fold).collect();
    let kb: Vec<(u8, char)> = b.chars().map(fold).collect();
    ka.cmp(&kb).then_with(|| {
        // lower case before upper case, plain letter before its umlaut
        for (x, y) in a.chars().zip(b.chars()) {
            if x != y {
                return match (x.is_lowercase(), y.is_lowercase()) {
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    _ => x.cmp(&y),
                };
            }
        }
        a.len().cmp(&b.len())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dash_comes_first_and_case_is_ignored() {
        let mut names = vec!["Bauer, Sebastian", "–", "adler, Anna", "Zimmermann"];
        names.sort_by(|a, b| locale_compare(a, b));
        assert_eq!(names, vec!["–", "adler, Anna", "Bauer, Sebastian", "Zimmermann"]);
    }
}
