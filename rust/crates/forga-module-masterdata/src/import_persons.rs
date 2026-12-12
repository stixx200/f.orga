//! Person import (`masterdata.persons`) – Nest `PersonsImport.run`.
//!
//! Creates or updates persons, e.g. from the MP-Feuer export "Personal.xlsx". Persons are matched by personnel number,
//! otherwise by first and last name (and date of birth). New persons get one primary membership in the department of
//! the row; existing persons are updated only when the option `updateExisting` is set (default: on).
//!
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::http::StatusCode;
use chrono::{Datelike, Duration, NaiveDate, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::access::{can_anywhere, can_for_departments, can_in, holds};
use forga_core::history::{self, HistoryActor, HistoryParent};
use crate::persons_write::is_valid_iban;
use forga_core::import_normalize::{normalize_heading, parse_date};
use forga_core::import_run::{
    ImportProfileRunner, ImportRow, ImportRunError, ImportRunFuture, ImportRunInput, ImportRunResult,
    SharedRunner, ValueMappings,
};
use serde_json::{json, Map, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

const PERSON_TABLE: &str = "masterdata.person";
const MEMBERSHIP_TABLE: &str = "masterdata.membership";
const DEPARTMENT_TABLE: &str = "masterdata.department";
const MEMBERSHIP_RENAMES: &[(&str, &str)] = &[("personId", "person"), ("departmentId", "department")];
const DEPARTMENT_RENAMES: &[(&str, &str)] = &[("parentId", "parent"), ("commanderId", "commander")];
const PERSON_CREATE_SKIP: &[&str] = &["anonymizedAt", "fileAnonymizedAt", "probationDecidedOn", "admittedOn"];

const KIND_EXIT_REASON: &str = "exit-reason";
const WRITE: &str = "masterdata.persons.write";
const SENSITIVE: &str = "masterdata.persons.sensitive";
const ORGANIZATION_MANAGE: &str = "masterdata.organization.manage";

pub fn runner() -> SharedRunner {
    Arc::new(PersonsRunner)
}

struct PersonsRunner;

impl ImportProfileRunner for PersonsRunner {
    fn run<'a>(
        &'a self,
        pool: &'a PgPool,
        rows: Vec<ImportRow>,
        input: ImportRunInput,
    ) -> ImportRunFuture<'a> {
        Box::pin(async move { run_persons(pool, rows, input).await })
    }
}

fn internal<E: std::fmt::Debug>(error: E) -> ImportRunError {
    tracing::error!(?error, "import step failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal")
}

/// Today in Europe/Berlin as `YYYY-MM-DD` (Nest `berlinDate()`).
fn berlin_today() -> String {
    Utc::now().with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

// ---------------------------------------------------------------------------------------------------------------
// Value tables
// ---------------------------------------------------------------------------------------------------------------

fn gender_of(key: &str) -> Option<&'static str> {
    Some(match key {
        "w" | "weiblich" | "female" | "f" => "female",
        "m" | "maennlich" | "male" => "male",
        "d" | "divers" => "diverse",
        _ => return None,
    })
}

fn status_of(key: &str) -> Option<&'static str> {
    Some(match key {
        "aktiv" | "active" => "active",
        "passiv" | "passive" => "passive",
        "jugend" | "youth" => "youth",
        "probezeit" | "probation" => "probation",
        "altersabteilung" | "veterans" => "veterans",
        _ => return None,
    })
}

fn salutation_gender(key: &str) -> Option<&'static str> {
    match key {
        "herr" => Some("male"),
        "frau" => Some("female"),
        _ => None,
    }
}

/// Keys of the exit reason catalog for the usual MP-Feuer texts, first hit wins (words of the JS regular
/// expressions, matched in the lower-cased text).
const EXIT_REASONS: [(&[&str], &str); 6] = [
    (&["verstorben", "tod"], "death"),
    (&["umzug", "umgezogen", "wegzug", "verzogen"], "relocation"),
    (&["krank", "gesundheit"], "health"),
    (&["alter"], "age-limit"),
    (&["ausschluss", "ausgeschlossen"], "exclusion"),
    (&["wunsch", "interesse", "kündigung", "kuendigung", "austritt"], "own-request"),
];

/// Fields taken over as they are: (key of the row, column).
const TEXT_FIELDS: [(&str, &str); 12] = [
    ("personnelNumber", "personnel_number"),
    ("salutation", "salutation"),
    ("title", "title"),
    ("firstName", "first_name"),
    ("lastName", "last_name"),
    ("street", "street"),
    ("postalCode", "postal_code"),
    ("city", "city"),
    ("phonePrivate", "phone_private"),
    ("phoneMobile", "phone_mobile"),
    ("phoneWork", "phone_work"),
    ("email", "email"),
];

fn column_of(key: &str) -> &'static str {
    match key {
        "gender" => "gender",
        "birthDate" => "birth_date",
        "joinedOn" => "joined_on",
        other => TEXT_FIELDS.iter().find(|(k, _)| *k == other).map(|(_, c)| *c).unwrap_or("id"),
    }
}

fn is_date_field(key: &str) -> bool {
    key == "birthDate" || key == "joinedOn"
}

// ---------------------------------------------------------------------------------------------------------------
// Departments
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct ParsedDepartment {
    key: String,
    dept_type: &'static str,
    place: String,
}

/// `text` without the (ASCII, lower-case) `prefix`, compared case-insensitively.
fn strip_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let mut chars = text.char_indices();
    for p in prefix.chars() {
        let (_, c) = chars.next()?;
        if c.to_ascii_lowercase() != p {
            return None;
        }
    }
    Some(&text[chars.next().map(|(i, _)| i).unwrap_or(text.len())..])
}

/// `^(abteilung|abt\.?)\s*` removed (case-insensitive).
fn strip_abt(text: &str) -> Option<&str> {
    let rest = strip_ci(text, "abteilung")
        .or_else(|| strip_ci(text, "abt").map(|r| r.strip_prefix('.').unwrap_or(r)))?;
    Some(rest.trim_start())
}

