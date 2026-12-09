//! Incident personnel import (`incidents.personnel`) – Nest `PersonnelImport.run`.
//!
//! One row per person and report. Incident = dispatch number, report = department (operational departments only) or
//! brigade-wide unit (e.g. duty officer) + incident number + begin. Release status, primary report and statistics have
//! columns of their own. Importing again only replaces reports nobody has edited since (`managed_by` set).
//! The source status has three values: draft, released for compensation, released for billing. A report is released
//! for compensation (and locked) from either release status; the release for billing exists in f.orga on the incident
//! only: it is set when every imported report of the incident is released for billing in the source and every report
//! of the incident is released. A re-import sets status, lock and incident release from the source (it also lifts them
//! when the source took a release back, but never a release a person made in f.orga), because any action of a person in
//! f.orga clears `managed_by` and the report is then no longer touched.
//!
//! The import runs in one transaction: an apply is taken over completely or not at all, a dry run executes the same
//! statements and rolls them back, so the preview shows what the apply would do (numbers, primary reports, …).
//! After commit (apply only): `incidents.incident.created` for new incidents, and MP-Feuer release announces via
//! `externalEventsFrom` (`report.released` / `report.unlocked` with reason `mp-feuer`). History (`core.history`) is
//! written for created/updated incidents and reports, for createKeywords alarm keywords, and for replaced report
//! children (personnel, vehicles, involved parties, other agencies) inside the transaction — Nest HistorySubscriber
//! on flush.
//!
//! Lookups for the import preview (`ImportLookup` `alarm-keyword`, function extras
//! `incidents:during-working-hours` / `loss-of-earnings` / `ignore`) live in `forga_core::import_lookups`.
//! Persons whose processing is restricted (Art. 18 / `privacy.restriction`) are left out of matching,
//! including by personnel number (Nest `directory.memberPeriods()` + ProcessingRestrictions).
//!
//! Source `mp-feuer` (Nest `ImportContext.source`): `managed_by` / `locked_by`, and while
//! `externalLeading = mp-feuer` statistics and primary-incident fields follow the import.
//!
//! The brigade-wide unit `duty-officer` is registered here as a constant (no module registry in Rust); it is offered
//! while the module `duty-officer` is not switched off.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::http::StatusCode;
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime, Offset, TimeZone, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::events::EventContext;
use forga_core::history::{self, HistoryActor, HistoryParent};
use forga_core::import_normalize::{name_key, normalize_heading, unique_by_name};
use forga_core::import_run::{
    ImportProfileRunner, ImportRow, ImportRunError, ImportRunFuture, ImportRunInput, ImportRunResult,
    SharedRunner, ValueMappings,
};
use forga_core::validate::berlin_day_start;
use serde_json::{json, Map, Value};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::content::{
    delete_children, AGENCY, CHILD_RENAMES, PARTY, PERSONNEL, REPORT, REPORT_RENAMES, VEHICLE,
};
use crate::events;

const INCIDENT: &str = "incidents.incident";
/// Fields Nest leaves unset on a plain create; after an import flush they stay out unless the row set them.
const INCIDENT_IMPORT_UNSET: &[&str] = &["chargeableReason", "notes", "statisticsExcluded", "statisticsExcludedReason", "retentionSpecial", "anonymizedAt"];

pub fn runner() -> SharedRunner {
    Arc::new(PersonnelRunner)
}

struct PersonnelRunner;

impl ImportProfileRunner for PersonnelRunner {
    fn run<'a>(
        &'a self,
        pool: &'a PgPool,
        rows: Vec<ImportRow>,
        input: ImportRunInput,
    ) -> ImportRunFuture<'a> {
        Box::pin(async move { run_personnel(pool, rows, input).await })
    }
}

fn internal<E: std::fmt::Debug>(error: E) -> ImportRunError {
    tracing::error!(?error, "import step failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal")
}

// ---------------------------------------------------------------------------------------------------------------
// Values of the row: flags, times, texts
// ---------------------------------------------------------------------------------------------------------------

const YES: [&str; 11] = ["ja", "j", "yes", "y", "true", "wahr", "1", "x", "✓", "✔", "☑"];
const NO: [&str; 6] = ["nein", "n", "no", "false", "falsch", "0"];

fn yes(value: &str) -> bool {
    YES.contains(&value.trim().to_lowercase().as_str())
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_digit())
}

/// `H{1,2}:MM(:SS)?`.
fn clock(text: &str) -> Option<NaiveTime> {
    let parts: Vec<&str> = text.split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return None;
    }
    if !is_digits(parts[0]) || parts[0].len() > 2 || !is_digits(parts[1]) || parts[1].len() != 2 {
        return None;
    }
    let seconds = match parts.get(2) {
        Some(s) if is_digits(s) && s.len() == 2 => s.parse().ok()?,
        Some(_) => return None,
        None => 0,
    };
    NaiveTime::from_hms_opt(parts[0].parse().ok()?, parts[1].parse().ok()?, seconds)
}

/// `YYYY-MM-DD[ T]H:MM[:SS]` or `D.M.YY(YY)[, ]H:MM[:SS]` as a local time (Nest `parseLocalDateTime`).
fn parse_local_datetime(text: &str) -> Option<NaiveDateTime> {
    let value = text.trim();
    let bytes = value.as_bytes();
    let iso = bytes.len() >= 10
        && value.is_char_boundary(10)
        && is_digits(&value[..4])
        && bytes[4] == b'-'
        && is_digits(&value[5..7])
        && bytes[7] == b'-'
        && is_digits(&value[8..10]);
    if iso {
        let date = NaiveDate::parse_from_str(&value[..10], "%Y-%m-%d").ok()?;
        let rest = &value[10..];
        let time = if rest.is_empty() {
            NaiveTime::MIN
        } else {
            let tail = rest.strip_prefix('T').or_else(|| rest.strip_prefix(' '))?;
            clock(tail)?
        };
        return Some(date.and_time(time));
    }
    let mut parts = value.splitn(3, '.');
    let (day, month, tail) = (parts.next()?, parts.next()?, parts.next()?);
    if !is_digits(day) || day.len() > 2 || !is_digits(month) || month.len() > 2 {
        return None;
    }
    let year_len = tail.chars().take_while(char::is_ascii_digit).count();
    if year_len != 2 && year_len != 4 {
        return None;
    }
    let (year_text, rest) = tail.split_at(year_len);
    let year: i32 = if year_len == 2 {
        let n: i32 = year_text.parse().ok()?;
        if n > 30 { 1900 + n } else { 2000 + n }
    } else {
        year_text.parse().ok()?
    };
    let time = if rest.is_empty() {
        NaiveTime::MIN
    } else {
        let after_comma = rest.strip_prefix(',').unwrap_or(rest);
        if !after_comma.starts_with(char::is_whitespace) {
            return None;
        }
        clock(after_comma.trim_start())?
    };
    Some(NaiveDate::from_ymd_opt(year, month.parse().ok()?, day.parse().ok()?)?.and_time(time))
}

/// Time from the export (local, Europe/Berlin) as an instant, or `None`.
fn time(value: &str) -> Option<DateTime<Utc>> {
    let local = parse_local_datetime(value)?;
    let offset = Berlin.offset_from_utc_datetime(&local).fix().local_minus_utc();
    Some(Utc.from_utc_datetime(&(local - Duration::seconds(i64::from(offset)))))
}

/// Calendar date of an instant in Europe/Berlin.
fn local_date(instant: DateTime<Utc>) -> String {
    instant.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

/// Compared like names: case, a leading "Abteilung"/"Abt." and everything but letters and digits do not matter.
fn normalize_name(text: &str) -> String {
    let lower = text.to_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("abteilung") {
        r
    } else if let Some(r) = lower.strip_prefix("abt") {
        r.strip_prefix('.').unwrap_or(r)
    } else {
        lower.as_str()
    };
    rest.trim_start().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, 'ä' | 'ö' | 'ü' | 'ß')).collect()
}

/// `Number.parseInt(text.trim(), 10)` as a non-negative kilometre count.
fn kilometres(text: &str) -> Option<i32> {
    let trimmed = text.trim();
    let digits: String = trimmed.strip_prefix('+').unwrap_or(trimmed).chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

// ---------------------------------------------------------------------------------------------------------------
// Statistics and release status (Nest `personnel-columns.ts`)
// ---------------------------------------------------------------------------------------------------------------

const MAIN_TYPES: [&str; 4] = ["fire", "technical-assistance", "false-alarm", "other"];
const FIRE_SIZES: [&str; 4] = ["small-a", "small-b", "medium", "large"];
const TECHNICAL_CATEGORIES: [&str; 8] =
    ["rescue-persons", "hazardous-materials", "oil-trace", "animal-rescue", "insects", "flood-weather", "storm", "other"];
const FALSE_ALARM_TYPES: [&str; 3] = ["good-faith", "malicious", "fire-alarm-system"];

/// Names of the codes in the state template (German and English), as the UI shows them.
fn named_codes(field: &str) -> &'static [(&'static str, &'static str)] {
    match field {
        "mainType" => &[
            ("fire", "Brand / Explosion"), ("fire", "Brand"), ("fire", "Fire / explosion"),
            ("technical-assistance", "Technische Hilfe"), ("technical-assistance", "Technical assistance"),
            ("false-alarm", "Fehlalarm"), ("false-alarm", "False alarm"),
            ("other", "Sonstiges"), ("other", "Sonstige Einsätze"), ("other", "Other"),
        ],
        "fireSize" => &[
            ("small-a", "Kleinbrand A"), ("small-a", "Small fire A"), ("small-b", "Kleinbrand B"), ("small-b", "Small fire B"),
            ("medium", "Mittelbrand"), ("medium", "Medium fire"), ("large", "Großbrand"), ("large", "Large fire"),
        ],
        "technicalCategory" => &[
            ("rescue-persons", "Menschenrettung"), ("rescue-persons", "Rescue of persons"),
            ("hazardous-materials", "Gefahrstoff"), ("hazardous-materials", "Hazardous materials"),
            ("oil-trace", "Ölspur"), ("oil-trace", "Oil trace"), ("animal-rescue", "Tierrettung"), ("animal-rescue", "Animal rescue"),
            ("insects", "Insekten"), ("insects", "Insects"), ("flood-weather", "Hochwasser / Unwetter"),
            ("flood-weather", "Flood / severe weather"), ("storm", "Sturm"), ("storm", "Storm"),
            ("other", "sonstige Technische Hilfe"), ("other", "Other technical assistance"),
        ],
        "falseAlarmType" => &[
            ("good-faith", "in gutem Glauben"), ("good-faith", "in good faith"), ("malicious", "böswillig"),
            ("malicious", "malicious"), ("fire-alarm-system", "Brandmeldeanlage"), ("fire-alarm-system", "Fire alarm system"),
        ],
        _ => &[],
    }
}

