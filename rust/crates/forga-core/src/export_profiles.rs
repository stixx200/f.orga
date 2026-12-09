//! Configurable export profiles: a reusable engine that turns rows of a module into a CSV or XLSX file whose columns,
//! order, headers and formats an administrator defines.
//!
//! A module (the "consumer") registers its *sources* ([`SourceDef`]: the columns a profile may choose from) and
//! provides the rows ([`Row`]: values per data source, placeholders for templates, lookup keys for mapping tables).
//! The profiles themselves are stored in the settings of the consumer, so permissions stay with the module.
//! The engine validates profiles ([`validate_profiles`]), renders them ([`render`]) and encodes the result
//! ([`encode`]): delimiter, decimal separator, date format, header row, line ending, encoding, escaping.
//!
//! The TypeScript counterpart of the profile shape is `export-profile.ts` in `core-contracts`.

use std::collections::HashMap;

use chrono::{Datelike, NaiveDate};
use rust_xlsxwriter::{ExcelDateTime, Format, Workbook};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const MAX_PROFILES: usize = 20;
pub const MAX_COLUMNS: usize = 60;
pub const MAX_LOOKUP_ENTRIES: usize = 200;

/// Constant text of a column (a template; lookup tables may override it).
pub const SOURCE_CONSTANT: &str = "constant";
/// Always empty.
pub const SOURCE_EMPTY: &str = "empty";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// Value comes from the row (`Row::cells`); free text, guarded against spreadsheet formulas in CSV files.
    Data,
    /// Value comes from the row and is exported exactly as it is (account numbers, IBAN, numbers).
    Verbatim,
    /// Value is the template of the column (`value`), with placeholders and an optional lookup table.
    Template,
}

#[derive(Debug, Clone, Copy)]
pub struct SourceDef {
    pub key: &'static str,
    pub kind: SourceKind,
}

pub const fn data(key: &'static str) -> SourceDef {
    SourceDef { key, kind: SourceKind::Data }
}

pub const fn verbatim(key: &'static str) -> SourceDef {
    SourceDef { key, kind: SourceKind::Verbatim }
}