/// Department names in MP-Feuer exports look like "Abt. Musterstadt", "Altersabt. Musterstadt", "Sonderdienste".
/// Returns the key, the type it implies and the place name (Nest `parseDepartmentName`).
fn parse_department_name(text: &str) -> ParsedDepartment {
    let value = text.trim();
    if let Some(rest) = strip_ci(value, "alters") {
        if let Some(place) = strip_abt(rest.trim_start()) {
            return ParsedDepartment {
                key: format!("veterans:{}", normalize_heading(place)),
                dept_type: "veterans",
                place: place.to_string(),
            };
        }
    }
    let lower = value.to_lowercase();
    let typed = |dept_type| ParsedDepartment { key: normalize_heading(value), dept_type, place: value.to_string() };
    if lower.contains("sonderdienst") {
        return typed("special-service");
    }
    if lower.contains("führungsgruppe") || lower.contains("fuehrungsgruppe") {
        return typed("command");
    }
    if lower.contains("jugend") {
        return typed("youth");
    }
    let place = strip_abt(value).unwrap_or(value);
    ParsedDepartment { key: normalize_heading(place), dept_type: "operational", place: place.to_string() }
}

/// Key of an existing department (Nest `departmentKey`).
fn department_key(name: &str, dept_type: &str) -> String {
    let parsed = parse_department_name(name);
    if dept_type == "veterans" {
        format!("veterans:{}", normalize_heading(&parsed.place))
    } else {
        parsed.key
    }
}

#[derive(Clone)]
struct Dept {
    id: Uuid,
    name: String,
    short_name: String,
    dept_type: String,
}

// ---------------------------------------------------------------------------------------------------------------
// Driving licence (Nest `readDriverLicense` / `importedLicense`)
// ---------------------------------------------------------------------------------------------------------------

/// Classes issued for a limited time; a single expiry date of old data belongs to these.
const TIME_LIMITED_CLASSES: [&str; 4] = ["C1", "C1E", "C", "CE"];

#[derive(Debug, Clone, PartialEq)]
struct License {
    classes: Vec<(String, Option<String>)>,
    document_expires_on: Option<String>,
    last_checked_on: Option<String>,
    last_check_method: Option<String>,
    legacy_checked_on: Option<String>,
    expiry_to_verify: bool,
}

impl License {
    fn empty() -> Self {
        Self {
            classes: vec![],
            document_expires_on: None,
            last_checked_on: None,
            last_check_method: None,
            legacy_checked_on: None,
            expiry_to_verify: false,
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "classes": self.classes.iter().map(|(c, e)| json!({ "class": c, "expiresOn": e })).collect::<Vec<_>>(),
            "documentExpiresOn": self.document_expires_on,
            "lastCheckedOn": self.last_checked_on,
            "lastCheckMethod": self.last_check_method,
            "legacyCheckedOn": self.legacy_checked_on,
            "expiryToVerify": self.expiry_to_verify,
        })
    }
}

fn opt_string(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

fn valid_class(name: &str) -> Option<String> {
    let name = name.trim();
    (!name.is_empty() && name.chars().count() <= 6).then(|| name.to_uppercase())
}

/// Reads a stored value of any age (old: classes as texts and one `expiresOn`); broken values count as no licence.
fn read_license(value: &Value) -> License {
    read_license_checked(value).unwrap_or_else(License::empty)
}

fn read_license_checked(value: &Value) -> Option<License> {
    let Some(object) = value.as_object() else { return Some(License::empty()) };
    let raw_classes: Vec<&Value> = object.get("classes").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
    let old = raw_classes.iter().any(|c| c.is_string()) || object.contains_key("expiresOn");
    let expiry = opt_string(object.get("expiresOn"));
    let mut classes = Vec::new();
    for c in &raw_classes {
        match c {
            Value::String(name) => {
                let class = valid_class(name)?;
                let expires = expiry.clone().filter(|_| TIME_LIMITED_CLASSES.contains(&name.trim().to_uppercase().as_str()));
                classes.push((class, expires));
            }
            Value::Object(o) => {
                let class = valid_class(o.get("class").and_then(Value::as_str)?)?;
                classes.push((class, opt_string(o.get("expiresOn"))));
            }
            // Other values are dropped by the upgrade; in the new format they would be a broken value.
            _ if old => {}
            _ => return None,
        }
    }
    let stored = |key: &str| opt_string(object.get(key));
    if !old {
        return Some(License {
            classes,
            document_expires_on: stored("documentExpiresOn"),
            last_checked_on: stored("lastCheckedOn"),
            last_check_method: stored("lastCheckMethod"),
            legacy_checked_on: stored("legacyCheckedOn"),
            expiry_to_verify: object.get("expiryToVerify").and_then(Value::as_bool).unwrap_or(false),
        });
    }
    let assigned = expiry.is_some() && classes.iter().any(|(_, e)| *e == expiry);
    let checked = stored("lastCheckedOn");
    Some(License {
        classes,
        document_expires_on: stored("documentExpiresOn").or_else(|| expiry.clone().filter(|_| !assigned)),
        last_check_method: checked.as_ref().map(|_| "legacy".to_string()),
        legacy_checked_on: stored("legacyCheckedOn").or_else(|| checked.clone()),
        last_checked_on: checked,
        expiry_to_verify: object.get("expiryToVerify").and_then(Value::as_bool).unwrap_or(assigned),
    })
}

/// Classes like "B, BE, C1/C" with one expiry date, read like old data: the date goes to the time-limited classes
/// C1, C1E, C and CE and is marked for verification at the first check.
fn imported_license(classes: &str, expires_on: Option<&str>) -> Option<License> {
    let mut names: Vec<String> = Vec::new();
    for name in classes.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '/')).map(str::trim).filter(|s| !s.is_empty()) {
        let upper = name.to_uppercase();
        if !names.contains(&upper) {
            names.push(upper);
        }
    }
    if names.is_empty() {
        return None;
    }
    let mut object = Map::new();
    object.insert("classes".into(), json!(names));
    if let Some(e) = expires_on {
        object.insert("expiresOn".into(), json!(e));
    }
    Some(read_license(&Value::Object(object)))
}

// ---------------------------------------------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------------------------------------------

fn is_real_date(value: &str) -> bool {
    NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (y, m) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    NaiveDate::from_ymd_opt(y, m, 1)
        .and_then(|d| d.pred_opt())
        .map(|d| d.day())
        .unwrap_or(28)
}