fn codes_of(field: &str) -> &'static [&'static str] {
    match field {
        "mainType" => &MAIN_TYPES,
        "fireSize" => &FIRE_SIZES,
        "technicalCategory" => &TECHNICAL_CATEGORIES,
        "falseAlarmType" => &FALSE_ALARM_TYPES,
        _ => &[],
    }
}

/// A code of the field, given as code or as its name; `None` if unknown.
fn code(field: &str, value: &str) -> Option<&'static str> {
    let text = value.trim();
    if let Some(found) = codes_of(field).iter().find(|c| **c == text) {
        return Some(found);
    }
    let wanted = normalize_heading(text);
    named_codes(field).iter().find(|(_, name)| normalize_heading(name) == wanted).map(|(c, _)| *c)
}

fn invalid_statistics(field: &str, value: &str) -> Value {
    json!({ "code": "incidents.import.invalidStatistics", "params": { "field": field, "value": value } })
}

/// A count column: empty is 0, otherwise a non-negative whole number.
fn count(value: &str) -> Option<i64> {
    let text = value.trim();
    if text.is_empty() {
        return Some(0);
    }
    text.parse::<f64>().ok().filter(|n| n.is_finite() && n.fract() == 0.0 && *n >= 0.0 && *n < 1e9).map(|n| n as i64)
}

/// The statistics of the row: `None` without main type; otherwise the features or, if they are incomplete or
/// unknown, a message `incidents.import.invalidStatistics` (the statistics stay as they are).
fn statistics_of(values: &HashMap<String, String>) -> (Option<Value>, Option<Value>) {
    let get = |k: &str| values.get(k).map(String::as_str).unwrap_or("");
    if get("mainType").trim().is_empty() {
        return (None, None);
    }
    let mut stats = Map::new();
    for field in ["mainType", "fireSize", "technicalCategory", "falseAlarmType"] {
        let text = get(field).trim();
        if text.is_empty() {
            stats.insert(field.into(), Value::Null);
            continue;
        }
        match code(field, text) {
            Some(c) => stats.insert(field.into(), json!(c)),
            None => return (None, Some(invalid_statistics(field, text))),
        };
    }
    for field in ["vehicleFire", "trafficAccident"] {
        stats.insert(field.into(), json!(yes(get(field))));
    }
    let own = get("ownMunicipality").trim().to_lowercase();
    stats.insert("ownMunicipality".into(), json!(!NO.contains(&own.as_str())));
    stats.insert("disasterPreAlarm".into(), json!(false));
    stats.insert("disasterOperation".into(), json!(false));
    for field in ["rescued", "rescuedSmokeInhalation", "dead", "animalsRescued"] {
        match count(get(field)) {
            Some(n) => stats.insert(field.into(), json!(n)),
            None => return (None, Some(invalid_statistics(field, get(field)))),
        };
    }
    // Rules of `IncidentStatistics`: the first open requirement names the field.
    let main = stats["mainType"].as_str().unwrap_or("");
    let missing = |field: &str| stats[field].is_null();
    let open = if main == "fire" && missing("fireSize") {
        Some("fireSize")
    } else if main == "technical-assistance" && missing("technicalCategory") {
        Some("technicalCategory")
    } else if main == "false-alarm" && missing("falseAlarmType") {
        Some("falseAlarmType")
    } else if stats["rescuedSmokeInhalation"].as_i64() > stats["rescued"].as_i64() {
        Some("rescuedSmokeInhalation")
    } else {
        None
    };
    if let Some(field) = open {
        return (None, Some(invalid_statistics(field, get(field))));
    }
    (Some(Value::Object(stats)), None)
}

/// Release status of the SOURCE from a code (`draft`, `released-compensation`, `released-billing`) or its name; other
/// texts by their words ("… zur Abrechnung freigegeben", "Entschädigung …"), else a draft. The report gets
/// [`report_status`] of it; `released-billing` additionally feeds the release of the incident.
fn status_of(text: &str) -> &'static str {
    let value = text.trim();
    for code in ["draft", "released-compensation", "released-billing"] {
        if value == code {
            return code;
        }
    }
    let names = [
        ("draft", "Entwurf"), ("draft", "Draft"), ("released-compensation", "Freigabe Entschädigung"),
        ("released-compensation", "Released for compensation"), ("released-billing", "Freigabe Abrechnung"),
        ("released-billing", "Released for billing"),
    ];
    if let Some((code, _)) = names.iter().find(|(_, name)| normalize_heading(name) == normalize_heading(value)) {
        return code;
    }
    let lower = value.to_lowercase();
    if lower.contains("abrechnung") || lower.contains("billing") {
        "released-billing"
    } else if lower.contains("entschädigung") || lower.contains("auszahlung") || lower.contains("compensation") {
        "released-compensation"
    } else {
        "draft"
    }
}

/// Status of the f.orga report for a source status: every release is a release for compensation.
fn report_status(source: &str) -> &'static str {
    if source == "draft" { "draft" } else { "released-compensation" }
}

/// Weather as JSON of the row (MP-Feuer): `{ influence, conditions }`.
fn weather_of(value: &str) -> Value {
    let empty = json!({ "influence": false, "conditions": [] });
    if value.trim().is_empty() {
        return empty;
    }
    match serde_json::from_str::<Value>(value) {
        Ok(Value::Object(o)) => json!({
            "influence": o.get("influence").is_some_and(|v| v.as_bool().unwrap_or(!v.is_null() && v != &json!(0) && v != &json!(""))),
            "conditions": o.get("conditions").filter(|c| c.is_array()).cloned().unwrap_or(json!([])),
        }),
        _ => empty,
    }
}

/// A JSON array of objects in a column (MP-Feuer), or nothing.
fn listed(value: &str) -> Vec<Value> {
    if value.trim().is_empty() {
        return vec![];
    }
    match serde_json::from_str::<Value>(value) {
        Ok(Value::Array(a)) => a,
        _ => vec![],
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Reference data
// ---------------------------------------------------------------------------------------------------------------

struct Dept {
    id: Uuid,
    name: String,
    short_name: String,
    dept_type: String,
    parent_id: Option<String>,
}

/// The operational department whose reports take the personnel of a `command` department (e.g. the command group):
/// the operational department it belongs to (`parentId`), else the only operational department, else the one with
/// the most reports. A tie (or no reports at all among several departments) gives nothing, so nobody is guessed.
fn command_target<'a>(departments: &'a [Dept], command: &Dept, report_counts: &HashMap<String, i64>) -> Option<&'a Dept> {
    if let Some(parent) = command.parent_id.as_deref() {
        if let Some(d) = departments.iter().find(|d| d.id.to_string() == parent && d.dept_type == "operational") {
            return Some(d);
        }
    }
    let operational: Vec<&Dept> = departments.iter().filter(|d| d.dept_type == "operational").collect();
    if let [only] = operational.as_slice() {
        return Some(only);
    }
    let count = |d: &Dept| report_counts.get(&d.id.to_string()).copied().unwrap_or(0);
    let most = operational.iter().map(|d| count(d)).max()?;
    let mut best = operational.iter().filter(|d| count(d) == most);
    match (best.next(), best.next()) {
        (Some(d), None) if most > 0 => Some(d),
        _ => None,
    }
}

struct Vehicle {
    id: Uuid,
    radio_call_sign: String,
    designation: String,
}

struct Function {
    key: String,
    active: bool,
    names: Vec<String>,
}

/// A brigade-wide unit writing its own reports (Nest `IncidentUnit`).
struct Unit {
    key: &'static str,
    /// ID of the module registering the unit; while it is switched off, the unit is not offered for imported reports.
    module: &'static str,
    /// Label and short label in German and English.
    labels: [&'static str; 4],
    number_prefix: &'static str,
}

/// The units the incidents module knows: the duty officer registers itself with this in Nest (`evd-reports.ts`).
static UNITS: [Unit; 1] = [Unit {
    key: "duty-officer",
    module: "duty-officer",
    labels: ["Einsatzleiter vom Dienst", "Duty officer", "EvD", "Duty officer"],
    number_prefix: "EvD",
}];

struct PersonRec {
    id: Uuid,
    personnel_number: Option<String>,
    first_name: String,
    last_name: String,
    periods: Vec<(String, Option<String>)>,
}

impl PersonRec {
    fn member_on(&self, date: &str) -> bool {
        self.periods.iter().any(|(from, to)| from.as_str() <= date && to.as_deref().map_or(true, |t| t >= date))
    }
}

/// Key of a target in the lookup `function` of the imports (`incidents:<target>`).
fn function_target_of(key: Option<&str>) -> Option<&'static str> {
    ["during-working-hours", "loss-of-earnings", "ignore"]
        .into_iter()
        .find(|t| key.is_some_and(|k| k.strip_prefix("incidents:") == Some(*t)))
}

fn message(code: &str, params: Value) -> Value {
    json!({ "code": code, "params": params })
}

fn row_result(row: u32, action: &str, label: &str, messages: Vec<Value>) -> Value {
    json!({ "row": row, "action": action, "label": label, "messages": messages })
}

// ---------------------------------------------------------------------------------------------------------------
// State of the run
// ---------------------------------------------------------------------------------------------------------------

/// A report of the incident as stored (and changed during the run).
struct ReportRec {
    id: Uuid,
    department_id: Option<String>,
    unit: Option<String>,
    primary: bool,
    managed_by: Option<String>,
}

