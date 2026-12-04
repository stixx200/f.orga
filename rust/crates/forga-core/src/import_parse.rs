//! CSV / ICS / XLSX parsing matching Nest `parse.ts`.

use calamine::{Data, Reader, Xlsx};
use std::io::Cursor;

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

const ICS_HEADERS: [&str; 6] = ["UID", "SUMMARY", "DTSTART", "DTEND", "DESCRIPTION", "LOCATION"];

fn ics_date(value: &str) -> String {
    let value = value.trim();
    let bytes = value.as_bytes();
    // YYYYMMDD or YYYYMMDDTHHMMSS[Z]
    if bytes.len() >= 8 && bytes[..8].iter().all(|b| b.is_ascii_digit()) {
        let y = &value[0..4];
        let m = &value[4..6];
        let d = &value[6..8];
        if bytes.len() == 8 {
            return format!("{y}-{m}-{d}");
        }
        if bytes.len() >= 15 && bytes[8] == b'T' && bytes[9..15].iter().all(|b| b.is_ascii_digit()) {
            let hh = &value[9..11];
            let mm = &value[11..13];
            let ss = &value[13..15];
            let z = if value.ends_with('Z') { "Z" } else { "" };
            return format!("{y}-{m}-{d}T{hh}:{mm}:{ss}{z}");
        }
    }
    value.to_string()
}

fn ics_text(value: &str) -> String {
    let mut out = value.replace("\\n", "\n").replace("\\N", "\n");
    // unescape \, \; \\
    let mut result = String::with_capacity(out.len());
    let chars: Vec<char> = out.drain(..).collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && matches!(chars[i + 1], ',' | ';' | '\\') {
            result.push(chars[i + 1]);
            i += 2;
        } else {
            result.push(chars[i]);
            i += 1;
        }
    }
    result.trim().to_string()
}

/// Reads VEVENT rows from an iCalendar file (Nest `parseIcs`).
pub fn parse_ics(text: &str) -> ParsedTable {
    let content = text.trim_start_matches('\u{feff}');
    // Unfold continuation lines (RFC 5545).
    let unfolded = {
        let mut s = String::with_capacity(content.len());
        let mut chars = content.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\r' {
                continue;
            }
            if c == '\n' {
                if matches!(chars.peek(), Some(' ' | '\t')) {
                    chars.next();
                    continue;
                }
                s.push('\n');
            } else {
                s.push(c);
            }
        }
        s
    };
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut event: Option<std::collections::HashMap<String, String>> = None;
    for line in unfolded.split('\n') {
        if line == "BEGIN:VEVENT" {
            event = Some(std::collections::HashMap::new());
        } else if line == "END:VEVENT" {
            if let Some(ev) = event.take() {
                rows.push(
                    ICS_HEADERS
                        .iter()
                        .map(|h| ev.get(*h).cloned().unwrap_or_default())
                        .collect(),
                );
            }
        } else if let Some(ref mut ev) = event {
            let Some(sep) = line.find(':') else { continue };
            let name = line[..sep]
                .split(';')
                .next()
                .unwrap_or("")
                .to_uppercase();
            let value = &line[sep + 1..];
            if name == "DTSTART" || name == "DTEND" {
                ev.insert(name, ics_date(value));
            } else if ICS_HEADERS.contains(&name.as_str()) {
                ev.insert(name, ics_text(value));
            }
        }
    }
    ParsedTable {
        headers: ICS_HEADERS.iter().map(|s| (*s).to_string()).collect(),
        rows,
    }
}

fn cell_text(value: &Data) -> String {
    match value {
        Data::Empty => String::new(),
        Data::String(s) => s.trim().to_string(),
        Data::Float(f) => {
            // Whole numbers without decimals (common for IDs).
            if f.fract() == 0.0 && *f >= i64::MIN as f64 && *f <= i64::MAX as f64 {
                format!("{}", *f as i64)
            } else {
                format!("{f}")
            }
        }
        Data::Int(i) => i.to_string(),
        Data::Bool(b) => b.to_string(),
        Data::DateTime(dt) => {
            // Excel serial → approximate ISO via calamine's excel date.
            if let Some(naive) = dt.as_datetime() {
                let iso = naive.format("%Y-%m-%dT%H:%M:%S").to_string();
                if iso.ends_with("T00:00:00") {
                    iso[..10].to_string()
                } else {
                    iso
                }
            } else {
                String::new()
            }
        }
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.trim().to_string(),
        Data::Error(_) => String::new(),
    }
}

/// Reads the first worksheet; first non-empty row = headings (Nest `parseXlsx`).
pub fn parse_xlsx(bytes: &[u8]) -> Result<ParsedTable, &'static str> {
    // Nest refuses zip bombs via central-directory size; refuse huge buffers here.
    if bytes.len() > 10 * 1024 * 1024 {
        return Err("imports.fileTooLarge");
    }
    let mut workbook: Xlsx<_> =
        Xlsx::new(Cursor::new(bytes)).map_err(|_| "imports.unsupportedFormat")?;
    let sheet_name = workbook
        .sheet_names()
        .first()
        .cloned()
        .ok_or("imports.empty")?;
    let range = workbook
        .worksheet_range(&sheet_name)
        .map_err(|_| "imports.empty")?;
    let mut raw_rows: Vec<Vec<String>> = Vec::new();
    for row in range.rows() {
        let cells: Vec<String> = row.iter().map(cell_text).collect();
        if cells.iter().any(|c| !c.is_empty()) {
            raw_rows.push(cells);
        }
    }
    if raw_rows.is_empty() {
        return Ok(ParsedTable {
            headers: vec![],
            rows: vec![],
        });
    }
    let headers = raw_rows.remove(0);
    Ok(trim_table(headers, raw_rows))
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

    #[test]
    fn parse_ics_all_day_local_utc_and_fold() {
        let ics = [
            "BEGIN:VCALENDAR",
            "BEGIN:VEVENT",
            "UID:evd-1@example.org",
            "SUMMARY:EvD Max Test",
            "DTSTART;VALUE=DATE:20261102",
            "DTEND;VALUE=DATE:20261109",
            "DESCRIPTION:Woche 45\\, Bereitschaft",
            "END:VEVENT",
            "BEGIN:VEVENT",
            "UID:evd-2@example.org",
            "SUMMARY:EvD Lena",
            " Test",
            "DTSTART;TZID=Europe/Berlin:20261109T080000",
            "DTEND:20261116T070000Z",
            "END:VEVENT",
            "END:VCALENDAR",
        ]
        .join("\r\n");
        let table = parse_ics(&ics);
        assert_eq!(
            table.rows,
            [
                vec![
                    "evd-1@example.org".to_string(),
                    "EvD Max Test".to_string(),
                    "2026-11-02".to_string(),
                    "2026-11-09".to_string(),
                    "Woche 45, Bereitschaft".to_string(),
                    "".to_string(),
                ],
                vec![
                    "evd-2@example.org".to_string(),
                    "EvD LenaTest".to_string(),
                    "2026-11-09T08:00:00".to_string(),
                    "2026-11-16T07:00:00Z".to_string(),
                    "".to_string(),
                    "".to_string(),
                ],
            ]
        );
    }
}
