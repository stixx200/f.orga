//! CSV / ICS / XLSX parsing matching Nest `parse.ts`.

use calamine::{Data, Reader, Xlsx};
use std::io::Cursor;

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Europe::Berlin;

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

/// Columns of the table a calendar file becomes.
pub const ICS_HEADERS: [&str; 6] = ["UID", "SUMMARY", "DTSTART", "DTEND", "DESCRIPTION", "LOCATION"];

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

/// A begin or end of the calendar table as a point in time (dates and times without zone are Europe/Berlin).
pub fn calendar_time(value: &str) -> Option<DateTime<Utc>> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(d) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        let local = Berlin
            .from_local_datetime(&d.and_hms_opt(0, 0, 0)?)
            .single()?;
        return Some(local.with_timezone(&Utc));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S") {
        let local = Berlin.from_local_datetime(&ndt).single()?;
        return Some(local.with_timezone(&Utc));
    }
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|d| d.with_timezone(&Utc))
        .or_else(|| {
            // Nest `new Date(value)` fallback
            DateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%SZ")
                .ok()
                .map(|d| d.with_timezone(&Utc))
        })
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

/// Largest unpacked size of an Excel file (all parts together).
pub const MAX_UNPACKED_XLSX: u64 = 100 * 1024 * 1024;

/// Sum of the uncompressed sizes in the zip's central directory, read without unpacking anything.
/// `None` if it is no readable zip or uses ZIP64 (sizes beyond 4 GB) – both are refused (Nest `zipUnpackedSize`).
pub fn zip_unpacked_size(buffer: &[u8]) -> Option<u64> {
    let u16_at = |at: usize| buffer.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let u32_at = |at: usize| buffer.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let search_from = buffer.len().saturating_sub(65_557);
    let end = (search_from..=buffer.len().checked_sub(22)?)
        .rev()
        .find(|&i| u32_at(i) == Some(0x0605_4b50))?;
    let entries = u16_at(end + 10)?;
    let mut offset = u32_at(end + 16)? as usize;
    let mut total: u64 = 0;
    for _ in 0..entries {
        if offset + 46 > buffer.len() || u32_at(offset)? != 0x0201_4b50 {
            return None;
        }
        let size = u32_at(offset + 24)?;
        if size == 0xffff_ffff {
            return None;
        }
        total += u64::from(size);
        offset += 46 + usize::from(u16_at(offset + 28)?) + usize::from(u16_at(offset + 30)?) + usize::from(u16_at(offset + 32)?);
    }
    Some(total)
}

/// Reads the first worksheet; first non-empty row = headings (Nest `parseXlsx`).
pub fn parse_xlsx(bytes: &[u8]) -> Result<ParsedTable, &'static str> {
    // Zip bombs are refused before unpacking, by the sizes in the central directory (Nest `parseXlsx`).
    match zip_unpacked_size(bytes) {
        Some(unpacked) if unpacked <= MAX_UNPACKED_XLSX => {}
        _ => return Err("imports.fileTooLarge"),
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

    /// A minimal stored (uncompressed) zip with one entry of the given size.
    fn stored_zip(name: &str, size: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&[0u8; 16]);
        central.extend_from_slice(&size.to_le_bytes()); // compressed size
        central.extend_from_slice(&size.to_le_bytes()); // uncompressed size at offset 24
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0u8; 16]); // extra, comment, disk, attributes, local header offset
        central.extend_from_slice(name.as_bytes());
        let offset = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn reads_the_unpacked_size_of_a_zip_and_refuses_other_data() {
        assert_eq!(zip_unpacked_size(&stored_zip("a.xml", 1234)), Some(1234));
        assert_eq!(zip_unpacked_size(&stored_zip("a.xml", 0xffff_ffff)), None);
        assert_eq!(zip_unpacked_size(b"no zip at all, just text"), None);
        assert_eq!(zip_unpacked_size(b""), None);
    }

    #[test]
    fn the_unpacked_size_of_a_real_excel_file_is_read_and_the_file_is_parsed() {
        let sheet = crate::documents::StyledSheet {
            name: "A".into(),
            title: "t".into(),
            subtitle: "s".into(),
            headers: vec!["x".into()],
            rows: vec![vec!["y".into()]],
            widths: vec![10.0],
            numeric: vec![],
            purpose: None,
            footer: None,
        };
        let bytes = crate::documents::render_styled_workbook(&[sheet]).unwrap();
        assert!(zip_unpacked_size(&bytes).unwrap() > bytes.len() as u64);
        assert!(parse_xlsx(&bytes).is_ok());
    }

    #[test]
    fn refuses_a_zip_bomb_before_unpacking() {
        let bomb = stored_zip("xl/sheet.xml", (MAX_UNPACKED_XLSX + 1) as u32);
        assert_eq!(parse_xlsx(&bomb).err(), Some("imports.fileTooLarge"));
        assert_eq!(parse_xlsx(b"no zip at all").err(), Some("imports.fileTooLarge"));
    }
}