struct VehicleEntry {
    vehicle_id: String,
    alarmed_at: Option<DateTime<Utc>>,
    departed_at: Option<DateTime<Utc>>,
    returned_at: Option<DateTime<Utc>>,
    kilometres: Option<i32>,
}

/// What a report keeps in memory while the import runs; its vehicles are written at the end.
struct ReportMem {
    alarmed_at: DateTime<Utc>,
    departed_at: Option<DateTime<Utc>>,
    returned_at: DateTime<Utc>,
    seen: HashSet<Uuid>,
    vehicles: Vec<VehicleEntry>,
    /// Vehicles of the booked persons, in order (every vehicle with crew belongs to the report's vehicles).
    crew_vehicles: Vec<String>,
}

/// The vehicle of the report with the own times and kilometres of the row (times equal to those of the report are
/// stored as `null`: alarm and return compared with the report's, the departure with its departure, else its alarm);
/// added to the report if missing. Rows without vehicle times leave the vehicle as it is. Returns its index.
fn vehicle_times(mem: &mut ReportMem, vehicle_id: &str, values: &HashMap<String, String>) -> usize {
    let at = match mem.vehicles.iter().position(|v| v.vehicle_id == vehicle_id) {
        Some(i) => i,
        None => {
            mem.vehicles.push(VehicleEntry {
                vehicle_id: vehicle_id.to_string(),
                alarmed_at: None,
                departed_at: None,
                returned_at: None,
                kilometres: None,
            });
            mem.vehicles.len() - 1
        }
    };
    let get = |k: &str| values.get(k).map(String::as_str).unwrap_or("");
    let (alarmed, departed, returned) = (time(get("vehicleAlarmedAt")), time(get("vehicleDepartedAt")), time(get("vehicleReturnedAt")));
    if alarmed.is_some() || departed.is_some() || returned.is_some() {
        let own = &mut mem.vehicles[at];
        own.alarmed_at = alarmed.filter(|a| *a != mem.alarmed_at);
        own.departed_at = departed.filter(|d| *d != mem.departed_at.unwrap_or(mem.alarmed_at));
        own.returned_at = returned.filter(|r| *r != mem.returned_at);
    }
    if let Some(km) = kilometres(get("vehicleKilometres")) {
        mem.vehicles[at].kilometres = Some(km);
    }
    at
}

/// Highest sequence number in `numbers` after `prefix`, plus one, as 3 digits.
fn next_sequence(numbers: &[String], prefix: &str, part: impl Fn(&str) -> &str) -> String {
    let highest = numbers
        .iter()
        .filter(|n| n.starts_with(prefix))
        .map(|n| part(n).parse::<u32>().unwrap_or(0))
        .max()
        .unwrap_or(0);
    format!("{:03}", highest + 1)
}

fn unit_of<'a>(units: &[&'a Unit], value: &str) -> Option<&'a Unit> {
    let wanted = normalize_name(value);
    units.iter().copied().find(|u| u.key == value || u.labels.iter().any(|n| normalize_name(n) == wanted))
}

/// Function by name or abbreviation of the catalog, e.g. "Maschinist", "GF", "EvD".
fn find_function<'a>(functions: &'a [Function], value: &str) -> Option<&'a Function> {
    let wanted = normalize_heading(value);
    if wanted.is_empty() {
        return None;
    }
    functions.iter().find(|f| f.active && f.names.iter().any(|n| !n.is_empty() && normalize_heading(n) == wanted))
}

fn find_vehicle<'a>(vehicles: &'a [Vehicle], value: &str) -> Option<&'a Vehicle> {
    let wanted = normalize_heading(value);
    if wanted.is_empty() {
        return None;
    }
    vehicles.iter().find(|v| normalize_heading(&v.radio_call_sign) == wanted || normalize_heading(&v.designation) == wanted)
}

fn text<'a>(object: &'a Value, key: &str) -> &'a str {
    object.get(key).and_then(Value::as_str).unwrap_or("")
}

fn ms(at: Option<DateTime<Utc>>) -> Value {
    at.map(|t| json!(t.timestamp_millis())).unwrap_or(Value::Null)
}

fn released(status: &str) -> bool {
    status.starts_with("released")
}

