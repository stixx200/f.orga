//! CSV parsing matching Nest `parse.ts` (`parseCsv`).

use crate::import_normalize::ParsedTable;

/// Repeated headings get a counter (`Bezeichnung`, `Bezeichnung (2)`).
fn unique_headings(headers: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashMap::<String, usize>::new();
    headers
        .iter()
        .map(|h| {
            let count = seen.entry(h.clone()).or_insert(0);
            *count += 1;
            if *count == 1 {
                h.clone()
            } else {
                format!("{h} ({count})")
            }
        })
        .collect()
}

fn trim_table(headers: Vec<String>, rows: Vec<Vec<String>>) -> ParsedTable {
    let width = headers.len();
    let headers = unique_headings(&headers);
    let rows = rows
        .into_iter()
        .map(|r| {
            (0..width)
                .map(|i| r.get(i).map(|s| s.trim().to_string()).unwrap_or_default())
                .collect::<Vec<_>>()
        })
        .filter(|r| r.iter().any(|c| !c.is_empty()))
        .collect();
    ParsedTable { headers, rows }
}

/// CSV with `;` or `,` (from heading row), optional BOM and quoted fields.
pub fn parse_csv(text: &str) -> ParsedTable {
    let content = text.trim_start_matches('\u{feff}');
    let first_line = content.split(['\r', '\n']).next().unwrap_or("");
    let semis = first_line.matches(';').count();
    let commas = first_line.matches(',').count();
    let separator = if semis >= commas { ';' } else { ',' };

    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let chars: Vec<char> = content.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let char = chars[i];
        if quoted {
            if char == '"' && chars.get(i + 1) == Some(&'"') {
                field.push('"');
                i += 1;
            } else if char == '"' {
                quoted = false;
            } else {
                field.push(char);
            }
        } else if char == '"' {
            quoted = true;
        } else if char == separator {
            row.push(std::mem::take(&mut field));
        } else if char == '\n' || char == '\r' {
            if char == '\r' && chars.get(i + 1) == Some(&'\n') {
                i += 1;
            }
            row.push(std::mem::take(&mut field));
            rows.push(std::mem::take(&mut row));
        } else {
            field.push(char);
        }
        i += 1;
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    let mut rows = rows
        .into_iter()
        .filter(|r| r.iter().any(|c| !c.trim().is_empty()))
        .collect::<Vec<_>>();
    let headers = if rows.is_empty() {
        Vec::new()
    } else {
        rows.remove(0).into_iter().map(|h| h.trim().to_string()).collect()
    };
    trim_table(headers, rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_semicolons_bom_and_quotes() {
        let table = parse_csv(
            "\u{feff}Vorname;Nachname;Bemerkung\r\nJonas;Keller;\"sagt \"\"hallo\"\"; tschüss\"\r\n;;\r\nLena;Brenner;\r\n",
        );
        assert_eq!(table.headers, ["Vorname", "Nachname", "Bemerkung"]);
        assert_eq!(
            table.rows,
            [
                vec![
                    "Jonas".to_string(),
                    "Keller".to_string(),
                    "sagt \"hallo\"; tschüss".to_string()
                ],
                vec!["Lena".to_string(), "Brenner".to_string(), "".to_string()],
            ]
        );
    }

    #[test]
    fn detects_commas() {
        assert_eq!(
            parse_csv("a,b\n1,2").rows,
            [vec!["1".to_string(), "2".to_string()]]
        );
    }

    #[test]
    fn numbers_duplicate_headings() {
        let table = parse_csv("Bezeichnung;Name;Bezeichnung\nLF;Keller;Abt. Musterstadt");
        assert_eq!(
            table.headers,
            ["Bezeichnung", "Name", "Bezeichnung (2)"]
        );
    }
}