/// End of the probation: the day before the anniversary after `months`, clamped to the end of the month
/// (Nest `probationEnd`).
fn probation_end(date: &str, months: i64) -> Option<String> {
    let start = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let total = i64::from(start.year()) * 12 + i64::from(start.month0()) + months;
    let year = i32::try_from(total.div_euclid(12)).ok()?;
    let month = u32::try_from(total.rem_euclid(12)).ok()? + 1;
    let day = start.day().min(days_in_month(year, month));
    let anniversary = NaiveDate::from_ymd_opt(year, month, day)?;
    Some((anniversary - Duration::days(1)).format("%Y-%m-%d").to_string())
}

// ---------------------------------------------------------------------------------------------------------------
// Payout account (bank data)
// ---------------------------------------------------------------------------------------------------------------

/// Columns of the file that make up the payout account (`bank` of the person), sensitive like the bank data itself.
const BANK_KEYS: [&str; 4] = ["iban", "accountHolder", "businessPartner", "contractAccount"];

fn has_bank_values(values: &HashMap<String, String>) -> bool {
    BANK_KEYS.iter().any(|k| values.get(*k).is_some_and(|v| !v.trim().is_empty()))
}

/// Same rule as `account_ref_of` of the person file: starts with a letter or digit, then letters, digits, `-` and `/`,
/// up to 20 characters.
fn valid_account_ref(value: &str) -> bool {
    value.chars().count() <= 20
        && value.chars().next().is_none_or(|c| c.is_ascii_alphanumeric())
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '/')
}

/// Message of the preview for a payout account that is set (the numbers themselves are not shown).
fn bank_message(bank: &Value) -> &'static str {
    if bank.get("businessPartner").and_then(Value::as_str).is_some_and(|v| !v.is_empty()) {
        "masterdata.import.bankSetPartner"
    } else if bank.get("iban").and_then(Value::as_str).is_some_and(|v| !v.is_empty()) {
        "masterdata.import.bankSetIban"
    } else {
        "masterdata.import.bankSetHolder"
    }
}

/// The payout account after the row: the stored account with the values of the file. An IBAN replaces a business
/// partner account and the other way round (a person has one or the other); the holder only changes when given.
/// `Err(code)` for values the person file would refuse, `Ok(None)` when the row has no bank values.
fn merged_bank(current: &Value, get: &dyn Fn(&str) -> String) -> Result<Option<Value>, &'static str> {
    let text = |key: &str| current.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let iban: String = get("iban").split_whitespace().collect::<String>().to_uppercase();
    let holder = get("accountHolder").trim().to_string();
    let partner = get("businessPartner").trim().to_string();
    let contract = get("contractAccount").trim().to_string();
    if iban.is_empty() && holder.is_empty() && partner.is_empty() && contract.is_empty() {
        return Ok(None);
    }
    if !iban.is_empty() && !is_valid_iban(&iban) {
        return Err("masterdata.import.invalidIban");
    }
    if !valid_account_ref(&partner) || !valid_account_ref(&contract) {
        return Err("masterdata.import.invalidAccountNumber");
    }
    if !iban.is_empty() && (!partner.is_empty() || !contract.is_empty()) {
        return Err("masterdata.import.payoutAccountExclusive");
    }
    let mut next = (text("iban"), text("accountHolder"), text("businessPartner"), text("contractAccount"));
    if !iban.is_empty() {
        next = (iban, next.1, String::new(), String::new());
    } else if !partner.is_empty() {
        let kept_contract = if contract.is_empty() { next.3.clone() } else { contract };
        next = (String::new(), next.1, partner, kept_contract);
    } else if !contract.is_empty() {
        // A contract account alone belongs to the business partner already stored.
        next.3 = contract;
    }
    if !holder.is_empty() {
        next.1 = holder;
    }
    if next.2.is_empty() && !next.3.is_empty() {
        return Err("masterdata.import.contractAccountNeedsPartner");
    }
    Ok(Some(json!({ "iban": next.0, "accountHolder": next.1, "businessPartner": next.2, "contractAccount": next.3 })))
}

// ---------------------------------------------------------------------------------------------------------------
// Persons in memory
// ---------------------------------------------------------------------------------------------------------------

struct PersonRec {
    id: Uuid,
    /// Values by key of the row (`firstName`, `birthDate`, `gender`, …); texts as stored, dates as `YYYY-MM-DD`.
    current: HashMap<&'static str, Option<String>>,
    status: String,
    driver_license: Value,
    /// Stored payout account (`bank`), `null` when none.
    bank: Value,
    /// Memberships: department, from, to.
    memberships: Vec<(Uuid, String, Option<String>)>,
    /// Departments of the person's primary memberships.
    primary_departments: Vec<Uuid>,
}

impl PersonRec {
    fn text(&self, key: &str) -> &str {
        self.current.get(key).and_then(|v| v.as_deref()).unwrap_or("")
    }

    fn active_in(&self, department: Uuid, today: &str) -> bool {
        self.memberships
            .iter()
            .any(|(d, from, to)| *d == department && from.as_str() <= today && to.as_deref().map_or(true, |t| t >= today))
    }

    /// Nest `departmentsOf`: current memberships, or all former ones once the person left.
    fn departments_of(&self, today: &str) -> Vec<String> {
        let current: Vec<&(Uuid, String, Option<String>)> = self
            .memberships
            .iter()
            .filter(|(_, from, to)| from.as_str() <= today && to.as_deref().map_or(true, |t| t >= today))
            .collect();
        let selected: Vec<&(Uuid, String, Option<String>)> =
            if !current.is_empty() || self.status != "left" {
                current
            } else {
                self.memberships.iter().collect()
            };
        let mut ids: Vec<String> = selected.iter().map(|(d, _, _)| d.to_string()).collect();
        ids.sort();
        ids.dedup();
        ids
    }
}

/// A value to write: text, date or JSON (cast in the statement).
enum Val {
    Text(String),
    Date(String),
    Json(Value),
}

fn placeholder(index: usize, val: &Val) -> String {
    match val {
        Val::Text(_) => format!("${index}"),
        Val::Date(_) => format!("${index}::date"),
        Val::Json(_) => format!("${index}::jsonb"),
    }
}

fn bind_all<'q>(
    mut query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    vals: &'q [(&'static str, Val)],
) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
    for (_, val) in vals {
        query = match val {
            Val::Text(s) | Val::Date(s) => query.bind(s.as_str()),
            Val::Json(v) => query.bind(v.to_string()),
        };
    }
    query
}

