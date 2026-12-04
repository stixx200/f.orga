//! MP-Feuer transfer archives (`MPTRA_*.zip` with `MPTRA.IFO` and SQLite `transfer.db`).
//! Mirrors Nest `modules/mp-feuer/mp-feuer-api/src/lib/archive/transfer-archive.ts`.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;

use regex::Regex;
use rusqlite::{Connection, types::ValueRef};
use zip::ZipArchive;

const EMPTY_DATE: &str = "1899-12-30";
const MAX_INFO: usize = 64 * 1024;
const PER_ARCHIVE: u64 = 500 * 1024 * 1024;
const TOTAL_LIMIT: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct TransferError {
    pub code: &'static str,
    pub file_name: String,
}

impl TransferError {
    fn new(code: &'static str, file_name: impl Into<String>) -> Self {
        Self { code, file_name: file_name.into() }
    }
}

/// Number, time and unit from the file name.
pub fn transfer_file_name(file_name: &str, index: usize) -> (String, String, String) {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)^MPTRA_(\d+)_([\d_-]*\d)_(.+)\.zip$").unwrap());
    let trimmed = file_name.trim();
    if let Some(c) = re.captures(trimmed) {
        let key = c[1].to_string();
        let stamp: String = c[2].chars().filter(|c| c.is_ascii_digit()).collect();
        let label = c[3].replace('_', " ");
        let label = label.split_whitespace().collect::<Vec<_>>().join(" ");
        (key, stamp, label)
    } else {
        let label = if trimmed.to_lowercase().ends_with(".zip") {
            trimmed[..trimmed.len() - 4].to_string()
        } else {
            trimmed.to_string()
        };
        ((index + 1).to_string(), String::new(), label)
    }
}

/// Of several files with the same archive number, the newest counts.
pub fn newest_files<T>(files: &[T], name: impl Fn(&T) -> &str) -> (Vec<usize>, HashMap<usize, Vec<usize>>) {
    let mut by_key: HashMap<String, Vec<(usize, String)>> = HashMap::new();
    for (index, file) in files.iter().enumerate() {
        let (key, stamp, _) = transfer_file_name(name(file), index);
        by_key.entry(key).or_default().push((index, stamp));
    }
    let mut kept_set = std::collections::HashSet::new();
    let mut superseded: HashMap<usize, Vec<usize>> = HashMap::new();
    for candidates in by_key.values() {
        let mut sorted = candidates.clone();
        sorted.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
        let newest = sorted.last().unwrap().0;
        kept_set.insert(newest);
        superseded.insert(newest, sorted[..sorted.len() - 1].iter().map(|c| c.0).collect());
    }
    let kept: Vec<usize> = files.iter().enumerate().filter(|(i, _)| kept_set.contains(i)).map(|(i, _)| i).collect();
    (kept, superseded)
}

fn unpack(data: &[u8], path: &Path, max_size: u64, file_name: &str) -> Result<(String, u64), TransferError> {
    let cursor = std::io::Cursor::new(data);
    let mut archive = ZipArchive::new(cursor).map_err(|_| TransferError::new("mp-feuer.archiveUnreadable", file_name))?;
    let mut info = String::new();
    let mut size: i64 = -1;
    let mut out = File::create(path).map_err(|_| TransferError::new("mp-feuer.archiveUnreadable", file_name))?;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).map_err(|_| TransferError::new("mp-feuer.archiveUnreadable", file_name))?;
        let name = file.name().to_string();
        if name == "MPTRA.IFO" {
            let mut buf = Vec::new();
            file.read_to_end(&mut buf).map_err(|_| TransferError::new("mp-feuer.archiveUnreadable", file_name))?;
            info = String::from_utf8_lossy(&buf).into_owned();
            if info.len() > MAX_INFO {
                return Err(TransferError::new("mp-feuer.archiveUnreadable", file_name));
            }
        } else if name == "transfer.db" && size < 0 {
            size = 0;
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = file.read(&mut buf).map_err(|_| TransferError::new("mp-feuer.archiveUnreadable", file_name))?;
                if n == 0 {
                    break;
                }
                size += n as i64;
                if size as u64 > max_size {
                    return Err(TransferError::new("mp-feuer.archiveTooLarge", file_name));
                }
                out.write_all(&buf[..n]).map_err(|_| TransferError::new("mp-feuer.archiveUnreadable", file_name))?;
            }
        }
    }
    if size < 0 {
        return Err(TransferError::new("mp-feuer.archiveUnreadable", file_name));
    }
    Ok((info, size as u64))
}

pub struct TransferArchive {
    pub key: String,
    pub file_name: String,
    pub label: String,
    db: Connection,
}

impl TransferArchive {
    pub fn open_all<T>(
        files: &[(String, Vec<u8>)],
        read: impl FnOnce(&[TransferArchive]) -> T,
    ) -> Result<T, TransferError> {
        let dir = tempfile::tempdir().map_err(|_| TransferError::new("mp-feuer.archiveUnreadable", ""))?;
        let mut archives = Vec::new();
        let mut total = 0u64;
        let result = (|| {
            for (index, (name, data)) in files.iter().enumerate() {
                let path = dir.path().join(format!("{index}.db"));
                let max = PER_ARCHIVE.min(TOTAL_LIMIT.saturating_sub(total));
                let (info, size) = unpack(data, &path, max, name)?;
                if !info.to_lowercase().contains("type=transfer") {
                    return Err(TransferError::new("mp-feuer.archiveUnreadable", name.clone()));
                }
                if info.to_lowercase().contains("encrypted=1") {
                    return Err(TransferError::new("mp-feuer.archiveEncrypted", name.clone()));
                }
                total += size;
                let (key, _, label) = transfer_file_name(name, index);
                let unique = if archives.iter().any(|a: &TransferArchive| a.key == key) {
                    format!("{}-{}", key, index + 1)
                } else {
                    key
                };
                let db = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .map_err(|_| TransferError::new("mp-feuer.archiveUnreadable", name.clone()))?;
                archives.push(TransferArchive { key: unique, file_name: name.clone(), label, db });
            }
            Ok(read(&archives))
        })();
        drop(archives);
        let _ = fs::remove_dir_all(dir.path());
        result
    }