/// Nest `releaseSignature`: status, keyword, times, personnel and vehicles; a re-import announces again only if this
/// changed.
async fn release_signature(conn: &mut PgConnection, report_id: Uuid) -> Result<String, ImportRunError> {
    let row = sqlx::query(
        r#"select r.status, r.alarmed_at, r.returned_at, i.alarm_keyword
           from incidents.report r
           join incidents.incident i on i.id = r.incident_id
           where r.id = $1"#,
    )
    .bind(report_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(internal)?;
    let mut personnel: Vec<String> = sqlx::query(
        r#"select person_id, vehicle_id, standby_station_id, "from", "to", breathing_apparatus,
                  loss_of_earnings, during_working_hours, function
           from incidents.report_personnel where report_id = $1"#,
    )
    .bind(report_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(internal)?
    .into_iter()
    .map(|p| {
        json!([
            p.get::<Option<String>, _>("person_id"),
            p.get::<Option<String>, _>("vehicle_id"),
            p.get::<Option<String>, _>("standby_station_id"),
            ms(p.get("from")),
            ms(p.get("to")),
            p.get::<bool, _>("breathing_apparatus"),
            p.get::<bool, _>("loss_of_earnings"),
            p.get::<bool, _>("during_working_hours"),
            p.get::<Option<String>, _>("function"),
        ])
        .to_string()
    })
    .collect();
    personnel.sort();
    let mut vehicles: Vec<String> = sqlx::query(
        r#"select vehicle_id, alarmed_at, departed_at, returned_at, kilometres
           from incidents.report_vehicle where report_id = $1"#,
    )
    .bind(report_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(internal)?
    .into_iter()
    .map(|v| {
        json!([
            v.get::<String, _>("vehicle_id"),
            ms(v.get("alarmed_at")),
            ms(v.get("departed_at")),
            ms(v.get("returned_at")),
            v.get::<Option<i32>, _>("kilometres"),
        ])
        .to_string()
    })
    .collect();
    vehicles.sort();
    Ok(json!([
        row.get::<String, _>("status"),
        row.get::<String, _>("alarm_keyword"),
        ms(Some(row.get("alarmed_at"))),
        ms(Some(row.get("returned_at"))),
        personnel,
        vehicles,
    ])
    .to_string())
}

/// Nest `PersonnelImport.announce`: releases of MP-Feuer from `from` on (setting `externalEventsFrom`).
async fn announce_releases(ctx: &EventContext, before: &HashMap<Uuid, Option<String>>, from: &str) {
    let Ok(day_start) = berlin_day_start(from) else {
        tracing::warn!(from, "externalEventsFrom is not a calendar day; skipping release announces");
        return;
    };
    let ids: Vec<Uuid> = before.keys().copied().collect();
    let Ok(rows) = sqlx::query(
        r#"select id, incident_id, status from incidents.report
           where id = any($1) and alarmed_at >= $2"#,
    )
    .bind(&ids)
    .bind(day_start)
    .fetch_all(ctx.pool())
    .await
    else {
        tracing::error!("could not load reports for MP-Feuer release announces");
        return;
    };
    for row in rows {
        let report_id: Uuid = row.get("id");
        let incident_id: Uuid = row.get("incident_id");
        let status: String = row.get("status");
        let previous = before.get(&report_id).cloned().flatten();
        let was_released = previous.as_ref().is_some_and(|sig| {
            serde_json::from_str::<Value>(sig)
                .ok()
                .and_then(|v| v.as_array()?.first()?.as_str().map(released))
                .unwrap_or(false)
        });
        if released(&status) {
            let Ok(mut conn) = ctx.pool().acquire().await else { continue };
            let Ok(current) = release_signature(&mut conn, report_id).await else { continue };
            if Some(&current) != previous.as_ref() {
                events::publish_released_ctx(ctx, report_id, "compensation").await;
            }
        } else if was_released {
            events::publish_unlocked_ctx(ctx, report_id, incident_id, "mp-feuer").await;
        }
    }
}

async fn run_personnel(
    pool: &PgPool,
    rows: Vec<ImportRow>,
    input: ImportRunInput,
) -> Result<ImportRunResult, ImportRunError> {
    let dry_run = input.dry_run;
    let create_keywords = input.options.get("createKeywords").copied().unwrap_or(true);
    let actor = HistoryActor::from(&input.user);
    let events_ctx = input.events.clone();
    // Reports of MP-Feuer are kept there (protection, `externalLeading`); a table import only marks its reports as
    // replaceable while nobody edits them.
    let mp_feuer = input.source.is_mp_feuer();
    let managed_by = if mp_feuer { "mp-feuer" } else { "import" };
    let locked_by_label = if mp_feuer { "MP-Feuer" } else { "Import" };
    let mut tx = pool.begin().await.map_err(internal)?;
    let (external_leading, external_events_from) = if mp_feuer {
        let settings = sqlx::query_scalar::<_, Value>(r#"select value from core.setting where section = 'incidents.general'"#)
            .fetch_optional(&mut *tx)
            .await
            .map_err(internal)?
            .unwrap_or(json!({}));
        (
            settings.get("externalLeading").and_then(Value::as_str) == Some("mp-feuer"),
            settings
                .get("externalEventsFrom")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        )
    } else {
        (false, None)
    };

    let departments: Vec<Dept> = sqlx::query(r#"select id, name, short_name, type, parent_id::text as parent_id from masterdata.department"#)
        .fetch_all(&mut *tx)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|r| Dept { id: r.get("id"), name: r.get("name"), short_name: r.get("short_name"), dept_type: r.get("type"), parent_id: r.get("parent_id") })
        .collect();
    let report_counts: HashMap<String, i64> =
        sqlx::query(r#"select department_id, count(*) as n from incidents.report where department_id is not null group by department_id"#)
            .fetch_all(&mut *tx)
            .await
            .map_err(internal)?
            .into_iter()
            .map(|r| (r.get("department_id"), r.get("n")))
            .collect();
    let vehicles: Vec<Vehicle> = sqlx::query(r#"select id, radio_call_sign, designation from masterdata.vehicle"#)
        .fetch_all(&mut *tx)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|r| Vehicle { id: r.get("id"), radio_call_sign: r.get("radio_call_sign"), designation: r.get("designation") })
        .collect();
    let stations: Vec<(Uuid, Uuid)> = sqlx::query(r#"select id, department_id from masterdata.station"#)
        .fetch_all(&mut *tx)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|r| (r.get("id"), r.get("department_id")))
        .collect();
    let functions: Vec<Function> = sqlx::query(r#"select key, name, attributes, active from masterdata.catalog_entry where kind = 'function'"#)
        .fetch_all(&mut *tx)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|r| {
            let name: Value = r.get("name");
            let attributes: Value = r.get("attributes");
            Function {
                key: r.get("key"),
                active: r.get("active"),
                names: vec![text(&name, "de").to_string(), text(&name, "en").to_string(), text(&attributes, "abbreviation").to_string()],
            }
        })
        .collect();

    // Units of active modules, e.g. to assign imported reports to.
    let inactive: HashSet<String> = sqlx::query_scalar::<_, String>(r#"select id from core.module where not active"#)
        .fetch_all(&mut *tx)
        .await
        .map_err(internal)?
        .into_iter()
        .collect();
    let units: Vec<&Unit> = UNITS.iter().filter(|u| !inactive.contains(u.module)).collect();

    let keywords: HashSet<String> = sqlx::query_scalar::<_, String>(r#"select key from incidents.alarm_keyword"#)
        .fetch_all(&mut *tx)
        .await
        .map_err(internal)?
        .into_iter()
        .collect();
    let mut created_keywords: HashSet<String> = HashSet::new();

    // Persons: by personnel number, and by name among the members on the day of the report.
    // Art. 18: leave restricted persons out entirely while privacy is active.
    let not_restricted = forga_core::privacy::not_restricted_sql(pool, "p.id::text").await;
    let mut persons: Vec<PersonRec> = Vec::new();
    let mut index_by_id: HashMap<Uuid, usize> = HashMap::new();
    for r in sqlx::query(&format!(
        r#"select p.id, p.personnel_number, p.first_name, p.last_name
           from masterdata.person p
           where true {not_restricted}"#,
    ))
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?
    {
        let id: Uuid = r.get("id");
        index_by_id.insert(id, persons.len());
        persons.push(PersonRec {
            id,
            personnel_number: r.get("personnel_number"),
            first_name: r.get("first_name"),
            last_name: r.get("last_name"),
            periods: vec![],
        });
    }
    for r in sqlx::query(r#"select person_id, "from"::text as m_from, "to"::text as m_to from masterdata.membership"#)
        .fetch_all(&mut *tx)
        .await
        .map_err(internal)?
    {
        if let Some(&i) = index_by_id.get(&r.get::<Uuid, _>("person_id")) {
            persons[i].periods.push((r.get("m_from"), r.get("m_to")));
        }
    }

    let kinds = vec!["alarm-keyword".to_string(), "vehicle".to_string(), "function".to_string()];
    let remembered = if let Some(r) = input.remembered.clone() {
        r
    } else {
        let mut remembered: HashMap<String, HashMap<String, String>> = HashMap::new();
        for r in sqlx::query(r#"select kind, normalized, key from core.import_mapping where kind = any($1)"#)
            .bind(&kinds)
            .fetch_all(&mut *tx)
            .await
            .map_err(internal)?
        {
            remembered.entry(r.get("kind")).or_default().insert(r.get("normalized"), r.get("key"));
        }
        remembered
    };
    let mut mappings = ValueMappings::new(input.mappings.clone(), remembered);

    let mut results: Vec<Value> = Vec::new();
    let mut handled: HashMap<Uuid, ReportMem> = HashMap::new();
    let mut handled_order: Vec<Uuid> = Vec::new();
    let mut created_incidents: HashSet<Uuid> = HashSet::new();
    // Incidents already written to `core.history` in this run (create after the first flush of content).
    let mut historized_incidents: HashSet<Uuid> = HashSet::new();
    // Released state of each replaced report before the import (`None`: new), for the events after it.
    let mut before_release: HashMap<Uuid, Option<String>> = HashMap::new();
    // Per incident: are all imported reports released for billing in the source?
    let mut incident_billing: HashMap<Uuid, bool> = HashMap::new();

    // One report per department (or unit), incident number and begin.
    let mut group_keys: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<ImportRow>> = HashMap::new();
    for row in rows {
        let get = |k: &str| row.values.get(k).map(String::as_str).unwrap_or("");
        let key = [normalize_name(get("department")), get("unit").to_string(), get("incidentNumber").to_string(), get("begin").to_string()].join("|");
        if !groups.contains_key(&key) {
            group_keys.push(key.clone());
        }
        groups.entry(key).or_default().push(row);
    }

    // Rows of a command department join the reports of an operational department (see `command_target`); they come
    // after all other rows, so the report is written from the rows of the operational department first.
    let is_command = |key: &String| {
        let wanted = normalize_name(groups[key][0].values.get("department").map(String::as_str).unwrap_or(""));
        departments.iter().any(|d| d.dept_type == "command" && (normalize_name(&d.name) == wanted || normalize_name(&d.short_name) == wanted))
    };
    group_keys.sort_by_key(|k| is_command(k));
    // Reports that took over personnel without being rewritten (they were not part of the run otherwise).
    let mut appended: HashSet<Uuid> = HashSet::new();

    for group_key in &group_keys {
        let group = &groups[group_key];
        let first = &group[0].values;
        let f = |k: &str| first.get(k).map(String::as_str).unwrap_or("");
        let label = format!("{} {}", if !f("dispatchNumber").is_empty() { f("dispatchNumber") } else { f("incidentNumber") }, f("keyword")).trim().to_string();
        macro_rules! fail_all {
            ($code:expr) => {{
                for r in group {
                    results.push(row_result(r.row, "error", &label, vec![json!({ "code": $code })]));
                }
                continue;
            }};
            ($code:expr, $params:expr) => {{
                for r in group {
                    results.push(row_result(r.row, "error", &label, vec![message($code, $params)]));
                }
                continue;
            }};
        }

        // Rows of a unit (e.g. the archive "Gesamtfeuerwehr" as duty officer) need no department.
        let unit_text = f("unit").trim();
        let unit = if unit_text.is_empty() { None } else { unit_of(&units, unit_text) };
        let department = if unit_text.is_empty() {
            let wanted = normalize_name(f("department"));
            departments.iter().find(|d| normalize_name(&d.name) == wanted || normalize_name(&d.short_name) == wanted)
        } else {
            None
        };
        if !unit_text.is_empty() && unit.is_none() {
            fail_all!("incidents.import.unknownUnit", json!({ "unit": unit_text }));
        }
        if unit.is_none() && department.is_none() {
            fail_all!("masterdata.import.unknownDepartment", json!({ "name": f("department") }));
        }
        // Only operational departments write incident reports (not e.g. youth or veterans). The personnel of a command
        // department (e.g. the command group) joins the report of its operational department instead.
        let named_department = department;
        let mut moved_to: Option<&Dept> = None;
        if let Some(d) = department.filter(|d| d.dept_type != "operational") {
            if d.dept_type == "command" {
                moved_to = command_target(&departments, d, &report_counts);
            }
            if moved_to.is_none() {
                fail_all!("incidents.departmentNotOperational", json!({ "name": d.name }));
            }
        }
        let department = moved_to.or(department);
        let Some(begin) = time(f("begin")) else {
            fail_all!("imports.invalidDate");
        };

        // Keywords the user mapped to another one count as known; others can be created (also reported as unmatched,
        // so the user may choose an existing keyword instead).
        let keyword_text = f("keyword").trim();
        let keyword = if keywords.contains(keyword_text) {
            keyword_text.to_string()
        } else {
            mappings.mapped("alarm-keyword", keyword_text).unwrap_or_else(|| keyword_text.to_string())
        };
        let mut group_messages: Vec<Value> = Vec::new();
        if !keywords.contains(&keyword) {
            if !keyword.is_empty() {
                mappings.unmatch("alarm-keyword", &keyword);
            }
            if !created_keywords.contains(&keyword) {
                if !create_keywords || keyword.is_empty() || keyword.chars().count() > 255 {
                    fail_all!("incidents.unknownKeyword", json!({ "key": keyword, "kind": "alarm-keyword", "value": keyword }));
                }
                // Nest `em.create(AlarmKeywordEntity, …)` + flush → HistorySubscriber `created`.
                let keyword_id = Uuid::now_v7();
                sqlx::query(
                    r#"insert into incidents.alarm_keyword (id, key, name, requires_vehicle, compensation_kind, active, version)
                       values ($1, $2, $3::jsonb, true, 'incident', true, 1)"#,
                )
                .bind(keyword_id)
                .bind(&keyword)
                .bind(json!({ "de": keyword, "en": keyword }).to_string())
                .execute(&mut *tx)
                .await
                .map_err(internal)?;
                history::record_created(&mut *tx, &actor, "incidents.alarm_keyword", keyword_id, None, &[])
                    .await
                    .map_err(internal)?;
                created_keywords.insert(keyword.clone());
            }
            group_messages.push(message("incidents.import.keywordCreated", json!({ "kind": "alarm-keyword", "value": keyword })));
        }
        // Without a dispatch number each report is an incident of its own, numbered stably for re-imports.
        let owner_key = match (unit, department) {
            (Some(u), _) => normalize_name(u.number_prefix),
            // Without a dispatch number the numbers of the command department stay its own: they do not belong to the
            // incident of the same number in the operational department.
            (None, Some(_)) => normalize_name(&named_department.map(|d| d.short_name.as_str()).unwrap_or_default()),
            (None, None) => String::new(),
        };
        let dispatch_number = if !f("dispatchNumber").trim().is_empty() {
            f("dispatchNumber").trim().to_string()
        } else {
            format!("MP-{}-{}-{}", &local_date(begin)[..4], f("incidentNumber"), owner_key)
        };
        let existing = sqlx::query(r#"select id, alarmed_at, statistics is not null as has_statistics from incidents.incident where dispatch_number = $1"#)
            .bind(&dispatch_number)
            .fetch_optional(&mut *tx)
            .await
            .map_err(internal)?;
        let (incident_id, incident_alarmed_at, has_statistics) = match existing {
            Some(r) => (r.get::<Uuid, _>("id"), r.get::<DateTime<Utc>, _>("alarmed_at"), r.get::<bool, _>("has_statistics")),
            None => {
                let id = Uuid::now_v7();
                let location = json!({
                    "street": f("street"), "houseNumber": "", "postalCode": f("postalCode"), "city": f("city"),
                    "district": f("district"), "object": f("object"), "addition": "", "latitude": null, "longitude": null,
                });
                sqlx::query(
                    r#"insert into incidents.incident
                           (id, dispatch_number, internal_number, alarm_keyword, alarm_message, alarmed_at, location, created_via,
                            chargeable, chargeable_reason, notes, retention_special, version)
                       values ($1, $2, $3, $4, $5, $6, $7::jsonb, 'import', false, '', '', false, 1)"#,
                )
                .bind(id)
                .bind(&dispatch_number)
                .bind(f("dispatchNumber").trim().is_empty())
                .bind(&keyword)
                .bind(f("message"))
                .bind(begin)
                .bind(location.to_string())
                .execute(&mut *tx)
                .await
                .map_err(internal)?;
                created_incidents.insert(id);
                (id, begin, false)
            }
        };
        let incident_created = created_incidents.contains(&incident_id);
        let mut reports: Vec<ReportRec> = sqlx::query(r#"select id, department_id, unit, "primary", managed_by from incidents.report where incident_id = $1"#)
            .bind(incident_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(internal)?
            .into_iter()
            .map(|r| ReportRec {
                id: r.get("id"),
                department_id: r.get("department_id"),
                unit: r.get("unit"),
                primary: r.get("primary"),
                managed_by: r.get("managed_by"),
            })
            .collect();

        // An incident released by a person (or by the data migration) is not touched: no report is replaced or added.
        // A release made by this import itself follows the source (see `sync_incident_billing`).
        let (released_at, released_by): (Option<DateTime<Utc>>, Option<String>) =
            sqlx::query_as("select billing_released_at, billing_released_by from incidents.incident where id = $1")
                .bind(incident_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(internal)?;
        if released_at.is_some() && !matches!(released_by.as_deref(), Some("MP-Feuer") | Some("Import")) {
            for r in group {
                results.push(row_result(r.row, "unchanged", &label, vec![json!({ "code": "incidents.import.incidentReleased" })]));
            }
            continue;
        }

        let department_id = department.map(|d| d.id.to_string());
        let mut at = reports.iter().position(|r| match unit {
            Some(u) => r.unit.as_deref() == Some(u.key),
            None => r.department_id == department_id,
        });
        let created = at.is_none();
        // Reports a person has edited in f.orga (or taken over) stay as they are.
        if let Some(i) = at {
            if reports[i].managed_by.is_none() {
                for r in group {
                    results.push(row_result(r.row, "unchanged", &label, vec![json!({ "code": "incidents.import.reportEdited" })]));
                }
                continue;
            }
        }
        if at.is_none() {
            // New draft report: the first department report of an incident is primary (taking over from a unit
            // report); while an incident has no department report, its first unit report.
            let primary_report = reports.iter().position(|r| r.primary);
            let makes_primary = primary_report.is_none() && (department.is_some() || !reports.iter().any(|r| r.department_id.is_some()));
            let demote = department.is_some() && primary_report.is_some_and(|p| reports[p].unit.is_some());
            if demote {
                let p = primary_report.unwrap_or_default();
                let demoted_id = reports[p].id;
                let demoted_before = history::load_fields(&mut *tx, REPORT, demoted_id, REPORT_RENAMES, &[])
                    .await
                    .map_err(internal)?
                    .unwrap_or_default();
                sqlx::query(r#"update incidents.report set "primary" = false, version = version + 1 where id = $1"#)
                    .bind(demoted_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(internal)?;
                if history::record_updated(&mut *tx, &actor, REPORT, demoted_id, None, &demoted_before, REPORT_RENAMES)
                    .await
                    .map_err(internal)?
                {
                    // version already bumped with the update above
                }
                reports[p].primary = false;
            }
            let number = match (unit, department) {
                (Some(u), _) => {
                    let prefix = format!("{}-{}-", u.number_prefix, &local_date(incident_alarmed_at)[..4]);
                    let numbers: Vec<String> = sqlx::query_scalar(r#"select number from incidents.report where unit = $1 and number like $2"#)
                        .bind(u.key)
                        .bind(format!("{prefix}%"))
                        .fetch_all(&mut *tx)
                        .await
                        .map_err(internal)?;
                    format!("{prefix}{}", next_sequence(&numbers, &prefix, |n| &n[prefix.len()..]))
                }
                (None, Some(d)) => {
                    let year = local_date(incident_alarmed_at)[..4].to_string();
                    let numbers: Vec<String> = sqlx::query_scalar(r#"select number from incidents.report where department_id = $1 and number like $2"#)
                        .bind(d.id.to_string())
                        .bind(format!("{year}-%"))
                        .fetch_all(&mut *tx)
                        .await
                        .map_err(internal)?;
                    format!("{year}-{}", next_sequence(&numbers, &format!("{year}-"), |n| n.split('-').nth(1).unwrap_or("")))
                }
                (None, None) => String::new(),
            };
            let id = Uuid::now_v7();
            let primary = makes_primary || demote;
            sqlx::query(
                r#"insert into incidents.report
                       (id, incident_id, department_id, unit, number, "primary", status, locked, alarmed_at, returned_at,
                        end_confirmed, weather, acknowledgements, version)
                   values ($1, $2, $3, $4, $5, $6, 'draft', false, $7, $8, false,
                           '{"influence": false, "conditions": []}'::jsonb, '[]'::jsonb, 1)"#,
            )
            .bind(id)
            .bind(incident_id)
            .bind(&department_id)
            .bind(unit.map(|u| u.key))
            .bind(&number)
            .bind(primary)
            .bind(incident_alarmed_at)
            .bind(incident_alarmed_at + Duration::hours(1))
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            reports.push(ReportRec { id, department_id: department_id.clone(), unit: unit.map(|u| u.key.to_string()), primary, managed_by: None });
            at = Some(reports.len() - 1);
        }
        let report_index = at.unwrap_or_default();
        let report_id = reports[report_index].id;

        // A command department joins an existing report it does not rewrite: it only adds the personnel that is missing.
        if moved_to.is_some() && !created && !handled.contains_key(&report_id) {
            let booked: Vec<String> = sqlx::query_scalar(r#"select person_id from incidents.report_personnel where report_id = $1"#)
                .bind(report_id)
                .fetch_all(&mut *tx)
                .await
                .map_err(internal)?;
            let r = sqlx::query(r#"select alarmed_at, returned_at from incidents.report where id = $1"#)
                .bind(report_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(internal)?;
            handled.insert(
                report_id,
                ReportMem {
                    alarmed_at: r.get("alarmed_at"),
                    departed_at: None,
                    returned_at: r.get("returned_at"),
                    seen: booked.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect(),
                    vehicles: vec![],
                    crew_vehicles: vec![],
                },
            );
            appended.insert(report_id);
        }
        // MP-Feuer may hold several reports of a department for one dispatch number; f.orga keeps one and merges
        // their personnel.
        if let Some(mem) = handled.get_mut(&report_id) {
            if let Some(later) = time(f("end")) {
                if later > mem.returned_at {
                    mem.returned_at = later;
                    let returned_before = history::load_fields(&mut *tx, REPORT, report_id, REPORT_RENAMES, &[])
                        .await
                        .map_err(internal)?
                        .unwrap_or_default();
                    sqlx::query(r#"update incidents.report set returned_at = $2, version = version + 1 where id = $1"#)
                        .bind(report_id)
                        .bind(later)
                        .execute(&mut *tx)
                        .await
                        .map_err(internal)?;
                    let _ = history::record_updated(&mut *tx, &actor, REPORT, report_id, None, &returned_before, REPORT_RENAMES)
                        .await
                        .map_err(internal)?;
                }
            }
        } else {
            if !before_release.contains_key(&report_id) {
                before_release.insert(
                    report_id,
                    if created { None } else { Some(release_signature(&mut *tx, report_id).await?) },
                );
            }
            let report_before = if created {
                None
            } else {
                Some(
                    history::load_fields(&mut *tx, REPORT, report_id, REPORT_RENAMES, &[])
                        .await
                        .map_err(internal)?
                        .unwrap_or_default(),
                )
            };
            // First content write of a new incident → `created`; later touches (and all existing) → `updated`.
            let incident_before = if incident_created && !historized_incidents.contains(&incident_id) {
                None
            } else {
                Some(
                    history::load_fields(&mut *tx, INCIDENT, incident_id, &[], &[])
                        .await
                        .map_err(internal)?
                        .unwrap_or_default(),
                )
            };
            let end = time(f("end"));
            let end_time = end.unwrap_or(begin + Duration::hours(1));
            let source_status = status_of(f("status"));
            let status = report_status(source_status);
            let all_billing = incident_billing.entry(incident_id).or_insert(true);
            *all_billing = *all_billing && source_status == "released-billing";
            // "Verlauf" may be a short picklist value and "Bericht" the free text; both become the course of actions.
            let actions = [f("actions"), f("narrative"), f("remark")].iter().map(|t| t.trim()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n\n");
            let (statistics, statistics_message) = statistics_of(first);
            if let Some(m) = statistics_message {
                group_messages.push(m);
            }
            let returned_at = if end_time > begin { end_time } else { begin + Duration::hours(1) };
            let departed_at = time(f("departed"));
            // A released report is locked; a draft stays editable in f.orga.
            let locked = locks_on_import(source_status);

            // Chargeable applies to the whole incident; one department's report marking it is enough.
            if yes(f("chargeable")) {
                sqlx::query(r#"update incidents.incident set chargeable = true, version = version + $2 where id = $1"#)
                    .bind(incident_id)
                    .bind(if incident_created { 0 } else { 1 })
                    .execute(&mut *tx)
                    .await
                    .map_err(internal)?;
            }
            // A unit report is primary only while the incident has no department report.
            let other_departments = reports.iter().enumerate().any(|(i, r)| i != report_index && r.department_id.is_some());
            let wants_primary = group.iter().any(|r| yes(r.values.get("primary").map(String::as_str).unwrap_or("")));
            if wants_primary && !(unit.is_some() && other_departments) {
                if !reports[report_index].primary {
                    // The previous primary report gives up its role first (one primary report per incident).
                    for other in reports.iter_mut().filter(|r| r.primary) {
                        let other_before = history::load_fields(&mut *tx, REPORT, other.id, REPORT_RENAMES, &[])
                            .await
                            .map_err(internal)?
                            .unwrap_or_default();
                        sqlx::query(r#"update incidents.report set "primary" = false, version = version + 1 where id = $1"#)
                            .bind(other.id)
                            .execute(&mut *tx)
                            .await
                            .map_err(internal)?;
                        let _ = history::record_updated(&mut *tx, &actor, REPORT, other.id, None, &other_before, REPORT_RENAMES)
                            .await
                            .map_err(internal)?;
                        other.primary = false;
                    }
                    reports[report_index].primary = true;
                }
            } else if other_departments {
                reports[report_index].primary = false;
            }
            // The statistics belong to the incident and come with its primary report. Statistics f.orga keeps are
            // overwritten on a re-import only while MP-Feuer leads.
            if reports[report_index].primary && (external_leading || !has_statistics || incident_created) {
                if let Some(stats) = &statistics {
                    sqlx::query(r#"update incidents.incident set statistics = $2::jsonb, version = version + $3 where id = $1"#)
                        .bind(incident_id)
                        .bind(stats.to_string())
                        .bind(if incident_created { 0 } else { 1 })
                        .execute(&mut *tx)
                        .await
                        .map_err(internal)?;
                }
            }
            // While MP-Feuer leads, the incident data follow its primary report.
            if external_leading && reports[report_index].primary && !incident_created {
                let location = json!({
                    "street": f("street"), "houseNumber": "", "postalCode": f("postalCode"), "city": f("city"),
                    "district": f("district"), "object": f("object"), "addition": "", "latitude": null, "longitude": null,
                });
                sqlx::query(
                    r#"update incidents.incident set
                           alarm_keyword = $2, alarm_message = $3, alarmed_at = $4, location = $5::jsonb,
                           version = version + 1
                       where id = $1"#,
                )
                .bind(incident_id)
                .bind(&keyword)
                .bind(f("message"))
                .bind(begin)
                .bind(location.to_string())
                .execute(&mut *tx)
                .await
                .map_err(internal)?;
            }
            sqlx::query(
                r#"update incidents.report set
                       alarmed_at = $2, returned_at = $3, end_confirmed = $4, situation = $5, actions = $6, cause = $7,
                       incident_commander = $8, equipment = $9, departed_at = $10, weather = $11::jsonb, status = $12,
                       locked = $13, locked_by = $14, locked_at = $15, managed_by = $16, "primary" = $17,
                       version = version + $18
                   where id = $1"#,
            )
            .bind(report_id)
            .bind(begin)
            .bind(returned_at)
            .bind(end_time > begin && end.is_some())
            .bind(f("situation"))
            .bind(&actions)
            .bind(f("cause"))
            .bind(f("commander"))
            .bind(f("equipment"))
            .bind(departed_at)
            .bind(weather_of(f("weather")).to_string())
            .bind(status)
            .bind(locked)
            .bind(if locked { Some(locked_by_label) } else { None })
            .bind(if locked { Some(Utc::now()) } else { None })
            .bind(managed_by)
            .bind(reports[report_index].primary)
            .bind(if created { 0 } else { 1 })
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            reports[report_index].managed_by = Some(managed_by.to_string());
            if let Some(before) = report_before {
                let _ = history::record_updated(&mut *tx, &actor, REPORT, report_id, None, &before, REPORT_RENAMES)
                    .await
                    .map_err(internal)?;
            } else {
                history::record_created(&mut *tx, &actor, REPORT, report_id, None, REPORT_RENAMES)
                    .await
                    .map_err(internal)?;
            }
            if let Some(before) = incident_before {
                let _ = history::record_updated(&mut *tx, &actor, INCIDENT, incident_id, None, &before, &[])
                    .await
                    .map_err(internal)?;
            } else {
                // Nest creates the incident (its first flush) before the statistics of the primary report are set:
                // `created` without them, then `updated` with the statistics (old: null).
                let has_statistics: bool = sqlx::query_scalar("select statistics is not null from incidents.incident where id = $1")
                    .bind(incident_id)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(internal)?;
                if has_statistics {
                    history::record_created_skipping(&mut *tx, &actor, INCIDENT, incident_id, None, &[], &["statistics", "statisticsExcluded", "statisticsExcludedReason", "anonymizedAt"])
                        .await
                        .map_err(internal)?;
                    let mut before = history::load_fields(&mut *tx, INCIDENT, incident_id, &[], &[])
                        .await
                        .map_err(internal)?
                        .unwrap_or_default();
                    before.insert("statistics".into(), Value::Null);
                    let _ = history::record_updated(&mut *tx, &actor, INCIDENT, incident_id, None, &before, &[])
                        .await
                        .map_err(internal)?;
                } else {
                    history::record_created_skipping(&mut *tx, &actor, INCIDENT, incident_id, None, &[], INCIDENT_IMPORT_UNSET)
                        .await
                        .map_err(internal)?;
                }
                historized_incidents.insert(incident_id);
            }

            // Personnel and vehicles come again from the rows; a vehicle removed in MP-Feuer goes as well.
            // Nest `em.remove` + recreate → HistorySubscriber deleted/created (parent report).
            for table in [PERSONNEL, VEHICLE, PARTY, AGENCY] {
                delete_children(&mut *tx, &actor, table, report_id)
                    .await
                    .map_err(internal)?;
            }
            for party in listed(f("involved")) {
                let party_id = Uuid::now_v7();
                sqlx::query(
                    r#"insert into incidents.involved_party (id, report_id, role, name, street, postal_code, city, phone, license_plate, notes)
                       values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)"#,
                )
                .bind(party_id)
                .bind(report_id)
                .bind(if text(&party, "role").is_empty() { "other" } else { text(&party, "role") })
                .bind(text(&party, "name"))
                .bind(text(&party, "street"))
                .bind(text(&party, "postalCode"))
                .bind(text(&party, "city"))
                .bind(text(&party, "phone"))
                .bind(text(&party, "licensePlate"))
                .bind(text(&party, "notes"))
                .execute(&mut *tx)
                .await
                .map_err(internal)?;
                history::record_created(
                    &mut *tx,
                    &actor,
                    PARTY,
                    party_id,
                    Some(HistoryParent::new(REPORT, report_id)),
                    CHILD_RENAMES,
                )
                .await
                .map_err(internal)?;
            }
            for agency in listed(f("agencies")) {
                let agency_id = Uuid::now_v7();
                sqlx::query(r#"insert into incidents.other_agency (id, report_id, organization, forces, vehicles, notes) values ($1, $2, $3, $4, $5, $6)"#)
                    .bind(agency_id)
                    .bind(report_id)
                    .bind(text(&agency, "organization"))
                    .bind(agency.get("forces").and_then(Value::as_i64).and_then(|n| i32::try_from(n).ok()))
                    .bind(agency.get("vehicles").and_then(Value::as_i64).and_then(|n| i32::try_from(n).ok()))
                    .bind(text(&agency, "notes"))
                    .execute(&mut *tx)
                    .await
                    .map_err(internal)?;
                history::record_created(
                    &mut *tx,
                    &actor,
                    AGENCY,
                    agency_id,
                    Some(HistoryParent::new(REPORT, report_id)),
                    CHILD_RENAMES,
                )
                .await
                .map_err(internal)?;
            }
            handled_order.push(report_id);
            handled.insert(
                report_id,
                ReportMem { alarmed_at: begin, departed_at, returned_at, seen: HashSet::new(), vehicles: vec![], crew_vehicles: vec![] },
            );
        }

        let date = local_date(begin);
        let members: Vec<usize> = (0..persons.len()).filter(|&i| persons[i].member_on(&date)).collect();
        for (position, ImportRow { row, values }) in group.iter().enumerate() {
            let get = |k: &str| values.get(k).map(String::as_str).unwrap_or("");
            // Messages about the report appear once, at its first row.
            let mut messages: Vec<Value> = if position == 0 { group_messages.clone() } else { vec![] };
            if let (Some(target), Some(from)) = (moved_to, named_department) {
                messages.push(message("incidents.import.commandMovedToDepartment", json!({ "name": target.name, "department": from.name })));
            }
            // Vehicles of a report that is not rewritten stay as they are.
            let keeps_vehicles = appended.contains(&report_id);
            let Some(mem) = handled.get_mut(&report_id) else { continue };

            // A row without a person carries only the report (e.g. the report row of a data transfer).
            if get("personName").trim().is_empty() && get("personnelNumber").trim().is_empty() {
                // A vehicle of the report that nobody is booked on (MP-Feuer keeps those in EIN_FAHRZ).
                let vehicle_text = if keeps_vehicles { "" } else { get("vehicle").trim() };
                if !vehicle_text.is_empty() {
                    let found = find_vehicle(&vehicles, vehicle_text).or_else(|| {
                        let key = mappings.mapped("vehicle", vehicle_text)?;
                        vehicles.iter().find(|v| v.id.to_string() == key)
                    });
                    match found {
                        Some(v) => {
                            vehicle_times(mem, &v.id.to_string(), values);
                        }
                        None => {
                            messages.push(message("incidents.api.unknownVehicle", json!({ "kind": "vehicle", "value": vehicle_text })));
                            mappings.unmatch("vehicle", vehicle_text);
                        }
                    }
                }
                results.push(row_result(*row, if created { "create" } else { "update" }, &label, messages));
                continue;
            }

            // The person: by personnel number, else by name among the members on the day, else by a unique name among all persons.
            let by_number = if get("personnelNumber").is_empty() {
                None
            } else {
                persons.iter().find(|p| p.personnel_number.as_deref() == Some(get("personnelNumber")))
            };
            let person = by_number.or_else(|| {
                let wanted = name_key(get("personName"));
                if wanted.is_empty() {
                    return None;
                }
                let matches: Vec<&PersonRec> = members
                    .iter()
                    .map(|&i| &persons[i])
                    .filter(|p| name_key(&format!("{} {}", p.last_name, p.first_name)) == wanted)
                    .collect();
                if matches.len() == 1 {
                    return Some(matches[0]);
                }
                if !matches.is_empty() {
                    return None;
                }
                // Nobody on that day: a name that is unique among all persons still counts (membership may start later).
                let all = persons.iter().filter(|p| !p.periods.is_empty()).map(|p| (name_key(&format!("{} {}", p.last_name, p.first_name)), p));
                unique_by_name(&wanted, all)
            });
            let Some(person) = person else {
                let name = if !get("personName").is_empty() { get("personName") } else { get("personnelNumber") };
                results.push(row_result(*row, "error", &label, vec![message("incidents.import.unknownPerson", json!({ "name": name }))]));
                continue;
            };
            if mem.seen.contains(&person.id) {
                results.push(row_result(*row, "unchanged", &label, vec![json!({ "code": "incidents.personTwiceInReport" })]));
                continue;
            }
            mem.seen.insert(person.id);

            let vehicle_text = if keeps_vehicles { "" } else { get("vehicle").trim() };
            let vehicle = find_vehicle(&vehicles, vehicle_text).or_else(|| {
                if vehicle_text.is_empty() {
                    return None;
                }
                let key = mappings.mapped("vehicle", vehicle_text)?;
                vehicles.iter().find(|v| v.id.to_string() == key)
            });
            let standby = yes(get("standby"));
            let station = if standby { department.and_then(|d| stations.iter().find(|(_, dept)| *dept == d.id)).map(|(id, _)| *id) } else { None };
            if !vehicle_text.is_empty() && vehicle.is_none() && !standby {
                messages.push(message("incidents.api.unknownVehicle", json!({ "kind": "vehicle", "value": vehicle_text })));
                mappings.unmatch("vehicle", vehicle_text);
            }
            // A function text may also stand for a flag (e.g. "Arbeitszeit Stadt Musterstadt": during working hours),
            // chosen now or remembered from an earlier import.
            let function_text = get("function").trim();
            let mut function = find_function(&functions, function_text);
            let mut function_target: Option<&'static str> = None;
            if !function_text.is_empty() && function.is_none() {
                let key = mappings.mapped("function", function_text);
                function = functions.iter().find(|f| f.active && Some(f.key.as_str()) == key.as_deref());
                function_target = function_target_of(key.as_deref());
            }
            if !function_text.is_empty() && function.is_none() && function_target.is_none() {
                messages.push(message("incidents.import.unknownFunction", json!({ "kind": "function", "value": function_text })));
                mappings.unmatch("function", function_text);
            }
            let vehicle_id = if standby { None } else { vehicle.map(|v| v.id.to_string()) };
            let own = vehicle_id.as_ref().map(|id| {
                let at = vehicle_times(mem, id, values);
                (mem.vehicles[at].alarmed_at, mem.vehicles[at].returned_at)
            });
            // Times equal to those the person inherits (vehicle, else report) are stored as `null` and follow them.
            let inherited_from = own.and_then(|o| o.0).unwrap_or(mem.alarmed_at);
            let inherited_to = own.and_then(|o| o.1).unwrap_or(mem.returned_at);
            let from = time(get("from")).filter(|f| *f != inherited_from);
            let to = time(get("to")).filter(|t| *t != inherited_to);
            let personnel_id = Uuid::now_v7();
            sqlx::query(
                r#"insert into incidents.report_personnel
                       (id, report_id, person_id, vehicle_id, standby_station_id, function, breathing_apparatus,
                        "from", "to", loss_of_earnings, during_working_hours, allowances)
                   values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, '[]'::jsonb)"#,
            )
            .bind(personnel_id)
            .bind(report_id)
            .bind(person.id.to_string())
            .bind(&vehicle_id)
            .bind(station.map(|s| s.to_string()))
            .bind(function.map(|f| f.key.clone()))
            .bind(yes(get("breathing")))
            .bind(from)
            .bind(to)
            .bind(yes(get("lossOfEarnings")) || function_target == Some("loss-of-earnings"))
            .bind(function_target == Some("during-working-hours"))
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            history::record_created(
                &mut *tx,
                &actor,
                PERSONNEL,
                personnel_id,
                Some(HistoryParent::new(REPORT, report_id)),
                CHILD_RENAMES,
            )
            .await
            .map_err(internal)?;
            if let Some(id) = vehicle_id {
                mem.crew_vehicles.push(id);
            }
            results.push(row_result(*row, if created { "create" } else { "update" }, &label, messages));
        }
    }

    // Every vehicle with crew belongs to the report's vehicles (times empty = those of the report), whether the report
    // comes from the editor, an import or the API; cost recovery bills these vehicles.
    for report_id in &handled_order {
        let Some(mem) = handled.get_mut(report_id) else { continue };
        let listed: HashSet<String> = mem.vehicles.iter().map(|v| v.vehicle_id.clone()).collect();
        let mut listed = listed;
        let crew: Vec<String> = mem.crew_vehicles.clone();
        for id in crew {
            if listed.insert(id.clone()) {
                mem.vehicles.push(VehicleEntry { vehicle_id: id, alarmed_at: None, departed_at: None, returned_at: None, kilometres: None });
            }
        }
        for v in &mem.vehicles {
            insert_vehicle(&mut tx, &actor, *report_id, v).await?;
        }
    }

    let mut billing_changes: Vec<(Uuid, String, bool)> = Vec::new();
    for (incident_id, all_billing) in &incident_billing {
        if let Some(change) = sync_incident_billing(&mut tx, &actor, *incident_id, *all_billing, locked_by_label).await? {
            billing_changes.push(change);
        }
    }
    if dry_run {
        tx.rollback().await.map_err(internal)?;
    } else {
        tx.commit().await.map_err(internal)?;
        for (incident_id, dispatch_number, released) in &billing_changes {
            if *released {
                events::publish_billing_released_ctx(&events_ctx, *incident_id, dispatch_number).await;
            } else {
                events::publish_billing_unreleased_ctx(&events_ctx, *incident_id, dispatch_number, label_reason(locked_by_label)).await;
            }
        }
        // Other modules hear of new incidents and MP-Feuer releases only after the commit (Nest `announce`).
        for incident_id in &created_incidents {
            events::publish_created_ctx(&events_ctx, *incident_id, "import", &[], None).await;
        }
        if let Some(from) = external_events_from.as_deref() {
            announce_releases(&events_ctx, &before_release, from).await;
        }
    }
    let mut results = results;
    results.sort_by_key(|r| r.get("row").and_then(Value::as_u64).unwrap_or(0));
    let mut result = ImportRunResult::from_row_actions(dry_run, results);
    let (unmatched, used) = mappings.into_unmatched_and_used();
    result.unmatched = unmatched;
    result.used = used;
    Ok(result)
}

async fn insert_vehicle(
    tx: &mut PgConnection,
    actor: &HistoryActor,
    report_id: Uuid,
    v: &VehicleEntry,
) -> Result<(), ImportRunError> {
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into incidents.report_vehicle (id, report_id, vehicle_id, alarmed_at, departed_at, returned_at, kilometres)
           values ($1, $2, $3, $4, $5, $6, $7)"#,
    )
    .bind(id)
    .bind(report_id)
    .bind(&v.vehicle_id)
    .bind(v.alarmed_at)
    .bind(v.departed_at)
    .bind(v.returned_at)
    .bind(v.kilometres)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    history::record_created(
        &mut *tx,
        actor,
        VEHICLE,
        id,
        Some(HistoryParent::new(REPORT, report_id)),
        CHILD_RENAMES,
    )
    .await
    .map_err(internal)?;
    Ok(())
}

/// The import locks every released report (a source release for compensation or for billing); drafts stay editable.
fn locks_on_import(source_status: &str) -> bool {
    source_status != "draft"
}

fn label_reason(label: &str) -> &'static str {
    if label == "MP-Feuer" { "mp-feuer" } else { "import" }
}

/// Sets or lifts the release of the incident for billing from the source: released when all imported reports are
/// released for billing there and all reports of the incident are released here; an import lifts only the release it
/// made itself (`billing_released_by` is its label), never one a person made. Returns what changed
/// (incident, dispatch number, now released) for the event after the commit.
async fn sync_incident_billing(
    tx: &mut PgConnection,
    actor: &HistoryActor,
    incident_id: Uuid,
    all_billing: bool,
    label: &str,
) -> Result<Option<(Uuid, String, bool)>, ImportRunError> {
    let row = sqlx::query("select dispatch_number, billing_released_at, billing_released_by from incidents.incident where id = $1")
        .bind(incident_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(internal)?;
    let dispatch_number: String = row.get("dispatch_number");
    let current: Option<DateTime<Utc>> = row.get("billing_released_at");
    let by: Option<String> = row.get("billing_released_by");
    let statuses: Vec<String> = sqlx::query_scalar("select status from incidents.report where incident_id = $1")
        .bind(incident_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(internal)?;
    // Only reports that no person touched count: a person who released or took back the incident cleared `managed_by`.
    let untouched: bool = sqlx::query_scalar("select coalesce(bool_and(managed_by is not null), false) from incidents.report where incident_id = $1")
        .bind(incident_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(internal)?;
    let want = all_billing && untouched && !statuses.is_empty() && statuses.iter().all(|s| s == "released-compensation");
    let change = match (want, current.is_some()) {
        (true, false) => true,
        (false, true) => matches!(by.as_deref(), Some("MP-Feuer") | Some("Import")),
        _ => false,
    };
    if !change {
        return Ok(None);
    }
    let before = history::load_fields(&mut *tx, INCIDENT, incident_id, &[], &[]).await.map_err(internal)?.unwrap_or_default();
    if want {
        sqlx::query("update incidents.incident set billing_released_at = now(), billing_released_by = $2, version = version + 1 where id = $1")
            .bind(incident_id)
            .bind(label)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
    } else {
        sqlx::query("update incidents.incident set billing_released_at = null, billing_released_by = null, version = version + 1 where id = $1")
            .bind(incident_id)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
    }
    let _ = history::record_updated(&mut *tx, actor, INCIDENT, incident_id, None, &before, &[]).await.map_err(internal)?;
    Ok(Some((incident_id, dispatch_number, want)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dept(name: &str, dept_type: &str, parent: Option<&Dept>) -> Dept {
        Dept { id: Uuid::now_v7(), name: name.into(), short_name: name.into(), dept_type: dept_type.into(), parent_id: parent.map(|p| p.id.to_string()) }
    }

    #[test]
    fn command_department_goes_to_its_parent_else_to_the_busiest_operational_one() {
        let erbach = dept("Abteilung Erbach", "operational", None);
        let bach = dept("Abteilung Bach", "operational", None);
        let command = dept("Führungsgruppe", "command", None);
        let own = dept("Führungsgruppe Bach", "command", Some(&bach));
        let counts = HashMap::from([(erbach.id.to_string(), 30), (bach.id.to_string(), 5)]);
        let all = vec![erbach, bach, command, own];
        let target = |c: &Dept, counts: &HashMap<String, i64>| command_target(&all, c, counts).map(|d| d.name.clone());
        assert_eq!(target(&all[2], &counts).as_deref(), Some("Abteilung Erbach"));
        assert_eq!(target(&all[3], &counts).as_deref(), Some("Abteilung Bach"));
        // A tie or no reports at all is ambiguous.
        assert_eq!(target(&all[2], &HashMap::new()), None);
        assert_eq!(target(&all[2], &HashMap::from([(all[0].id.to_string(), 5), (all[1].id.to_string(), 5)])), None);
        // The only operational department needs no reports.
        let alone = vec![dept("Abteilung Erbach", "operational", None), dept("Führungsgruppe", "command", None)];
        assert_eq!(command_target(&alone, &alone[1], &HashMap::new()).map(|d| d.name.as_str()), Some("Abteilung Erbach"));
    }

    #[test]
    fn locks_every_released_report_and_releases_for_compensation_only() {
        for text in ["", "Entwurf", "irgendwas Unbekanntes"] {
            assert!(!locks_on_import(status_of(text)), "{text}");
            assert_eq!(report_status(status_of(text)), "draft", "{text}");
        }
        for text in ["Freigabe Entschädigung", "Entschädigung ok", "Freigabe Abrechnung", "zur Abrechnung freigegeben", "released-billing"] {
            assert!(locks_on_import(status_of(text)), "{text}");
            assert_eq!(report_status(status_of(text)), "released-compensation", "{text}");
        }
    }

    fn values(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn parses_local_times_in_berlin() {
        // Summer time: UTC+2, winter time: UTC+1.
        assert_eq!(time("2026-07-01 10:00").unwrap().to_rfc3339(), "2026-07-01T08:00:00+00:00");
        assert_eq!(time("01.12.2026, 08:30:15").unwrap().to_rfc3339(), "2026-12-01T07:30:15+00:00");
        assert_eq!(time("1.3.26 7:05").unwrap().to_rfc3339(), "2026-03-01T06:05:00+00:00");
        assert_eq!(time("2026-07-01").unwrap().to_rfc3339(), "2026-06-30T22:00:00+00:00");
        assert!(time("morgen").is_none());
        assert!(time("2026-07-01 25:00").is_none());
        assert!(time("2026-07-01  10:00").is_none());
    }

    #[test]
    fn reads_german_and_iso_date_times_and_converts_them_in_berlin() {
        let local = |text: &str| parse_local_datetime(text).map(|t| t.format("%Y-%m-%dT%H:%M:%S").to_string());
        assert_eq!(local("21.10.2026 13:05").as_deref(), Some("2026-10-21T13:05:00"));
        assert_eq!(local("2026-10-21T13:05:00").as_deref(), Some("2026-10-21T13:05:00"));
        assert_eq!(local("21.10.2026").as_deref(), Some("2026-10-21T00:00:00"));
        assert_eq!(local("gestern"), None);
        assert_eq!(time("2026-10-21T13:05:00").unwrap().to_rfc3339(), "2026-10-21T11:05:00+00:00");
        assert_eq!(time("2026-12-21T13:05:00").unwrap().to_rfc3339(), "2026-12-21T12:05:00+00:00");
    }

    #[test]
    fn normalizes_names_and_flags() {
        assert_eq!(normalize_name("Abt. Muster-Stadt"), "musterstadt");
        assert_eq!(normalize_name("Abteilung Süd"), "süd");
        assert_eq!(name_key("Müller, Anna"), name_key("Anna Müller"));
        assert!(yes(" Ja ") && yes("✓") && !yes("nein"));
        assert_eq!(kilometres(" 12.5 "), Some(12));
        assert_eq!(kilometres("-3"), None);
        assert_eq!(kilometres(""), None);
    }

    #[test]
    fn reads_statistics_and_status() {
        let (stats, message) = statistics_of(&values(&[("mainType", "Brand"), ("fireSize", "Kleinbrand A"), ("rescued", "2")]));
        assert!(message.is_none());
        let stats = stats.unwrap();
        assert_eq!(stats["mainType"], "fire");
        assert_eq!(stats["fireSize"], "small-a");
        assert_eq!(stats["rescued"], 2);
        assert_eq!(stats["ownMunicipality"], true);
        let (none, message) = statistics_of(&values(&[("mainType", "fire")]));
        assert!(none.is_none());
        assert_eq!(message.unwrap()["params"]["field"], "fireSize");
        assert!(statistics_of(&values(&[("mainType", "?")])).1.is_some());
        assert!(statistics_of(&values(&[])).1.is_none());
        assert_eq!(status_of("Freigabe Abrechnung"), "released-billing");
        assert_eq!(status_of("zur Abrechnung freigegeben"), "released-billing");
        assert_eq!(status_of("Entschädigung ok"), "released-compensation");
        assert_eq!(status_of("irgendwas"), "draft");
    }

    #[test]
    fn numbers_reports_per_year() {
        let numbers = vec!["2026-001".to_string(), "2026-007".to_string(), "2025-009".to_string()];
        assert_eq!(next_sequence(&numbers, "2026-", |n| n.split('-').nth(1).unwrap_or("")), "008");
        assert_eq!(next_sequence(&[], "2026-", |n| n), "001");
    }

    #[test]
    fn vehicle_times_follow_the_report() {
        let begin = time("2026-07-01 10:00").unwrap();
        let mut mem = ReportMem {
            alarmed_at: begin,
            departed_at: None,
            returned_at: begin + Duration::hours(1),
            seen: HashSet::new(),
            vehicles: vec![],
            crew_vehicles: vec![],
        };
        let at = vehicle_times(&mut mem, "v1", &values(&[("vehicleAlarmedAt", "2026-07-01 10:00"), ("vehicleReturnedAt", "2026-07-01 12:00"), ("vehicleKilometres", "14")]));
        assert_eq!(mem.vehicles[at].alarmed_at, None);
        assert_eq!(mem.vehicles[at].returned_at, time("2026-07-01 12:00"));
        assert_eq!(mem.vehicles[at].kilometres, Some(14));
    }

    #[test]
    fn reads_statistics_codes_and_names_of_the_state_template() {
        let (stats, message) = statistics_of(&values(&[("mainType", "fire"), ("fireSize", "Kleinbrand A")]));
        assert!(message.is_none());
        let stats = stats.unwrap();
        assert_eq!((stats["mainType"].as_str(), stats["fireSize"].as_str(), stats["ownMunicipality"].as_bool()), (Some("fire"), Some("small-a"), Some(true)));
        let (technical, message) = statistics_of(&values(&[
            ("mainType", "Technische Hilfe"), ("technicalCategory", "rescue-persons"), ("rescued", "2"), ("trafficAccident", "ja"), ("ownMunicipality", "nein"),
        ]));
        assert!(message.is_none());
        let technical = technical.unwrap();
        assert_eq!(technical["mainType"], "technical-assistance");
        assert_eq!(technical["technicalCategory"], "rescue-persons");
        assert_eq!(technical["rescued"], 2);
        assert_eq!(technical["trafficAccident"], true);
        assert_eq!(technical["ownMunicipality"], false);
        let alarm = statistics_of(&values(&[("mainType", "false-alarm"), ("falseAlarmType", "Brandmeldeanlage")])).0.unwrap();
        assert_eq!(alarm["falseAlarmType"], "fire-alarm-system");
    }

    #[test]
    fn has_no_statistics_without_main_type_and_reports_unknown_or_incomplete_ones() {
        assert_eq!(statistics_of(&values(&[])), (None, None));
        let (_, message) = statistics_of(&values(&[("mainType", "Brand")]));
        assert_eq!(message.unwrap(), json!({ "code": "incidents.import.invalidStatistics", "params": { "field": "fireSize", "value": "" } }));
        let (_, message) = statistics_of(&values(&[("mainType", "Weltraum")]));
        assert_eq!(message.unwrap(), json!({ "code": "incidents.import.invalidStatistics", "params": { "field": "mainType", "value": "Weltraum" } }));
        let (_, message) = statistics_of(&values(&[("mainType", "other"), ("dead", "viele")]));
        assert_eq!(message.unwrap()["params"]["field"], "dead");
    }

    #[test]
    fn reads_release_status_from_codes_names_and_texts() {
        assert_eq!(status_of("released-billing"), "released-billing");
        assert_eq!(status_of("Freigabe Entschädigung"), "released-compensation");
        assert_eq!(status_of("zur Abrechnung freigegeben"), "released-billing");
        assert_eq!(status_of("noch nicht abrechnen"), "draft");
        assert_eq!(status_of(""), "draft");
    }
}