fn val_of(key: &str, value: &str) -> Val {
    if is_date_field(key) {
        Val::Date(value.to_string())
    } else {
        Val::Text(value.to_string())
    }
}

fn message(code: &str, params: Value) -> Value {
    json!({ "code": code, "params": params })
}

fn plain_message(code: &str) -> Value {
    json!({ "code": code })
}

fn row_result(row: u32, action: &str, label: &str, messages: Vec<Value>) -> Value {
    json!({ "row": row, "action": action, "label": label, "messages": messages })
}

// ---------------------------------------------------------------------------------------------------------------
// Additional memberships
// ---------------------------------------------------------------------------------------------------------------

enum MembershipOutcome {
    Added,
    /// The end date of a membership that had none was set.
    EndSet,
    Unchanged,
}

/// Adds a (non-primary) membership of `department` to the person unless one of that department overlaps the period
/// (periods that only touch at the end/start day do not overlap). A membership with the same start and no end gets the
/// end of the data, so that importing the same archives again changes nothing.
async fn add_membership(
    tx: &mut sqlx::PgConnection,
    actor: &HistoryActor,
    person: &mut PersonRec,
    department: Uuid,
    from: &str,
    to: Option<&str>,
    dry_run: bool,
) -> Result<MembershipOutcome, ImportRunError> {
    if let Some(existing) = person.memberships.iter_mut().find(|(d, f, _)| *d == department && f == from) {
        let Some(to) = to.filter(|_| existing.2.is_none()) else {
            return Ok(MembershipOutcome::Unchanged);
        };
        if !dry_run {
            let id: Uuid = sqlx::query_scalar(
                r#"select id from masterdata.membership where person_id = $1 and department_id = $2 and "from" = $3::date"#,
            )
            .bind(person.id)
            .bind(department)
            .bind(from)
            .fetch_one(&mut *tx)
            .await.map_err(internal)?;
            let before = history::load_fields(&mut *tx, MEMBERSHIP_TABLE, id, MEMBERSHIP_RENAMES, &[]).await.map_err(internal)?.unwrap_or_default();
            sqlx::query(r#"update masterdata.membership set "to" = $2::date where id = $1"#)
                .bind(id)
                .bind(to)
                .execute(&mut *tx)
                .await.map_err(internal)?;
            history::record_updated(
                &mut *tx,
                actor,
                MEMBERSHIP_TABLE,
                id,
                Some(HistoryParent::new(PERSON_TABLE, person.id)),
                &before,
                MEMBERSHIP_RENAMES,
            )
            .await.map_err(internal)?;
        }
        existing.2 = Some(to.to_string());
        return Ok(MembershipOutcome::EndSet);
    }
    let overlaps = person.memberships.iter().any(|(d, f, t)| {
        *d == department && to.map_or(true, |e| f.as_str() < e) && t.as_deref().map_or(true, |t| from < t)
    });
    if overlaps {
        return Ok(MembershipOutcome::Unchanged);
    }
    if !dry_run {
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into masterdata.membership (id, person_id, department_id, "from", "to", "primary")
               values ($1, $2, $3, $4::date, $5::date, false)"#,
        )
        .bind(id)
        .bind(person.id)
        .bind(department)
        .bind(from)
        .bind(to)
        .execute(&mut *tx)
        .await.map_err(internal)?;
        history::record_created(
            &mut *tx,
            actor,
            MEMBERSHIP_TABLE,
            id,
            Some(HistoryParent::new(PERSON_TABLE, person.id)),
            MEMBERSHIP_RENAMES,
        )
        .await.map_err(internal)?;
    }
    person.memberships.push((department, from.to_string(), to.map(str::to_string)));
    Ok(MembershipOutcome::Added)
}