    pub fn has(&self, table: &str) -> bool {
        self.db
            .prepare("select 1 from sqlite_master where type = 'table' and name = ?1")
            .ok()
            .and_then(|mut s| s.exists([table]).ok())
            .unwrap_or(false)
    }

    pub fn query(&self, sql: &str) -> Vec<HashMap<String, String>> {
        let Ok(mut stmt) = self.db.prepare(sql) else {
            return Vec::new();
        };
        let columns: Vec<String> = stmt.column_names().iter().map(|c| (*c).to_string()).collect();
        let Ok(mapped) = stmt.query_map([], |row| {
            let mut map = HashMap::new();
            for (i, col) in columns.iter().enumerate() {
                let text = match row.get_ref(i) {
                    Ok(ValueRef::Null) => String::new(),
                    Ok(ValueRef::Text(t)) => String::from_utf8_lossy(t).into_owned(),
                    Ok(ValueRef::Integer(n)) => n.to_string(),
                    Ok(ValueRef::Real(n)) => n.to_string(),
                    Ok(ValueRef::Blob(_)) => String::new(),
                    Err(_) => String::new(),
                };
                let text = if text.starts_with(EMPTY_DATE) {
                    String::new()
                } else if let Some((base, _)) = text.split_once('.') {
                    // strip milliseconds: `YYYY-MM-DD HH:MM:SS.mmm`
                    if base.len() == 19 && base.as_bytes().get(4) == Some(&b'-') {
                        base.to_string()
                    } else {
                        text
                    }
                } else {
                    text
                };
                map.insert(col.clone(), text);
            }
            Ok(map)
        }) else {
            return Vec::new();
        };
        mapped.filter_map(Result::ok).collect()
    }
}

pub fn count_rows(archive: &TransferArchive, table: &str) -> i64 {
    if !archive.has(table) {
        return 0;
    }
    archive
        .query(&format!("select count(*) as n from {table}"))
        .first()
        .and_then(|r| r.get("n").and_then(|n| n.parse().ok()))
        .unwrap_or(0)
}

pub fn group_rows(rows: Vec<HashMap<String, String>>, column: &str) -> HashMap<String, Vec<HashMap<String, String>>> {
    let mut groups: HashMap<String, Vec<HashMap<String, String>>> = HashMap::new();
    for row in rows {
        let key = row.get(column).cloned().unwrap_or_default();
        groups.entry(key).or_default().push(row);
    }
    groups
}

pub struct TransferPerson {
    pub archive: String,
    pub youth: bool,
    pub first_name: String,
    pub last_name: String,
    pub birth_date: String,
    pub left: bool,
    pub row: HashMap<String, String>,
}

pub fn transfer_persons(archives: &[TransferArchive]) -> HashMap<String, TransferPerson> {
    let mut persons = HashMap::new();
    for archive in archives {
        for (table, prefix, youth) in [("PER_STAMM", "PER", false), ("JUG_STAMM", "JUG", true)] {
            if !archive.has(table) {
                continue;
            }
            for row in archive.query(&format!("select * from {table}")) {
                let first_name = row.get(&format!("{prefix}_VORNAME")).map(|s| s.trim().to_string()).unwrap_or_default();
                let last_name = row.get(&format!("{prefix}_NACHNAME")).map(|s| s.trim().to_string()).unwrap_or_default();
                if first_name.is_empty() || last_name.is_empty() {
                    continue;
                }
                let id = row.get(&format!("{prefix}_ID")).cloned().unwrap_or_default();
                let birth_date = row
                    .get(&format!("{prefix}_GEB_DAT"))
                    .map(|s| s.chars().take(10).collect())
                    .unwrap_or_default();
                let left = row.get(&format!("{prefix}_ARCHIV_DAT")).is_some_and(|s| !s.is_empty());
                persons.insert(
                    id,
                    TransferPerson {
                        archive: archive.key.clone(),
                        youth,
                        first_name,
                        last_name,
                        birth_date,
                        left,
                        row,
                    },
                );
            }
        }
    }
    persons
}

pub fn transfer_person_name(person: &TransferPerson) -> String {
    format!("{} {}", person.last_name, person.first_name)
}

pub fn transfer_flag(value: Option<&str>) -> String {
    match value {
        Some("1") => "ja".into(),
        Some(v) if v.eq_ignore_ascii_case("true") => "ja".into(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_transfer_file_name() {
        let (key, stamp, label) = transfer_file_name("MPTRA_01_2026-10-25-074935_Abt._Musterstadt.zip", 0);
        assert_eq!(key, "01");
        assert_eq!(stamp, "20261025074935");
        assert_eq!(label, "Abt. Musterstadt");
    }
}