pub const fn template(key: &'static str) -> SourceDef {
    SourceDef { key, kind: SourceKind::Template }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct ExportFormat {
    /// `csv` | `xlsx`
    pub kind: String,
    /// `tab` | `;` | `,` (csv)
    pub delimiter: String,
    /// `,` | `.`
    pub decimal_separator: String,
    /// `DD.MM.YYYY` | `YYYY-MM-DD` | `DD.MM.YY`
    pub date_format: String,
    /// `utf-8` | `windows-1252` (csv)
    pub encoding: String,
    /// Byte order mark for UTF-8 (csv); helps Excel to detect the encoding.
    pub bom: bool,
    pub header: bool,
    /// `crlf` | `lf` (csv)
    pub line_ending: String,
}

impl Default for ExportFormat {
    fn default() -> Self {
        Self {
            kind: "csv".into(),
            delimiter: "tab".into(),
            decimal_separator: ",".into(),
            date_format: "DD.MM.YYYY".into(),
            encoding: "utf-8".into(),
            bom: false,
            header: true,
            line_ending: "crlf".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct LookupEntry {
    pub key: String,
    pub value: String,
}

/// Mapping table: the value of the column depends on a key of the row (e.g. the kind or the department).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Lookup {
    pub by: String,
    pub entries: Vec<LookupEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Column {
    pub header: String,
    pub source: String,
    pub value: String,
    pub lookup: Option<Lookup>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Profile {
    pub key: String,
    pub name: String,
    pub format: ExportFormat,
    pub columns: Vec<Column>,
    /// Options of the consumer (e.g. grouping); validated by the consumer.
    pub options: serde_json::Map<String, Value>,
}

/// A value of a data source.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Text(String),
    /// Formatted with two decimals and the decimal separator of the profile.
    Amount(f64),
    Int(i64),
    Date(NaiveDate),
}

#[derive(Debug, Clone, Default)]
pub struct Row {
    pub cells: HashMap<String, Cell>,
    pub placeholders: HashMap<String, String>,
    pub lookup: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutCell {
    pub text: String,
    pub number: Option<f64>,
    /// Amount (two decimals in XLSX) as opposed to a whole number.
    pub amount: bool,
    pub date: Option<NaiveDate>,
}

impl OutCell {
    pub fn text(text: impl Into<String>) -> Self {
        Self { text: text.into(), number: None, amount: false, date: None }
    }
}

/// Why a file could not be produced.
#[derive(Debug, Clone, PartialEq)]
pub enum ExportError {
    UnknownSource(String),
    /// A character the character set of the file cannot represent: the first one, with its column and row (1-based).
    Unmappable { character: char, column: String, row: usize },
    Failed(String),
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExportError::UnknownSource(s) => write!(f, "unknown export source '{s}'"),
            ExportError::Unmappable { character, column, row } => {
                write!(f, "character '{character}' in column '{column}' (row {row}) is not representable")
            }
            ExportError::Failed(m) => write!(f, "{m}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Table {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<OutCell>>,
}

/// Replaces `{name}` with the placeholder values in one pass; unknown placeholders stay as they are.
pub fn apply_template(template: &str, placeholders: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('}') {
            Some(end) => {
                let name = &after[..end];
                match placeholders.get(name) {
                    Some(value) => out.push_str(value),
                    None => {
                        out.push('{');
                        out.push_str(name);
                        out.push('}');
                    }
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

pub fn format_amount(value: f64, decimal_separator: &str) -> String {
    let text = format!("{:.2}", (value * 100.0).round() / 100.0);
    if decimal_separator == "," {
        text.replace('.', ",")
    } else {
        text
    }
}

pub fn format_date(date: NaiveDate, pattern: &str) -> String {
    pattern
        .replace("YYYY", &format!("{:04}", date.year()))
        .replace("YY", &format!("{:02}", date.year() % 100))
        .replace("MM", &format!("{:02}", date.month()))
        .replace("DD", &format!("{:02}", date.day()))
}

fn cell_text(cell: &Cell, format: &ExportFormat) -> OutCell {
    match cell {
        Cell::Text(text) => OutCell::text(text.clone()),
        Cell::Amount(value) => OutCell { text: format_amount(*value, &format.decimal_separator), number: Some(*value), amount: true, date: None },
        Cell::Int(value) => OutCell { text: value.to_string(), number: Some(*value as f64), amount: false, date: None },
        Cell::Date(date) => OutCell { text: format_date(*date, &format.date_format), number: None, amount: false, date: Some(*date) },
    }
}

/// Value of a template column: the entry of the lookup table for the key of the row, else the template itself.
fn template_value(column: &Column, row: &Row) -> String {
    let chosen = column
        .lookup
        .as_ref()
        .and_then(|l| row.lookup.get(&l.by).and_then(|key| l.entries.iter().find(|e| &e.key == key)))
        .map_or(column.value.as_str(), |e| e.value.as_str());
    apply_template(chosen, &row.placeholders)
}

/// Renders the columns of the profile for all rows. A column with an unknown source is an error.
pub fn render(profile: &Profile, sources: &[SourceDef], rows: &[Row]) -> Result<Table, ExportError> {
    let mut plan: Vec<(&Column, Option<SourceKind>)> = Vec::new();
    for column in &profile.columns {
        let kind = match column.source.as_str() {
            SOURCE_EMPTY => None,
            SOURCE_CONSTANT => Some(SourceKind::Template),
            other => Some(
                sources
                    .iter()
                    .find(|s| s.key == other)
                    .ok_or_else(|| ExportError::UnknownSource(other.to_string()))?
                    .kind,
            ),
        };
        plan.push((column, kind));
    }
    let headers = profile.columns.iter().map(|c| c.header.clone()).collect();
    let rows = rows
        .iter()
        .map(|row| {
            plan.iter()
                .map(|(column, kind)| match kind {
                    None => OutCell::text(""),
                    Some(SourceKind::Template) => OutCell::text(template_value(column, row)),
                    Some(SourceKind::Data | SourceKind::Verbatim) => row
                        .cells
                        .get(&column.source)
                        .map(|c| cell_text(c, &profile.format))
                        .unwrap_or_else(|| OutCell::text("")),
                })
                .collect()
        })
        .collect();
    Ok(Table { headers, rows })
}

pub struct Encoded {
    pub bytes: Vec<u8>,
    pub content_type: &'static str,
    pub extension: &'static str,
}

fn delimiter_of(format: &ExportFormat) -> char {
    match format.delimiter.as_str() {
        ";" => ';',
        "," => ',',
        _ => '\t',
    }
}

/// Plain number with an optional sign and one decimal separator ("-5,00", "12.5").
fn looks_numeric(text: &str) -> bool {
    let t = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (int, frac) = t.split_once([',', '.']).map_or((t, Some("0")), |(a, b)| (a, Some(b)));
    !int.is_empty() && int.chars().all(|c| c.is_ascii_digit()) && frac.is_some_and(|f| f.chars().all(|c| c.is_ascii_digit()))
}

/// Quotes a cell when it contains the delimiter, a quote or a line break. Free text (`guarded`) that a spreadsheet
/// would read as a formula (`=`, `+`, `-`, `@`, tab, carriage return) is prefixed with an apostrophe unless it is a
/// plain number; verbatim columns and numbers are never changed.
fn csv_cell(cell: &OutCell, guarded: bool, delimiter: char) -> String {
    let mut text = cell.text.clone();
    if guarded && cell.number.is_none() && text.starts_with(['=', '+', '-', '@', '\t', '\r']) && !looks_numeric(&text) {
        text.insert(0, '\'');
    }
    if text.contains([delimiter, '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

fn windows_1252_byte(c: char) -> Option<u8> {
    let code = c as u32;
    if code < 0x80 || (0xA0..=0xFF).contains(&code) {
        return Some(code as u8);
    }
    Some(match c {
        '€' => 0x80,
        '‚' => 0x82,
        'ƒ' => 0x83,
        '„' => 0x84,
        '…' => 0x85,
        '†' => 0x86,
        '‡' => 0x87,
        'ˆ' => 0x88,
        '‰' => 0x89,
        'Š' => 0x8A,
        '‹' => 0x8B,
        'Œ' => 0x8C,
        'Ž' => 0x8E,
        '‘' => 0x91,
        '’' => 0x92,
        '“' => 0x93,
        '”' => 0x94,
        '•' => 0x95,
        '–' => 0x96,
        '—' => 0x97,
        '˜' => 0x98,
        '™' => 0x99,
        'š' => 0x9A,
        '›' => 0x9B,
        'œ' => 0x9C,
        'ž' => 0x9E,
        'Ÿ' => 0x9F,
        _ => return None,
    })
}

/// Characters of the file that Windows-1252 cannot represent (distinct, in order of appearance), with the first
/// position; empty for other encodings and XLSX.
pub fn unmappable(profile: &Profile, table: &Table) -> Vec<(char, String, usize)> {
    if profile.format.kind != "csv" || profile.format.encoding != "windows-1252" {
        return vec![];
    }
    let mut found: Vec<(char, String, usize)> = Vec::new();
    let mut scan = |text: &str, column: &str, row: usize| {
        for c in text.chars() {
            if windows_1252_byte(c).is_none() && !found.iter().any(|(f, _, _)| *f == c) {
                found.push((c, column.to_string(), row));
            }
        }
    };
    for (i, h) in table.headers.iter().enumerate() {
        scan(h, &table.headers[i], 0);
    }
    for (r, cells) in table.rows.iter().enumerate() {
        for (i, c) in cells.iter().enumerate() {
            scan(&c.text, &table.headers[i], r + 1);
        }
    }
    found
}

/// Encodes the table as file of the profile format. `text_columns` are the column indexes whose cells come from data
/// sources (formula guard); pass the result of [`data_columns`].
pub fn encode(profile: &Profile, table: &Table, text_columns: &[bool]) -> Result<Encoded, ExportError> {
    let format = &profile.format;
    if format.kind == "xlsx" {
        let failed = |e: rust_xlsxwriter::XlsxError| ExportError::Failed(e.to_string());
        let mut workbook = Workbook::new();
        let sheet = workbook.add_worksheet();
        let bold = Format::new().set_bold();
        let money = Format::new().set_num_format("#,##0.00");
        let whole = Format::new().set_num_format("0");
        let day = Format::new().set_num_format(match format.date_format.as_str() {
            "YYYY-MM-DD" => "yyyy-mm-dd",
            "DD.MM.YY" => "dd.mm.yy",
            _ => "dd.mm.yyyy",
        });
        let mut row = 0u32;
        if format.header {
            for (c, header) in table.headers.iter().enumerate() {
                sheet.write_string_with_format(0, c as u16, header, &bold).map_err(failed)?;
            }
            row = 1;
        }
        for cells in &table.rows {
            for (c, cell) in cells.iter().enumerate() {
                let c = c as u16;
                if let Some(n) = cell.number {
                    sheet.write_number_with_format(row, c, n, if cell.amount { &money } else { &whole }).map_err(failed)?;
                } else if let Some(d) = cell.date {
                    let date = ExcelDateTime::from_ymd(d.year() as u16, d.month() as u8, d.day() as u8).map_err(failed)?;
                    sheet.write_datetime_with_format(row, c, &date, &day).map_err(failed)?;
                } else {
                    sheet.write_string(row, c, &cell.text).map_err(failed)?;
                }
            }
            row += 1;
        }
        let bytes = workbook.save_to_buffer().map_err(failed)?;
        return Ok(Encoded {
            bytes,
            content_type: "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            extension: "xlsx",
        });
    }
    let delimiter = delimiter_of(format);
    let eol = if format.line_ending == "lf" { "\n" } else { "\r\n" };
    let mut text = String::new();
    if format.header {
        let headers: Vec<String> = table
            .headers
            .iter()
            .map(|h| csv_cell(&OutCell::text(h.clone()), false, delimiter))
            .collect();
        text.push_str(&headers.join(&delimiter.to_string()));
        text.push_str(eol);
    }
    for cells in &table.rows {
        let line: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(i, c)| csv_cell(c, text_columns.get(i).copied().unwrap_or(false), delimiter))
            .collect();
        text.push_str(&line.join(&delimiter.to_string()));
        text.push_str(eol);
    }
    let bytes = if format.encoding == "windows-1252" {
        if let Some((character, column, row)) = unmappable(profile, table).into_iter().next() {
            return Err(ExportError::Unmappable { character, column, row });
        }
        text.chars().filter_map(windows_1252_byte).collect()
    } else if format.bom {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend(text.into_bytes());
        bytes
    } else {
        text.into_bytes()
    };
    let content_type = if format.encoding == "windows-1252" {
        "text/csv; charset=windows-1252"
    } else {
        "text/csv; charset=utf-8"
    };
    Ok(Encoded { bytes, content_type, extension: if format.delimiter == "tab" { "txt" } else { "csv" } })
}

/// Which columns hold free text that the formula guard applies to (data and template columns, not verbatim ones).
pub fn data_columns(profile: &Profile, sources: &[SourceDef]) -> Vec<bool> {
    profile
        .columns
        .iter()
        .map(|c| {
            c.source == SOURCE_CONSTANT
                || sources.iter().any(|s| s.key == c.source && matches!(s.kind, SourceKind::Data | SourceKind::Template))
        })
        .collect()
}

/// Reads and renders in one step.
pub fn render_file(profile: &Profile, sources: &[SourceDef], rows: &[Row]) -> Result<Encoded, ExportError> {
    let table = render(profile, sources, rows)?;
    encode(profile, &table, &data_columns(profile, sources))
}

/// Filename-safe stem: ASCII letters, digits, `-` and `_`.
pub fn safe_file_stem(text: &str) -> String {
    let stem: String = text
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if stem.is_empty() { "export".into() } else { stem }
}

// ----- validation -----

fn issue(path: &str, code: &str, message: &str) -> Value {
    json!({ "path": path, "code": code, "message": message })
}

fn enum_in(value: &Value, allowed: &[&str]) -> bool {
    value.as_str().is_some_and(|s| allowed.contains(&s))
}

/// Validates a list of profiles (the same rules as `ExportProfile` in `core-contracts`). `lookup_keys` are the keys
/// lookup tables may use (`by`), `placeholders` the names allowed in `{…}` of templates, `path` is the settings path of the list, e.g. `exportProfiles`.
pub fn validate_profiles(raw: &Value, sources: &[SourceDef], lookup_keys: &[&str], placeholders: &[&str], path: &str, issues: &mut Vec<Value>) {
    let Some(list) = raw.as_array() else {
        issues.push(issue(path, "invalid_type", "Expected array"));
        return;
    };
    if list.len() > MAX_PROFILES {
        issues.push(issue(path, "too_big", &format!("Array must contain at most {MAX_PROFILES} element(s)")));
    }
    let mut keys: Vec<&str> = Vec::new();
    for (i, profile) in list.iter().enumerate() {
        let p = format!("{path}.{i}");
        let Some(obj) = profile.as_object() else {
            issues.push(issue(&p, "invalid_type", "Expected object"));
            continue;
        };
        match obj.get("key").and_then(Value::as_str) {
            Some(key) if is_key(key) => {
                if keys.contains(&key) {
                    issues.push(issue(&format!("{p}.key"), "custom", "Duplicate profile key"));
                }
                keys.push(key);
            }
            _ => issues.push(issue(&format!("{p}.key"), "invalid_string", "Invalid profile key")),
        }
        match obj.get("name").and_then(Value::as_str).map(str::trim) {
            Some(name) if !name.is_empty() && name.chars().count() <= 80 => {}
            _ => issues.push(issue(&format!("{p}.name"), "invalid_string", "Name must have 1 to 80 characters")),
        }
        if let Some(format) = obj.get("format") {
            let f = format!("{p}.format");
            match format.as_object() {
                None => issues.push(issue(&f, "invalid_type", "Expected object")),
                Some(fo) => {
                    let checks: [(&str, &[&str]); 6] = [
                        ("kind", &["csv", "xlsx"]),
                        ("delimiter", &["tab", ";", ","]),
                        ("decimalSeparator", &[",", "."]),
                        ("dateFormat", &["DD.MM.YYYY", "YYYY-MM-DD", "DD.MM.YY"]),
                        ("encoding", &["utf-8", "windows-1252"]),
                        ("lineEnding", &["crlf", "lf"]),
                    ];
                    for (key, allowed) in checks {
                        if let Some(v) = fo.get(key) {
                            if !enum_in(v, allowed) {
                                issues.push(issue(&format!("{f}.{key}"), "invalid_enum_value", &format!("Expected {}", allowed.join(" | "))));
                            }
                        }
                    }
                    for key in ["bom", "header"] {
                        if fo.get(key).is_some_and(|v| !v.is_boolean()) {
                            issues.push(issue(&format!("{f}.{key}"), "invalid_type", "Expected boolean"));
                        }
                    }
                }
            }
        }
        if let Some(options) = obj.get("options") {
            if !options.is_object() {
                issues.push(issue(&format!("{p}.options"), "invalid_type", "Expected object"));
            }
        }
        let Some(columns) = obj.get("columns").and_then(Value::as_array) else {
            issues.push(issue(&format!("{p}.columns"), "invalid_type", "Expected array"));
            continue;
        };
        if columns.is_empty() || columns.len() > MAX_COLUMNS {
            issues.push(issue(&format!("{p}.columns"), "invalid_length", &format!("Between 1 and {MAX_COLUMNS} columns")));
        }
        for (j, column) in columns.iter().enumerate() {
            let c = format!("{p}.columns.{j}");
            let Some(co) = column.as_object() else {
                issues.push(issue(&c, "invalid_type", "Expected object"));
                continue;
            };
            if co.get("header").and_then(Value::as_str).is_none_or(|h| h.chars().count() > 80) {
                issues.push(issue(&format!("{c}.header"), "invalid_string", "Header must be text up to 80 characters"));
            }
            match co.get("source").and_then(Value::as_str) {
                Some(s) if s == SOURCE_EMPTY || s == SOURCE_CONSTANT || sources.iter().any(|d| d.key == s) => {}
                _ => issues.push(issue(&format!("{c}.source"), "invalid_enum_value", "Unknown source")),
            }
            if co.get("value").is_some_and(|v| v.as_str().is_none_or(|s| s.chars().count() > 500)) {
                issues.push(issue(&format!("{c}.value"), "invalid_string", "Value must be text up to 500 characters"));
            }
            let templated = co.get("source").and_then(Value::as_str).is_some_and(|s| {
                s == SOURCE_CONSTANT || sources.iter().any(|d| d.key == s && d.kind == SourceKind::Template)
            });
            if templated {
                if let Some(name) = co.get("value").and_then(Value::as_str).and_then(|t| unknown_placeholder(t, placeholders)) {
                    issues.push(issue(&format!("{c}.value"), "unknown_placeholder", &format!("Unknown placeholder {{{name}}}")));
                }
                for (k, entry) in co.get("lookup").and_then(|l| l.get("entries")).and_then(Value::as_array).into_iter().flatten().enumerate() {
                    if let Some(name) = entry.get("value").and_then(Value::as_str).and_then(|t| unknown_placeholder(t, placeholders)) {
                        issues.push(issue(&format!("{c}.lookup.entries.{k}.value"), "unknown_placeholder", &format!("Unknown placeholder {{{name}}}")));
                    }
                }
            }
            if let Some(lookup) = co.get("lookup").filter(|v| !v.is_null()) {
                let l = format!("{c}.lookup");
                match lookup.as_object() {
                    None => issues.push(issue(&l, "invalid_type", "Expected object")),
                    Some(lo) => {
                        if !lo.get("by").is_some_and(|v| enum_in(v, lookup_keys)) {
                            issues.push(issue(&format!("{l}.by"), "invalid_enum_value", &format!("Expected {}", lookup_keys.join(" | "))));
                        }
                        match lo.get("entries").and_then(Value::as_array) {
                            Some(entries) if entries.len() <= MAX_LOOKUP_ENTRIES => {
                                for (k, entry) in entries.iter().enumerate() {
                                    let ok = entry.get("key").and_then(Value::as_str).is_some_and(|s| !s.is_empty() && s.chars().count() <= 80)
                                        && entry.get("value").and_then(Value::as_str).is_some_and(|s| s.chars().count() <= 500);
                                    if !ok {
                                        issues.push(issue(&format!("{l}.entries.{k}"), "invalid_string", "Entry needs a key and a value"));
                                    }
                                }
                            }
                            _ => issues.push(issue(&format!("{l}.entries"), "invalid_type", "Expected up to 200 entries")),
                        }
                    }
                }
            }
        }
    }
}

/// The first `{name}` of the template that is not in `allowed`.
pub fn unknown_placeholder(template: &str, allowed: &[&str]) -> Option<String> {
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        let end = after.find('}')?;
        let name = &after[..end];
        if !allowed.contains(&name) {
            return Some(name.to_string());
        }
        rest = &after[end + 1..];
    }
    None
}

fn is_key(key: &str) -> bool {
    let mut chars = key.chars();
    key.len() <= 40
        && chars.next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCES: &[SourceDef] = &[data("name"), data("amount"), data("on"), template("text")];

    fn profile(columns: Vec<Column>, format: ExportFormat) -> Profile {
        Profile { key: "p".into(), name: "P".into(), format, columns, options: Default::default() }
    }

    fn column(header: &str, source: &str, value: &str) -> Column {
        Column { header: header.into(), source: source.into(), value: value.into(), lookup: None }
    }

    fn row(name: &str, amount: f64) -> Row {
        let mut r = Row::default();
        r.cells.insert("name".into(), Cell::Text(name.into()));
        r.cells.insert("amount".into(), Cell::Amount(amount));
        r.cells.insert("on".into(), Cell::Date(NaiveDate::from_ymd_opt(2026, 7, 5).unwrap()));
        r.placeholders.insert("kind".into(), "Einsätze".into());
        r.placeholders.insert("period".into(), "1. Halbjahr 2026".into());
        r.lookup.insert("kind".into(), "incidents".into());
        r
    }

    fn text(bytes: &[u8]) -> String {
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn templates_replace_known_placeholders_once() {
        let mut p = HashMap::new();
        p.insert("a".to_string(), "{b}".to_string());
        p.insert("b".to_string(), "x".to_string());
        assert_eq!(apply_template("1 {a} {b} {zzz} {open", &p), "1 {b} x {zzz} {open");
    }

    #[test]
    fn amounts_and_dates_follow_the_format() {
        assert_eq!(format_amount(60.0, ","), "60,00");
        assert_eq!(format_amount(1234.5, "."), "1234.50");
        assert_eq!(format_amount(-0.005, ","), "-0,01");
        let d = NaiveDate::from_ymd_opt(2026, 7, 5).unwrap();
        assert_eq!(format_date(d, "DD.MM.YYYY"), "05.07.2026");
        assert_eq!(format_date(d, "YYYY-MM-DD"), "2026-07-05");
        assert_eq!(format_date(d, "DD.MM.YY"), "05.07.26");
    }

    #[test]
    fn renders_tab_separated_with_header_and_empty_columns() {
        let p = profile(
            vec![column("Name", "name", ""), column("Betrag", "amount", ""), column("x", "empty", "ignored"), column("Text", "text", "A {kind} {period}"), column("K", "constant", "k"), column("D", "on", "")],
            ExportFormat::default(),
        );
        let out = render_file(&p, SOURCES, &[row("Max", 60.0)]).unwrap();
        assert_eq!(text(&out.bytes), "Name\tBetrag\tx\tText\tK\tD\r\nMax\t60,00\t\tA Einsätze 1. Halbjahr 2026\tk\t05.07.2026\r\n");
        assert_eq!(out.extension, "txt");
    }

    #[test]
    fn lookup_overrides_the_value_by_key_with_fallback() {
        let mut c = column("G", "constant", "default");
        c.lookup = Some(Lookup { by: "kind".into(), entries: vec![LookupEntry { key: "incidents".into(), value: "4711 {kind}".into() }] });
        let p = profile(vec![c], ExportFormat { header: false, ..Default::default() });
        let mut other = row("B", 1.0);
        other.lookup.insert("kind".into(), "training".into());
        let out = render_file(&p, SOURCES, &[row("A", 1.0), other]).unwrap();
        assert_eq!(text(&out.bytes), "4711 Einsätze\r\ndefault\r\n");
    }

    #[test]
    fn escapes_delimiter_quotes_newlines_and_formulas() {
        let f = ExportFormat { delimiter: ";".into(), line_ending: "lf".into(), ..Default::default() };
        let p = profile(vec![column("H;1", "name", "")], f);
        let rows: Vec<Row> = ["a;b", "say \"hi\"", "two\nlines", "=SUM(A1)", "plain"].iter().map(|n| row(n, 1.0)).collect();
        let out = render_file(&p, SOURCES, &rows).unwrap();
        assert_eq!(text(&out.bytes), "\"H;1\"\n\"a;b\"\n\"say \"\"hi\"\"\"\n\"two\nlines\"\n'=SUM(A1)\nplain\n");
        assert_eq!(out.extension, "csv");
    }

    #[test]
    fn negative_amounts_are_not_prefixed() {
        let p = profile(vec![column("B", "amount", "")], ExportFormat { header: false, ..Default::default() });
        let out = render_file(&p, SOURCES, &[row("A", -5.5)]).unwrap();
        assert_eq!(text(&out.bytes), "-5,50\r\n");
    }

    #[test]
    fn comma_delimiter_with_decimal_point_and_bom() {
        let f = ExportFormat { delimiter: ",".into(), decimal_separator: ".".into(), bom: true, ..Default::default() };
        let p = profile(vec![column("B", "amount", "")], f);
        let out = render_file(&p, SOURCES, &[row("A", 2.5)]).unwrap();
        assert_eq!(&out.bytes[..3], &[0xEF, 0xBB, 0xBF]);
        assert_eq!(text(&out.bytes[3..]), "B\r\n2.50\r\n");
    }

    #[test]
    fn windows_1252_encoding_maps_umlauts_and_euro() {
        let f = ExportFormat { encoding: "windows-1252".into(), header: false, ..Default::default() };
        let p = profile(vec![column("T", "constant", "Müller € ß")], f);
        let out = render_file(&p, SOURCES, &[row("A", 1.0)]).unwrap();
        assert_eq!(out.bytes, vec![b'M', 0xFC, b'l', b'l', b'e', b'r', b' ', 0x80, b' ', 0xDF, b'\r', b'\n']);
    }

    #[test]
    fn windows_1252_refuses_unrepresentable_characters_and_names_them() {
        let f = ExportFormat { encoding: "windows-1252".into(), ..Default::default() };
        let p = profile(vec![column("Name", "name", "")], f);
        let rows = [row("Anna", 1.0), row("Łukasz Novák Őz", 1.0)];
        match render_file(&p, SOURCES, &rows) {
            Err(ExportError::Unmappable { character, column, row }) => assert_eq!((character, column.as_str(), row), ('Ł', "Name", 2)),
            other => panic!("expected an error, got {:?}", other.map(|e| e.bytes)),
        }
        let table = render(&p, SOURCES, &rows).unwrap();
        let found: Vec<char> = unmappable(&p, &table).into_iter().map(|(c, _, _)| c).collect();
        assert_eq!(found, vec!['Ł', 'Ő']);
        // UTF-8 represents everything.
        let utf = profile(vec![column("Name", "name", "")], ExportFormat::default());
        assert!(unmappable(&utf, &render(&utf, SOURCES, &rows).unwrap()).is_empty());
    }

    #[test]
    fn formula_guard_covers_free_text_but_not_verbatim_columns_or_numbers() {
        let sources: &[SourceDef] = &[data("name"), verbatim("account"), template("text")];
        let p = profile(vec![column("N", "name", ""), column("A", "account", ""), column("T", "text", "=1+1"), column("C", "constant", "-5,00")], ExportFormat { header: false, ..Default::default() });
        let mut r = Row::default();
        r.cells.insert("name".into(), Cell::Text("\tcmd".into()));
        r.cells.insert("account".into(), Cell::Text("-123".into()));
        let out = render_file(&p, sources, &[r]).unwrap();
        // The guarded cell contains the tab delimiter and is therefore quoted.
        assert_eq!(text(&out.bytes), "\"'\tcmd\"\t-123\t'=1+1\t-5,00\r\n");
    }

    #[test]
    fn unknown_placeholders_are_found() {
        assert_eq!(unknown_placeholder("a {kind} {kindd}", &["kind"]), Some("kindd".into()));
        assert_eq!(unknown_placeholder("a {kind} {", &["kind"]), None);
    }

    #[test]
    fn xlsx_is_a_zip_archive() {
        let p = profile(vec![column("B", "amount", "")], ExportFormat { kind: "xlsx".into(), ..Default::default() });
        let out = render_file(&p, SOURCES, &[row("A", 2.5)]).unwrap();
        assert_eq!(&out.bytes[..2], b"PK");
        assert_eq!(out.extension, "xlsx");
    }

    #[test]
    fn unknown_source_is_an_error() {
        let p = profile(vec![column("B", "nope", "")], ExportFormat::default());
        assert!(render(&p, SOURCES, &[row("A", 1.0)]).is_err());
    }

    #[test]
    fn validation_reports_bad_profiles() {
        let mut issues = Vec::new();
        let raw = json!([
            { "key": "ok", "name": "Ok", "format": { "delimiter": "x" }, "columns": [{ "header": "a", "source": "name" }, { "header": "b", "source": "zzz" }] },
            { "key": "ok", "name": "", "columns": [] },
            { "key": "Bad Key", "name": "N", "columns": [{ "header": "a", "source": "constant", "value": "{nope}", "lookup": { "by": "other", "entries": [] } }] }
        ]);
        validate_profiles(&raw, SOURCES, &["kind"], &["kind"], "exportProfiles", &mut issues);
        let paths: Vec<&str> = issues.iter().map(|i| i["path"].as_str().unwrap()).collect();
        for expected in [
            "exportProfiles.0.format.delimiter",
            "exportProfiles.0.columns.1.source",
            "exportProfiles.1.key",
            "exportProfiles.1.name",
            "exportProfiles.1.columns",
            "exportProfiles.2.key",
            "exportProfiles.2.columns.0.lookup.by",
            "exportProfiles.2.columns.0.value",
        ] {
            assert!(paths.contains(&expected), "missing {expected} in {paths:?}");
        }
        let mut none = Vec::new();
        validate_profiles(&json!([{ "key": "a", "name": "A", "columns": [{ "header": "x", "source": "empty" }] }]), SOURCES, &["kind"], &["kind"], "p", &mut none);
        assert!(none.is_empty(), "{none:?}");
    }
}