async fn run_persons(
    pool: &PgPool,
    rows: Vec<ImportRow>,
    input: ImportRunInput,
) -> Result<ImportRunResult, ImportRunError> {
    let today = berlin_today();
    let update_existing = input.options.get("updateExisting").copied().unwrap_or(true);
    let create_departments = input.options.get("createDepartments").copied().unwrap_or(false)
        && can_anywhere(&input.user, ORGANIZATION_MANAGE);
    let sensitive = can_anywhere(&input.user, SENSITIVE);
    // Sensitive values (birth dates, payout accounts) wait for the second factor instead of being ignored.
    if !sensitive
        && holds(&input.user, SENSITIVE)
        && rows.iter().any(|r| r.values.get("birthDate").is_some_and(|v| !v.is_empty()) || has_bank_values(&r.values))
    {
        return Err((StatusCode::FORBIDDEN, "auth.stepUpRequired"));
    }
    let actor = HistoryActor::from(&input.user);
    let mut tx = pool.begin().await.map_err(internal)?;

    // Settings: probation length and switched-off fields of the person file (L10).
    let probation_months = sqlx::query_scalar::<_, Value>(r#"select value from core.setting where section = 'masterdata.membership'"#)
        .fetch_optional(&mut *tx)
        .await
        .map_err(internal)?
        .and_then(|v| v.get("probationMonths").and_then(Value::as_i64))
        .unwrap_or(12);
    let disabled: HashSet<String> =
        sqlx::query_scalar::<_, Value>(r#"select value from core.setting where section = 'masterdata.personFields'"#)
            .fetch_optional(&mut *tx)
            .await
            .map_err(internal)?
            .and_then(|v| v.get("disabled").and_then(Value::as_array).cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();

    let mut by_key: HashMap<String, Dept> = HashMap::new();
    for r in sqlx::query(r#"select id, name, short_name, type from masterdata.department order by name, id"#)
        .fetch_all(&mut *tx)
        .await
        .map_err(internal)?
    {
        let dept = Dept { id: r.get("id"), name: r.get("name"), short_name: r.get("short_name"), dept_type: r.get("type") };
        by_key.insert(department_key(&dept.name, &dept.dept_type), dept);
    }

    let exit_reasons: HashSet<String> =
        sqlx::query_scalar::<_, String>(r#"select key from masterdata.catalog_entry where kind = $1 and active"#)
            .bind(KIND_EXIT_REASON)
            .fetch_all(&mut *tx)
            .await
            .map_err(internal)?
            .into_iter()
            .collect();

    let remembered = if let Some(r) = input.remembered.clone() {
        r
    } else {
        let mut remembered: HashMap<String, HashMap<String, String>> = HashMap::new();
        for r in sqlx::query(r#"select kind, normalized, key from core.import_mapping where kind = $1"#)
            .bind(KIND_EXIT_REASON)
            .fetch_all(&mut *tx)
            .await
            .map_err(internal)?
        {
            remembered.entry(r.get("kind")).or_default().insert(r.get("normalized"), r.get("key"));
        }
        remembered
    };
    let mut mappings = ValueMappings::new(input.mappings.clone(), remembered);

    // All persons with their memberships; persons created by earlier rows of the file are added.
    let mut persons: Vec<PersonRec> = Vec::new();
    let mut index_by_id: HashMap<Uuid, usize> = HashMap::new();
    for r in sqlx::query(
        r#"select id, personnel_number, salutation, title, first_name, last_name, street, postal_code, city,
                  phone_private, phone_mobile, phone_work, email, gender, birth_date::text as birth_date,
                  joined_on::text as joined_on, status, driver_license, bank
           from masterdata.person order by id"#,
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?
    {
        let mut current: HashMap<&'static str, Option<String>> = HashMap::new();
        for (key, column) in TEXT_FIELDS {
            current.insert(key, r.get::<Option<String>, _>(column));
        }
        current.insert("gender", r.get::<Option<String>, _>("gender"));
        current.insert("birthDate", r.get::<Option<String>, _>("birth_date"));
        current.insert("joinedOn", r.get::<Option<String>, _>("joined_on"));
        let id: Uuid = r.get("id");
        index_by_id.insert(id, persons.len());
        persons.push(PersonRec {
            id,
            current,
            status: r.get("status"),
            driver_license: r.get("driver_license"),
            bank: r.get::<Option<Value>, _>("bank").unwrap_or(Value::Null),
            memberships: vec![],
            primary_departments: vec![],
        });
    }
    for r in sqlx::query(r#"select person_id, department_id, "primary", "from"::text as m_from, "to"::text as m_to from masterdata.membership"#)
        .fetch_all(&mut *tx)
        .await
        .map_err(internal)?
    {
        if let Some(&i) = index_by_id.get(&r.get::<Uuid, _>("person_id")) {
            if r.get::<bool, _>("primary") {
                persons[i].primary_departments.push(r.get("department_id"));
            }
            persons[i].memberships.push((r.get("department_id"), r.get("m_from"), r.get("m_to")));
        }
    }

    let mut results: Vec<Value> = Vec::new();

    for ImportRow { row, values } in rows {
        let get = |k: &str| values.get(k).map(String::as_str).unwrap_or("");
        let mut messages: Vec<Value> = Vec::new();
        let first_name = get("firstName");
        let last_name = get("lastName");
        let label = format!("{last_name}, {first_name}");
        macro_rules! fail {
            ($code:expr) => {{
                messages.push(plain_message($code));
                results.push(row_result(row, "error", &label, messages));
                continue;
            }};
            ($code:expr, $params:expr) => {{
                messages.push(message($code, $params));
                results.push(row_result(row, "error", &label, messages));
                continue;
            }};
        }

        if first_name.is_empty() || last_name.is_empty() {
            fail!(
                "imports.requiredValueMissing",
                json!({ "field": if first_name.is_empty() { "firstName" } else { "lastName" } })
            );
        }

        let mut dates: HashMap<&str, String> = HashMap::new();
        let mut invalid_date = false;
        for key in ["birthDate", "joinedOn", "leftOn", "licenseExpiresOn"] {
            if get(key).is_empty() {
                continue;
            }
            match parse_date(get(key)).filter(|d| is_real_date(d)) {
                Some(d) => {
                    dates.insert(key, d);
                }
                None => invalid_date = true,
            }
        }
        if invalid_date {
            fail!("imports.invalidDate");
        }
        if dates.contains_key("birthDate") && !sensitive {
            dates.remove("birthDate");
            messages.push(message("masterdata.import.sensitiveIgnored", json!({ "field": "birthDate" })));
        }

        // Payout account: sensitive like the bank data of the person file, and switched off with it (L10).
        let mut bank_values: HashMap<&str, String> = HashMap::new();
        if has_bank_values(&values) {
            if !sensitive {
                messages.push(message("masterdata.import.sensitiveIgnored", json!({ "field": "bank" })));
            } else if !disabled.contains("bank") {
                for key in BANK_KEYS {
                    bank_values.insert(key, get(key).to_string());
                }
            }
        }
        let bank_get = |k: &str| bank_values.get(k).cloned().unwrap_or_default();

        // Department: matched by place name; "Altersabt. X" means the veterans department of X.
        let mut department: Option<Dept> = None;
        if !get("department").is_empty() {
            let name = get("department");
            let parsed = parse_department_name(name);
            department = by_key.get(&parsed.key).cloned();
            if department.is_none() && create_departments {
                let parent = if parsed.dept_type == "veterans" {
                    by_key.get(&normalize_heading(&parsed.place)).map(|d| d.id)
                } else {
                    None
                };
                // Short names are unique: "Altersabt. Musterstadt" keeps its full name next to "Musterstadt".
                let short_name = if !parsed.place.is_empty()
                    && !by_key.values().any(|d| d.short_name.to_lowercase() == parsed.place.to_lowercase())
                {
                    parsed.place.clone()
                } else {
                    name.to_string()
                };
                let created = Dept {
                    id: Uuid::now_v7(),
                    name: name.to_string(),
                    short_name,
                    dept_type: parsed.dept_type.to_string(),
                };
                if !input.dry_run {
                    sqlx::query(
                        r#"insert into masterdata.department
                           (id, name, short_name, type, parent_id, special_tasks, commander_id, deputy_ids)
                           values ($1, $2, $3, $4, $5, '[]'::jsonb, null, '[]'::jsonb)"#,
                    )
                    .bind(created.id)
                    .bind(&created.name)
                    .bind(&created.short_name)
                    .bind(&created.dept_type)
                    .bind(parent)
                    .execute(&mut *tx)
                    .await
                    .map_err(internal)?;
                    history::record_created(&mut *tx, &actor, DEPARTMENT_TABLE, created.id, None, DEPARTMENT_RENAMES)
                        .await
                        .map_err(internal)?;
                }
                messages.push(message("masterdata.import.departmentCreated", json!({ "name": created.name })));
                by_key.insert(parsed.key.clone(), created.clone());
                department = Some(created);
            }
            if department.is_none() {
                fail!("masterdata.import.unknownDepartment", json!({ "name": name }));
            }
        }

        let matches: Vec<usize> = if !get("personnelNumber").is_empty() {
            (0..persons.len()).filter(|&i| persons[i].current["personnelNumber"].as_deref() == Some(get("personnelNumber"))).collect()
        } else {
            let birth = dates.get("birthDate");
            (0..persons.len())
                .filter(|&i| {
                    let p = &persons[i];
                    p.text("firstName").to_lowercase() == first_name.to_lowercase()
                        && p.text("lastName").to_lowercase() == last_name.to_lowercase()
                        && match (birth, p.current["birthDate"].as_ref()) {
                            (Some(b), Some(pb)) => b == pb,
                            _ => true,
                        }
                })
                .collect()
        };
        if matches.len() > 1 {
            fail!("masterdata.import.ambiguous");
        }

        // A further department of a person (e.g. the youth fire brigade before the move to the operational department):
        // only a membership is added; the data of the person stay as the main row left them. The same happens for a
        // main row whose unique match (personnel number, or name with no conflicting birth date) has no primary
        // membership in the row's department, e.g. because the other archive carried a different or missing birth date.
        let unknown_department = matches.len() == 1
            && department.as_ref().is_some_and(|d| !persons[matches[0]].primary_departments.contains(&d.id));
        if get("additionalMembership") == "ja" || unknown_department {
            let Some(department) = department else {
                fail!("masterdata.import.departmentRequired");
            };
            let Some(&i) = matches.first() else {
                fail!("masterdata.import.unknownPerson", json!({ "name": label }));
            };
            if !can_in(&input.user, WRITE, &department.id.to_string())
                || !can_for_departments(&input.user, WRITE, &persons[i].departments_of(&today))
            {
                fail!("auth.forbidden");
            }
            if !update_existing {
                results.push(row_result(row, "unchanged", &label, messages));
                continue;
            }
            // The data give the entry; without it no membership is made up.
            let Some(from) = dates.get("joinedOn").cloned() else {
                messages.push(message("masterdata.import.membershipNoStart", json!({ "name": department.name })));
                results.push(row_result(row, "unchanged", &label, messages));
                continue;
            };
            let to = dates.get("leftOn").cloned();
            if to.as_deref().is_some_and(|t| t < from.as_str()) {
                messages.push(message("masterdata.import.membershipPeriodInvalid", json!({ "name": department.name })));
                results.push(row_result(row, "unchanged", &label, messages));
                continue;
            }
            let outcome = add_membership(&mut *tx, &actor, &mut persons[i], department.id, &from, to.as_deref(), input.dry_run)
                .await?;
            let action = match outcome {
                MembershipOutcome::Added => {
                    messages.push(message("masterdata.import.membershipAdded", json!({ "name": department.name })));
                    "update"
                }
                MembershipOutcome::EndSet => {
                    messages.push(message("masterdata.import.membershipEndSet", json!({ "name": department.name })));
                    "update"
                }
                MembershipOutcome::Unchanged => "unchanged",
            };
            results.push(row_result(row, action, &label, messages));
            continue;
        }

        // Fields taken over; switched-off fields of the person file are not imported (L10), also not from MP-Feuer.
        let mut fields: Vec<(&'static str, String)> = Vec::new();
        for (key, _) in TEXT_FIELDS {
            if !get(key).is_empty() && !disabled.contains(key) {
                fields.push((key, get(key).to_string()));
            }
        }
        for key in ["birthDate", "joinedOn"] {
            if let Some(d) = dates.get(key) {
                fields.push((key, d.clone()));
            }
        }
        let left_on = dates.get("leftOn").cloned();
        let license = imported_license(get("licenseClasses"), dates.get("licenseExpiresOn").map(String::as_str));
        // Leaving is only taken over for new persons; an existing member leaves through the exit dialog.
        let left = left_on.as_deref().is_some_and(|l| l <= today.as_str());

        let exit_text = normalize_heading(get("exitReason"));
        let exit_reason: Option<String> = if exit_text.is_empty() {
            None
        } else if exit_reasons.contains(&exit_text) {
            Some(exit_text.clone())
        } else {
            let lower = get("exitReason").to_lowercase();
            EXIT_REASONS
                .iter()
                .find(|(words, key)| words.iter().any(|w| lower.contains(w)) && exit_reasons.contains(*key))
                .map(|(_, key)| key.to_string())
                .or_else(|| mappings.mapped(KIND_EXIT_REASON, get("exitReason")))
        };
        let gender = gender_of(&normalize_heading(get("gender")))
            .or_else(|| salutation_gender(&normalize_heading(get("salutation"))));
        if let Some(g) = gender {
            if !disabled.contains("gender") {
                fields.push(("gender", g.to_string()));
            }
        }
        let status = if get("status").is_empty() { None } else { status_of(&normalize_heading(get("status"))) };
        if !get("status").is_empty() && status.is_none() {
            messages.push(message("masterdata.import.unknownStatus", json!({ "value": get("status") })));
        }

        if let Some(&i) = matches.first() {
            if !can_for_departments(&input.user, WRITE, &persons[i].departments_of(&today)) {
                fail!("auth.forbidden");
            }
            if !update_existing {
                results.push(row_result(row, "unchanged", &label, messages));
                continue;
            }
            let mut changes: Vec<(&'static str, Val)> = Vec::new();
            for (key, value) in &fields {
                if persons[i].current.get(key).and_then(|v| v.as_deref()) != Some(value.as_str()) {
                    changes.push((column_of(key), val_of(key, value)));
                }
            }
            // Payout account: only the given values change, an IBAN replaces a business partner account and vice versa.
            let mut new_bank: Option<Value> = None;
            match merged_bank(&persons[i].bank, &bank_get) {
                Err(code) => fail!(code),
                Ok(Some(next)) => {
                    let stored = |key: &str| persons[i].bank.get(key).and_then(Value::as_str).unwrap_or("").to_string();
                    let unchanged = BANK_KEYS.iter().all(|k| next.get(*k).and_then(Value::as_str).unwrap_or("") == stored(k));
                    if !unchanged {
                        messages.push(plain_message(bank_message(&next)));
                        changes.push(("bank", Val::Json(next.clone())));
                        new_bank = Some(next);
                    }
                }
                Ok(None) => {}
            }
            // Classes come in only for persons without any: recorded checks are not overwritten by a file.
            let current = read_license(&persons[i].driver_license);
            let mut new_license: Option<Value> = None;
            if let Some(l) = &license {
                if current.classes.is_empty() {
                    let merged = License {
                        classes: l.classes.clone(),
                        document_expires_on: l.document_expires_on.clone().or(current.document_expires_on.clone()),
                        expiry_to_verify: l.expiry_to_verify,
                        ..current
                    };
                    let json = merged.to_json();
                    changes.push(("driver_license", Val::Json(json.clone())));
                    new_license = Some(json);
                }
            }
            if let Some(l) = left_on.as_deref().filter(|_| left && persons[i].status != "left") {
                messages.push(message("masterdata.import.leftIgnored", json!({ "date": l })));
            }
            if let Some(d) = &department {
                if !persons[i].active_in(d.id, &today) {
                    messages.push(message("masterdata.import.departmentDiffers", json!({ "name": d.name })));
                }
            }
            if changes.is_empty() {
                results.push(row_result(row, "unchanged", &label, messages));
                continue;
            }
            if !input.dry_run {
                let before = history::load_fields(&mut *tx, PERSON_TABLE, persons[i].id, &[], &[])
                    .await
                    .map_err(internal)?
                    .unwrap_or_default();
                let sets: Vec<String> = changes
                    .iter()
                    .enumerate()
                    .map(|(n, (column, val))| format!("\"{column}\" = {}", placeholder(n + 2, val)))
                    .collect();
                let sql = format!("update masterdata.person set {}, version = version + 1 where id = $1", sets.join(", "));
                bind_all(sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(persons[i].id), &changes)
                    .execute(&mut *tx)
                    .await
                    .map_err(internal)?;
                history::record_updated(&mut *tx, &actor, PERSON_TABLE, persons[i].id, None, &before, &[])
                    .await
                    .map_err(internal)?;
            }
            for (key, value) in fields {
                persons[i].current.insert(key, Some(value));
            }
            if let Some(json) = new_license {
                persons[i].driver_license = json;
            }
            if let Some(next) = new_bank {
                persons[i].bank = next;
            }
            results.push(row_result(row, "update", &label, messages));
            continue;
        }

        let Some(department) = department else {
            fail!("masterdata.import.departmentRequired");
        };
        if !can_in(&input.user, WRITE, &department.id.to_string()) {
            fail!("auth.forbidden");
        }

        // Imported persons are existing members unless the file says otherwise.
        let final_status: String = if left {
            "left".into()
        } else if let Some(s) = status {
            s.into()
        } else {
            match department.dept_type.as_str() {
                "veterans" => "veterans",
                "youth" => "youth",
                _ => "active",
            }
            .into()
        };
        let from = dates
            .get("joinedOn")
            .cloned()
            .unwrap_or_else(|| if left { left_on.clone().unwrap_or_default() } else { today.clone() });
        if left && !get("exitReason").is_empty() && exit_reason.is_none() {
            messages.push(message(
                "masterdata.import.unknownExitReason",
                json!({ "kind": KIND_EXIT_REASON, "value": get("exitReason") }),
            ));
            mappings.unmatch(KIND_EXIT_REASON, get("exitReason"));
        }
        let probation_ends_on = if final_status == "probation" { probation_end(&from, probation_months) } else { None };
        let left_value = if left { left_on.clone() } else { None };
        let exit_value = if left { exit_reason.clone() } else { None };
        let license_json = license.clone().unwrap_or_else(License::empty).to_json();
        let to = match (left, left_on.as_deref()) {
            (true, Some(l)) => Some(if l < from.as_str() { from.clone() } else { l.to_string() }),
            _ => None,
        };

        let new_bank = match merged_bank(&Value::Null, &bank_get) {
            Err(code) => fail!(code),
            Ok(bank) => bank,
        };
        if let Some(bank) = &new_bank {
            messages.push(plain_message(bank_message(bank)));
        }

        let id = Uuid::now_v7();
        if !input.dry_run {
            let mut columns: Vec<(&'static str, Val)> = fields.iter().map(|(k, v)| (column_of(k), val_of(k, v))).collect();
            if let Some(bank) = &new_bank {
                columns.push(("bank", Val::Json(bank.clone())));
            }
            columns.push(("status", Val::Text(final_status.clone())));
            columns.push(("driver_license", Val::Json(license_json.clone())));
            if let Some(p) = &probation_ends_on {
                columns.push(("probation_ends_on", Val::Date(p.clone())));
            }
            if let Some(l) = &left_value {
                columns.push(("left_on", Val::Date(l.clone())));
            }
            if let Some(e) = &exit_value {
                columns.push(("exit_reason", Val::Text(e.clone())));
            }
            let names: Vec<String> = columns.iter().map(|(c, _)| format!("\"{c}\"")).collect();
            let params: Vec<String> = columns.iter().enumerate().map(|(n, (_, v))| placeholder(n + 2, v)).collect();
            let sql = format!("insert into masterdata.person (id, {}) values ($1, {})", names.join(", "), params.join(", "));
            bind_all(sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id), &columns).execute(&mut *tx).await.map_err(internal)?;
            history::record_created_skipping(&mut *tx, &actor, PERSON_TABLE, id, None, &[], PERSON_CREATE_SKIP)
                .await
                .map_err(internal)?;
            let membership_id = Uuid::now_v7();
            sqlx::query(
                r#"insert into masterdata.membership (id, person_id, department_id, "from", "to", "primary")
                   values ($1, $2, $3, $4::date, $5::date, true)"#,
            )
            .bind(membership_id)
            .bind(id)
            .bind(department.id)
            .bind(&from)
            .bind(&to)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            history::record_created(
                &mut *tx,
                &actor,
                MEMBERSHIP_TABLE,
                membership_id,
                Some(HistoryParent::new(PERSON_TABLE, id)),
                MEMBERSHIP_RENAMES,
            )
            .await
            .map_err(internal)?;
        }

        let mut current: HashMap<&'static str, Option<String>> = HashMap::new();
        for (key, value) in &fields {
            current.insert(key, Some(value.clone()));
        }
        for key in ["personnelNumber", "birthDate", "joinedOn"] {
            current.entry(key).or_insert(None);
        }
        for (key, _) in TEXT_FIELDS.iter().filter(|(k, _)| *k != "personnelNumber") {
            current.entry(key).or_insert_with(|| Some(String::new()));
        }
        current.entry("gender").or_insert_with(|| Some("unspecified".to_string()));
        index_by_id.insert(id, persons.len());
        persons.push(PersonRec {
            id,
            current,
            status: final_status,
            driver_license: license_json,
            bank: new_bank.clone().unwrap_or(Value::Null),
            memberships: vec![(department.id, from, to)],
            primary_departments: vec![department.id],
        });
        results.push(row_result(row, "create", &label, messages));
    }

    tx.commit().await.map_err(internal)?;
    let mut result = ImportRunResult::from_row_actions(input.dry_run, results);
    let (unmatched, used) = mappings.into_unmatched_and_used();
    result.unmatched = unmatched;
    result.used = used;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_department_names() {
        let p = parse_department_name("Abt. Musterstadt");
        assert_eq!(p, ParsedDepartment { key: "musterstadt".into(), dept_type: "operational", place: "Musterstadt".into() });
        let p = parse_department_name("Altersabt. Musterstadt");
        assert_eq!(p, ParsedDepartment { key: "veterans:musterstadt".into(), dept_type: "veterans", place: "Musterstadt".into() });
        assert_eq!(parse_department_name("Alters Abteilung Nord").key, "veterans:nord");
        assert_eq!(parse_department_name("Sonderdienste").dept_type, "special-service");
        assert_eq!(parse_department_name("Führungsgruppe").dept_type, "command");
        assert_eq!(parse_department_name("Jugendfeuerwehr Nord").dept_type, "youth");
        assert_eq!(parse_department_name("Abteilung Süd").key, "sued");
        assert_eq!(parse_department_name("Musterstadt").place, "Musterstadt");
        assert_eq!(department_key("Altersabt. Musterstadt", "veterans"), "veterans:musterstadt");
    }

    #[test]
    fn probation_ends_the_day_before_the_anniversary() {
        assert_eq!(probation_end("2026-03-15", 12).as_deref(), Some("2027-03-14"));
        assert_eq!(probation_end("2026-01-01", 12).as_deref(), Some("2026-12-31"));
        assert_eq!(probation_end("2026-08-31", 6).as_deref(), Some("2027-02-27"));
        assert_eq!(probation_end("2028-02-29", 12).as_deref(), Some("2029-02-27"));
        assert_eq!(probation_end("2026-11-30", 3).as_deref(), Some("2027-02-27"));
    }

    #[test]
    fn imports_licenses_like_old_data() {
        let l = imported_license("b, BE; c1/C", Some("2030-01-01")).unwrap();
        assert_eq!(
            l.classes,
            vec![
                ("B".to_string(), None),
                ("BE".to_string(), None),
                ("C1".to_string(), Some("2030-01-01".to_string())),
                ("C".to_string(), Some("2030-01-01".to_string())),
            ]
        );
        assert!(l.expiry_to_verify);
        assert_eq!(l.document_expires_on, None);
        let only_b = imported_license("B", Some("2030-01-01")).unwrap();
        assert_eq!(only_b.document_expires_on.as_deref(), Some("2030-01-01"));
        assert!(!only_b.expiry_to_verify);
        assert!(imported_license(" ,; ", None).is_none());
        // Too long class names are a broken value: no classes.
        assert_eq!(imported_license("Klasse-Sieben", None).unwrap().classes, vec![]);
    }

    #[test]
    fn reads_stored_licenses() {
        let stored = json!({ "classes": [{ "class": "b", "expiresOn": null }], "expiryToVerify": true });
        let l = read_license(&stored);
        assert_eq!(l.classes, vec![("B".to_string(), None)]);
        assert!(l.expiry_to_verify);
        assert_eq!(read_license(&json!(null)), License::empty());
        let old = read_license(&json!({ "classes": ["C"], "expiresOn": "2030-05-05", "lastCheckedOn": "2026-01-01" }));
        assert_eq!(old.classes, vec![("C".to_string(), Some("2030-05-05".to_string()))]);
        assert_eq!(old.last_check_method.as_deref(), Some("legacy"));
        assert_eq!(old.legacy_checked_on.as_deref(), Some("2026-01-01"));
    }

    #[test]
    fn merges_payout_accounts() {
        let none = Value::Null;
        let args = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(key, _)| *key == k).map(|(_, v)| v.to_string()).unwrap_or_default()
        };
        // A bank account: spaces and case do not matter, the check digits do.
        let iban = merged_bank(&none, &args(&[("iban", "de02 1203 0000 0000 2020 51"), ("accountHolder", "Erika Mustermann")])).unwrap().unwrap();
        assert_eq!(iban["iban"], "DE02120300000000202051");
        assert_eq!(iban["accountHolder"], "Erika Mustermann");
        assert_eq!(merged_bank(&none, &args(&[("iban", "DE02120300000000202052")])), Err("masterdata.import.invalidIban"));
        // A business partner account replaces the bank account, the holder stays.
        let partner = merged_bank(&iban, &args(&[("businessPartner", "1000000001"), ("contractAccount", "2000000001")])).unwrap().unwrap();
        assert_eq!(partner, json!({ "iban": "", "accountHolder": "Erika Mustermann", "businessPartner": "1000000001", "contractAccount": "2000000001" }));
        assert_eq!(bank_message(&partner), "masterdata.import.bankSetPartner");
        // A contract account alone needs the stored business partner.
        assert_eq!(merged_bank(&none, &args(&[("contractAccount", "2000000001")])), Err("masterdata.import.contractAccountNeedsPartner"));
        assert_eq!(merged_bank(&partner, &args(&[("contractAccount", "3")])).unwrap().unwrap()["contractAccount"], "3");
        assert_eq!(merged_bank(&none, &args(&[("businessPartner", "a b")])), Err("masterdata.import.invalidAccountNumber"));
        assert_eq!(merged_bank(&none, &args(&[("iban", "DE02120300000000202051"), ("businessPartner", "1")])), Err("masterdata.import.payoutAccountExclusive"));
        assert_eq!(merged_bank(&none, &args(&[])), Ok(None));
    }

    #[test]
    fn maps_values() {
        assert_eq!(gender_of("maennlich"), Some("male"));
        assert_eq!(gender_of("x"), None);
        assert_eq!(status_of("altersabteilung"), Some("veterans"));
        assert_eq!(salutation_gender("frau"), Some("female"));
    }
}
