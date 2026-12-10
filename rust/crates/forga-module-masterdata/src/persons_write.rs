//! Person writes (Nest `PersonsController`): create, change the master data, replace the memberships.
//!
//! - `POST /api/masterdata/persons` (`masterdata.persons.write` in every department of the memberships),
//! - `PUT  /api/masterdata/persons/{id}` (optimistic lock through `version`),
//! - `PUT  /api/masterdata/persons/{id}/memberships`.
//!
//! Sensitive fields (`birthDate`, `birthPlace`, `employer`, `bank`, `notes`) are only stored with
//! `masterdata.persons.sensitive` for the person; fields switched off in `masterdata.personFields` are never stored.
//! Persons are never deleted (Nest has no `DELETE`): a person leaves via `POST …/leave`.

use std::collections::HashSet;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use axum_extra::extract::CookieJar;
use chrono::{Datelike, Duration, NaiveDate};
use forga_core::access::{assert_version, forbidden};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{
    created_changes, load_fields, record_created, record_deleted, record_history, record_updated, Fields,
    HistoryActor, HistoryEntry, HistoryParent, CREATED,
};
use forga_core::validate::berlin_today;
use serde_json::{json, Map, Value};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::common::{
    bad_request, conflict, membership_rules, not_found, step_up_required, MembershipRules, Scope, PERSONS_READ,
    PERSONS_SENSITIVE, PERSONS_WRITE,
};
use crate::form::{is_email, open, open_at, Form};

const PERSON_TABLE: &str = "masterdata.person";
const MEMBERSHIP_TABLE: &str = "masterdata.membership";
const MEMBERSHIP_RENAMES: &[(&str, &str)] = &[("personId", "person"), ("departmentId", "department")];
/// Columns Nest leaves out of the `created` entry of a person (never set on creation).
const PERSON_CREATE_SKIP: &[&str] = &["anonymizedAt", "fileAnonymizedAt", "probationDecidedOn", "admittedOn"];
const GENDERS: &[&str] = &["female", "male", "diverse", "unspecified"];
const EMPLOYMENTS: &[&str] = &[
    "volunteer",
    "career-higher",
    "career-elevated",
    "career-intermediate",
    "fire-service-employee",
    "administration-employee",
];
const CREATE_STATUSES: &[&str] = &["probation", "active", "passive", "youth", "veterans"];
/// Optional fields a brigade may switch off (`OPTIONAL_PERSON_FIELDS`).
const OPTIONAL_FIELDS: &[&str] = &[
    "salutation",
    "title",
    "nickname",
    "birthPlace",
    "gender",
    "phonePrivate",
    "phoneWork",
    "employer",
    "bank",
    "notes",
];

// ---------------------------------------------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------------------------------------------

pub(crate) fn day(value: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()
}

pub(crate) fn opt_day(value: &Option<String>) -> Option<NaiveDate> {
    value.as_deref().and_then(day)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    (NaiveDate::from_ymd_opt(ny, nm, 1).unwrap() - NaiveDate::from_ymd_opt(year, month, 1).unwrap()).num_days() as u32
}

/// End of a probation of `months` starting on `date` (`probationEnd`): the day before the anniversary, the
/// anniversary clamped to the end of the month.
pub fn probation_end(date: &str, months: i32) -> Option<String> {
    let start = day(date)?;
    let total = start.year() * 12 + (start.month0() as i32) + months;
    let (year, month) = (total.div_euclid(12), (total.rem_euclid(12) + 1) as u32);
    let clamped = start.day().min(days_in_month(year, month));
    let anniversary = NaiveDate::from_ymd_opt(year, month, clamped)?;
    Some((anniversary - Duration::days(1)).format("%Y-%m-%d").to_string())
}

/// Nest `addMonths`: calendar months, day clamped to the end of the month.
pub(crate) fn add_months(date: &str, months: i32) -> Option<String> {
    let start = day(date)?;
    let total = start.year() * 12 + (start.month0() as i32) + months;
    let (year, month) = (total.div_euclid(12), (total.rem_euclid(12) + 1) as u32);
    let clamped = start.day().min(days_in_month(year, month));
    Some(NaiveDate::from_ymd_opt(year, month, clamped)?.format("%Y-%m-%d").to_string())
}

pub(crate) fn add_days(date: &str, days: i64) -> Option<String> {
    let start = day(date)?;
    Some((start + Duration::days(days)).format("%Y-%m-%d").to_string())
}

pub(crate) fn append_note(notes: &str, line: &str) -> String {
    if notes.is_empty() {
        line.to_string()
    } else {
        format!("{notes}\n{line}")
    }
}

/// Full years between birth date and reference date (`ageOn`).
pub(crate) fn age_on(birth: &str, date: &str) -> i32 {
    let (Some(b), Some(d)) = (day(birth), day(date)) else {
        return i32::MAX;
    };
    d.year() - b.year() - i32::from((d.month(), d.day()) < (b.month(), b.day()))
}

/// Refuses dates before the birth; unknown birth dates pass.
pub(crate) fn assert_not_before_birth(birth: Option<&str>, dates: &[Option<&str>]) -> ApiResult<()> {
    if let Some(birth) = birth {
        if dates.iter().flatten().any(|d| *d < birth) {
            return Err(bad_request("masterdata.dateBeforeBirth", json!({})));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------------------------------------------

fn iban_of(f: &mut Form, key: &str, default: Option<&str>) -> String {
    let raw = f.string(key, default, false);
    let iban: String = raw.split_whitespace().collect::<String>().to_uppercase();
    if !iban.is_empty() && !is_valid_iban(&iban) {
        f.fail(key, "custom", "Invalid IBAN");
    }
    iban
}

/// Business partner number or contract account of the alternative payout account: starts with a letter or digit,
/// then letters, digits, `-` and `/`, up to 20 characters; empty = none.
pub(crate) fn account_ref_of(f: &mut Form, key: &str) -> String {
    let value = f.string(key, Some(""), false);
    let mut chars = value.chars();
    let starts_well = chars.next().is_none_or(|c| c.is_ascii_alphanumeric());
    if value.chars().count() > 20 || !starts_well || !value.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '/') {
        f.fail(key, "custom", "Invalid account number");
    }
    value
}

/// The bank data of a person: an IBAN (bank account) or a business partner account, not both.
pub(crate) fn bank_of(b: &mut Form, iban_default: Option<&str>) -> Value {
    let iban = iban_of(b, "iban", iban_default);
    let account_holder = b.string("accountHolder", Some(""), false);
    let business_partner = account_ref_of(b, "businessPartner");
    let contract_account = account_ref_of(b, "contractAccount");
    if !iban.is_empty() && (!business_partner.is_empty() || !contract_account.is_empty()) {
        b.fail("businessPartner", "custom", "Either a bank account or a business partner account");
    }
    // The contract account only goes along with a business partner.
    if business_partner.is_empty() && !contract_account.is_empty() {
        b.fail("businessPartner", "custom", "A contract account needs a business partner");
    }
    json!({
        "iban": iban,
        "accountHolder": account_holder,
        "businessPartner": business_partner,
        "contractAccount": contract_account,
    })
}

/// Format and check digits of an IBAN (ISO 13616, mod 97).
pub(crate) fn is_valid_iban(iban: &str) -> bool {
    let b = iban.as_bytes();
    if b.len() < 15 || b.len() > 34 {
        return false;
    }
    if !(b[0].is_ascii_uppercase() && b[1].is_ascii_uppercase() && b[2].is_ascii_digit() && b[3].is_ascii_digit()) {
        return false;
    }
    if !b[4..].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) {
        return false;
    }
    let mut rest: u32 = 0;
    for c in iban[4..].chars().chain(iban[..4].chars()) {
        let digits = if c.is_ascii_digit() { c.to_string() } else { (c as u32 - 55).to_string() };
        for d in digits.chars() {
            rest = (rest * 10 + d.to_digit(10).unwrap()) % 97;
        }
    }
    rest == 1
}

struct PersonIn {
    version: Option<i32>,
    personnel_number: Option<String>,
    salutation: String,
    title: String,
    first_name: String,
    last_name: String,
    nickname: String,
    street: String,
    postal_code: String,
    city: String,
    phone_private: String,
    phone_mobile: String,
    phone_work: String,
    email: String,
    gender: String,
    employment: String,
    joined_on: Option<String>,
    musician: bool,
    notes: String,
    /// `None` = not sent, `Some(None)` = `null`.
    birth_date: Option<Option<String>>,
    birth_place: Option<String>,
    employer: Option<Value>,
    bank: Option<Value>,
}

fn parse_person_fields(f: &mut Form) -> PersonIn {
    let version = match f.raw("version") {
        None | Some(Value::Null) => None,
        _ => Some(f.int("version", 0, i32::MIN as i64, i32::MAX as i64)),
    };
    let personnel_number = f.opt_string("personnelNumber").filter(|n| !n.is_empty());
    let salutation = f.string("salutation", Some(""), false);
    let title = f.string("title", Some(""), false);
    let first_name = f.string("firstName", None, true);
    let last_name = f.string("lastName", None, true);
    let nickname = f.string("nickname", Some(""), false);
    let street = f.string("street", Some(""), false);
    let postal_code = f.string("postalCode", Some(""), false);
    let city = f.string("city", Some(""), false);
    let phone_private = f.string("phonePrivate", Some(""), false);
    let phone_mobile = f.string("phoneMobile", Some(""), false);
    let phone_work = f.string("phoneWork", Some(""), false);
    let email = match f.raw("email") {
        None => String::new(),
        Some(Value::String(s)) if s.is_empty() || is_email(s) => s.clone(),
        Some(Value::String(_)) => {
            f.fail("email", "invalid_format", "Invalid email address");
            String::new()
        }
        Some(_) => {
            f.fail("email", "invalid_type", "Invalid input: expected string");
            String::new()
        }
    };
    let gender = f.choice("gender", GENDERS, Some("unspecified"));
    let employment = f.choice("employment", EMPLOYMENTS, Some("volunteer"));
    let joined_on = f.opt_date("joinedOn");
    let musician = f.boolean("musician", false);
    let notes = f.text("notes", "");
    let birth_date = match f.raw("birthDate") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(_) => Some(f.date("birthDate")),
    };
    let birth_place = match f.raw("birthPlace") {
        None => None,
        Some(_) => Some(f.string("birthPlace", None, false)),
    };
    let employer = f.child("employer").map(|mut e| {
        let value = json!({
            "name": e.string("name", Some(""), false),
            "street": e.string("street", Some(""), false),
            "postalCode": e.string("postalCode", Some(""), false),
            "city": e.string("city", Some(""), false),
            "phone": e.string("phone", Some(""), false),
            "contact": e.string("contact", Some(""), false),
            "iban": iban_of(&mut e, "iban", Some("")),
            "lossOfEarningsAssignedFrom": e.opt_date("lossOfEarningsAssignedFrom"),
        });
        f.absorb(e);
        value
    });
    let bank = f.child("bank").map(|mut b| {
        let value = bank_of(&mut b, None);
        f.absorb(b);
        value
    });
    PersonIn {
        version,
        personnel_number,
        salutation,
        title,
        first_name,
        last_name,
        nickname,
        street,
        postal_code,
        city,
        phone_private,
        phone_mobile,
        phone_work,
        email,
        gender,
        employment,
        joined_on,
        musician,
        notes,
        birth_date,
        birth_place,
        employer,
        bank,
    }
}

#[derive(Clone, Debug)]
struct MembershipIn {
    department_id: Uuid,
    from: String,
    to: Option<String>,
    primary: bool,
}

fn parse_memberships(f: &mut Form, key: &str, at_least_one: bool) -> Vec<MembershipIn> {
    let Some(value) = f.raw(key) else {
        f.fail(key, "invalid_type", "Invalid input: expected array, received undefined");
        return vec![];
    };
    let Some(items) = value.as_array() else {
        f.fail(key, "invalid_type", "Invalid input: expected array");
        return vec![];
    };
    if at_least_one && items.is_empty() {
        f.fail(key, "too_small", "Too small: expected array to have >=1 items");
    }
    items_to_memberships(f, key, items)
}

fn items_to_memberships(f: &mut Form, key: &str, items: &[Value]) -> Vec<MembershipIn> {
    let mut out = vec![];
    for (index, item) in items.iter().enumerate() {
        let prefix = if key.is_empty() { index.to_string() } else { format!("{key}.{index}") };
        match open_at(item, &prefix) {
            Ok(mut m) => {
                let department_id = m.uuid("departmentId");
                let from = m.date("from");
                let to = m.opt_date("to");
                let primary = m.boolean("primary", false);
                if let (Some(department_id), Some(from)) = (department_id, from) {
                    out.push(MembershipIn { department_id, from, to, primary });
                }
                f.absorb(m);
            }
            Err(_) => f.fail(&prefix, "invalid_type", "Invalid input: expected object"),
        }
    }
    out
}

/// The fields to store: sensitive ones only with the permission, switched-off ones never.
#[derive(Default)]
struct Master {
    salutation: Option<String>,
    title: Option<String>,
    nickname: Option<String>,
    phone_private: Option<String>,
    phone_work: Option<String>,
    gender: Option<String>,
    notes: Option<String>,
    birth_date: Option<Option<String>>,
    birth_place: Option<String>,
    employer: Option<Value>,
    bank: Option<Value>,
}

pub(crate) async fn disabled_fields(auth: &AuthState) -> ApiResult<HashSet<String>> {
    let value: Option<Value> =
        sqlx::query_scalar(r#"select value from core.setting where section = 'masterdata.personFields'"#)
            .fetch_optional(&auth.db.pool)
            .await?;
    Ok(value
        .as_ref()
        .and_then(|v| v.get("disabled"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).filter(|f| OPTIONAL_FIELDS.contains(&f.as_str())).collect())
        .unwrap_or_default())
}

/// Nest `masterFields` / `allowedFields`: sensitive fields need `masterdata.persons.sensitive` for the person; if
/// the permission only waits for the step-up, sending them is refused (`auth.stepUpRequired`).
async fn master_fields(
    auth: &AuthState,
    scope: &Scope<'_>,
    user: &AuthedUser,
    input: &PersonIn,
    existing: Option<&PersonState>,
) -> ApiResult<Master> {
    let disabled = disabled_fields(auth).await?;
    let (sensitive, step_up) = match existing {
        Some(person) => {
            let sensitive = can_person(scope, PERSONS_SENSITIVE, person);
            let step_up = !sensitive && auth.step_up_blocks(user, PERSONS_SENSITIVE).await?;
            (sensitive, step_up)
        }
        None => {
            let sensitive = scope.grant(PERSONS_SENSITIVE).is_some();
            let step_up = !sensitive && auth.step_up_blocks(user, PERSONS_SENSITIVE).await?;
            (sensitive, step_up)
        }
    };
    let sent = matches!(&input.birth_date, Some(Some(d)) if !d.is_empty())
        || input.birth_place.as_deref().is_some_and(|v| !v.is_empty())
        || input.employer.is_some()
        || input.bank.is_some()
        || !input.notes.is_empty();
    if !sensitive && step_up && sent {
        return Err(step_up_required(user));
    }
    let keep = |field: &str| !disabled.contains(field);
    let mut master = Master {
        salutation: keep("salutation").then(|| input.salutation.clone()),
        title: keep("title").then(|| input.title.clone()),
        nickname: keep("nickname").then(|| input.nickname.clone()),
        phone_private: keep("phonePrivate").then(|| input.phone_private.clone()),
        phone_work: keep("phoneWork").then(|| input.phone_work.clone()),
        gender: keep("gender").then(|| input.gender.clone()),
        ..Master::default()
    };
    if !sensitive {
        return Ok(master);
    }
    if let Some(Some(birth)) = &input.birth_date {
        if birth.as_str() > berlin_today().as_str() {
            return Err(bad_request("masterdata.birthDateInFuture", json!({})));
        }
    }
    master.notes = keep("notes").then(|| input.notes.clone());
    master.birth_date = input.birth_date.clone();
    master.birth_place = input.birth_place.clone().filter(|_| keep("birthPlace"));
    master.employer = input.employer.clone().filter(|_| keep("employer"));
    master.bank = input.bank.clone().filter(|_| keep("bank"));
    Ok(master)
}

// ---------------------------------------------------------------------------------------------------------------
// Loaded person
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct MembershipRow {
    pub department_id: Uuid,
    pub from: String,
    pub to: Option<String>,
    pub primary: bool,
}

pub(crate) struct PersonState {
    pub status: String,
    pub birth_date: Option<String>,
    pub joined_on: Option<String>,
    pub version: i32,
    pub memberships: Vec<MembershipRow>,
}

async fn load_memberships(conn: &mut PgConnection, person: Uuid) -> ApiResult<Vec<MembershipRow>> {
    let rows = sqlx::query(
        r#"select department_id, "from"::text as "from", "to"::text as "to", "primary"
           from masterdata.membership where person_id = $1 order by "from""#,
    )
    .bind(person)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .iter()
        .map(|r| MembershipRow {
            department_id: r.get("department_id"),
            from: r.get("from"),
            to: r.get("to"),
            primary: r.get("primary"),
        })
        .collect())
}

async fn load_state(conn: &mut PgConnection, id: Uuid) -> ApiResult<Option<PersonState>> {
    let row = sqlx::query(
        r#"select status, birth_date::text as birth_date, joined_on::text as joined_on, version
           from masterdata.person where id = $1 for update"#,
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(PersonState {
        status: row.get("status"),
        birth_date: row.get("birth_date"),
        joined_on: row.get("joined_on"),
        version: row.get("version"),
        memberships: load_memberships(conn, id).await?,
    }))
}

fn is_current(m: &MembershipRow, date: &str) -> bool {
    m.from.as_str() <= date && m.to.as_deref().map_or(true, |to| to >= date)
}

/// Departments a person belongs to for access checks: current memberships, or all former ones once the person left.
pub(crate) fn departments_of(person: &PersonState) -> Vec<String> {
    let today = berlin_today();
    let current: Vec<&MembershipRow> = person.memberships.iter().filter(|m| is_current(m, &today)).collect();
    let selected: Vec<&MembershipRow> = if !current.is_empty() || person.status != "left" {
        current
    } else {
        person.memberships.iter().collect()
    };
    let mut ids: Vec<String> = selected.iter().map(|m| m.department_id.to_string()).collect();
    ids.sort();
    ids.dedup();
    ids
}

/// Primary department on the date (or the first current one).
pub(crate) fn primary_department(person: &PersonState) -> Option<Uuid> {
    let today = berlin_today();
    let current: Vec<&MembershipRow> = person.memberships.iter().filter(|m| is_current(m, &today)).collect();
    current.iter().find(|m| m.primary).or(current.first()).map(|m| m.department_id)
}

pub(crate) fn can_person(scope: &Scope<'_>, permission: &str, person: &PersonState) -> bool {
    if scope.is_brigade(permission) {
        return true;
    }
    departments_of(person).iter().any(|d| scope.can_in(permission, d))
}

/// The error for a missing permission on the person: `auth.stepUpRequired` if the step-up would give it.
pub(crate) async fn denied(auth: &AuthState, user: &AuthedUser, permission: &str) -> ForgaError {
    match auth.step_up_blocks(user, permission).await {
        Ok(true) => step_up_required(user),
        _ => forbidden(permission),
    }
}

/// A person whose processing is restricted is readable (and correctable) only with `privacy.manage`.
pub(crate) async fn assert_readable(auth: &AuthState, user: &AuthedUser, person: Uuid) -> ApiResult<()> {
    let restricted = forga_core::privacy::is_restricted(&auth.db.pool, &person.to_string()).await?;
    if !restricted || AuthState::can(user, "privacy.manage") {
        return Ok(());
    }
    if auth.step_up_blocks(user, "privacy.manage").await? {
        return Err(step_up_required(user));
    }
    Err(ForgaError::new(StatusCode::FORBIDDEN, "privacy.processingRestricted"))
}

/// Loads a person (locked for the transaction) and checks the permission (Nest `PersonsService.load`).
pub(crate) async fn load_person(
    auth: &AuthState,
    scope: &Scope<'_>,
    user: &AuthedUser,
    conn: &mut PgConnection,
    id: Uuid,
    permission: &str,
) -> ApiResult<PersonState> {
    let person = load_state(conn, id).await?.ok_or_else(not_found)?;
    if !can_person(scope, PERSONS_READ, &person) {
        return Err(not_found());
    }
    assert_readable(auth, user, id).await?;
    if !can_person(scope, permission, &person) {
        return Err(denied(auth, user, permission).await);
    }
    Ok(person)
}

async fn assert_personnel_number_free(conn: &mut PgConnection, number: &Option<String>, own: Option<Uuid>) -> ApiResult<()> {
    let Some(number) = number else {
        return Ok(());
    };
    let other: Option<Uuid> = sqlx::query_scalar(r#"select id from masterdata.person where personnel_number = $1"#)
        .bind(number)
        .fetch_optional(conn)
        .await?;
    match other {
        Some(id) if Some(id) != own => Err(conflict("masterdata.personnelNumberTaken", json!({}))),
        _ => Ok(()),
    }
}

/// Persons below `minimumAgeOperational` cannot become members of an operational department, persons below
/// `minimumAgeYouth` not of a youth department (unknown birth dates pass). Memberships that ended before today are
/// history and are not checked.
async fn assert_minimum_age(
    conn: &mut PgConnection,
    birth: Option<&str>,
    memberships: &[MembershipIn],
    rules: &MembershipRules,
) -> ApiResult<()> {
    let today = berlin_today();
    let relevant: Vec<&MembershipIn> =
        memberships.iter().filter(|m| m.to.as_deref().map_or(true, |to| to >= today.as_str())).collect();
    let Some(birth) = birth else {
        return Ok(());
    };
    if relevant.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = relevant.iter().map(|m| m.department_id).collect();
    let rows = sqlx::query(r#"select id, type from masterdata.department where id = any($1)"#)
        .bind(&ids)
        .fetch_all(conn)
        .await?;
    let types: std::collections::HashMap<Uuid, String> = rows.iter().map(|r| (r.get("id"), r.get("type"))).collect();
    let limits = [
        ("operational", rules.minimum_age_operational, "masterdata.belowMinimumAge"),
        ("youth", rules.minimum_age_youth, "masterdata.belowMinimumAgeYouth"),
    ];
    for (kind, age, code) in limits {
        if relevant.iter().any(|m| types.get(&m.department_id).map(String::as_str) == Some(kind) && age_on(birth, &m.from) < age)
        {
            return Err(bad_request(code, json!({ "age": age })));
        }
    }
    Ok(())
}

fn statuses_for(department_type: &str) -> &'static [&'static str] {
    match department_type {
        "youth" | "children" => &["youth"],
        "veterans" => &["veterans"],
        _ => &["probation", "active", "passive"],
    }
}

/// Department of the current primary membership, or of the latest primary one when none is current.
fn primary_of(memberships: &[MembershipIn]) -> Option<Uuid> {
    let today = berlin_today();
    let primary: Vec<&MembershipIn> = memberships.iter().filter(|m| m.primary).collect();
    let current = primary
        .iter()
        .find(|m| m.from.as_str() <= today.as_str() && m.to.as_deref().map_or(true, |to| to >= today.as_str()));
    if let Some(m) = current {
        return Some(m.department_id);
    }
    let mut sorted = primary;
    sorted.sort_by(|a, b| b.from.cmp(&a.from));
    sorted.first().map(|m| m.department_id)
}

/// The status must fit the type of the primary department.
async fn assert_status_fits_department(conn: &mut PgConnection, status: &str, memberships: &[MembershipIn]) -> ApiResult<()> {
    let Some(department) = primary_of(memberships) else {
        return Ok(());
    };
    if status == "left" {
        return Ok(());
    }
    let department_type: Option<String> = sqlx::query_scalar(r#"select type from masterdata.department where id = $1"#)
        .bind(department)
        .fetch_optional(conn)
        .await?;
    if let Some(department_type) = department_type {
        if !statuses_for(&department_type).contains(&status) {
            return Err(bad_request(
                "masterdata.statusDoesNotFitDepartment",
                json!({ "status": status, "departmentType": department_type }),
            ));
        }
    }
    Ok(())
}

/// Replaces all memberships of the person (Nest `replaceMemberships`): validates, then removes and re-creates them,
/// each with its history entry.
async fn replace_memberships(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    person: Uuid,
    memberships: &[MembershipIn],
) -> ApiResult<()> {
    for m in memberships {
        if m.to.as_deref().is_some_and(|to| to < m.from.as_str()) {
            return Err(bad_request("masterdata.membershipPeriodInvalid", json!({})));
        }
    }
    let wanted: HashSet<Uuid> = memberships.iter().map(|m| m.department_id).collect();
    let ids: Vec<Uuid> = wanted.iter().copied().collect();
    let found: i64 = sqlx::query_scalar(r#"select count(*) from masterdata.department where id = any($1)"#)
        .bind(&ids)
        .fetch_one(&mut *conn)
        .await?;
    if found as usize != wanted.len() {
        return Err(bad_request("masterdata.unknownDepartment", json!({})));
    }
    let parent = || Some(HistoryParent::new(PERSON_TABLE, person));
    let old: Vec<Uuid> = sqlx::query_scalar(r#"select id from masterdata.membership where person_id = $1"#)
        .bind(person)
        .fetch_all(&mut *conn)
        .await?;
    for id in old {
        record_deleted(conn, actor, MEMBERSHIP_TABLE, id, parent()).await?;
    }
    sqlx::query(r#"delete from masterdata.membership where person_id = $1"#).bind(person).execute(&mut *conn).await?;
    for m in memberships {
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into masterdata.membership (id, person_id, department_id, "from", "to", "primary")
               values ($1, $2, $3, $4, $5, $6)"#,
        )
        .bind(id)
        .bind(person)
        .bind(m.department_id)
        .bind(day(&m.from))
        .bind(opt_day(&m.to))
        .bind(m.primary)
        .execute(&mut *conn)
        .await?;
        record_created(conn, actor, MEMBERSHIP_TABLE, id, parent(), MEMBERSHIP_RENAMES).await?;
    }
    let today = berlin_today();
    let current: Vec<&MembershipIn> = memberships
        .iter()
        .filter(|m| m.from.as_str() <= today.as_str() && m.to.as_deref().map_or(true, |to| to >= today.as_str()))
        .collect();
    if !current.is_empty() && current.iter().filter(|m| m.primary).count() != 1 {
        return Err(bad_request("masterdata.primaryMembershipRequired", json!({})));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// Person as the UI gets it (`Person` DTO)
// ---------------------------------------------------------------------------------------------------------------

/// Old driving licence values are read in the new form (Nest `readDriverLicense`).
pub(crate) fn read_driver_license(value: &Value) -> Value {
    let object = value.as_object().cloned().unwrap_or_default();
    let mut stored = object.clone();
    let expires_on = stored.remove("expiresOn");
    let classes: Vec<Value> = object.get("classes").and_then(Value::as_array).cloned().unwrap_or_default();
    let old = classes.iter().any(Value::is_string) || object.contains_key("expiresOn");
    let text = |key: &str, map: &Map<String, Value>| map.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let (classes, document, last_checked, last_method, legacy, to_verify) = if old {
        let expiry = expires_on.as_ref().and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let time_limited = ["C1", "C1E", "C", "CE"];
        let upgraded: Vec<Value> = classes
            .iter()
            .filter_map(|c| match c {
                Value::String(s) => {
                    let limited = time_limited.contains(&s.trim().to_uppercase().as_str());
                    Some(json!({ "class": s, "expiresOn": if limited { expiry.clone() } else { None } }))
                }
                Value::Object(_) => Some(c.clone()),
                _ => None,
            })
            .collect();
        let assigned = expiry.is_some()
            && upgraded.iter().any(|c| c.get("expiresOn").and_then(Value::as_str) == expiry.as_deref());
        let checked = text("lastCheckedOn", &stored);
        (
            upgraded,
            stored.get("documentExpiresOn").cloned().unwrap_or_else(|| match (&expiry, assigned) {
                (Some(e), false) => json!(e),
                _ => Value::Null,
            }),
            checked.clone().map(Value::from).unwrap_or(Value::Null),
            if checked.is_some() { json!("legacy") } else { Value::Null },
            stored
                .get("legacyCheckedOn")
                .cloned()
                .unwrap_or_else(|| checked.map(Value::from).unwrap_or(Value::Null)),
            stored.get("expiryToVerify").cloned().unwrap_or(json!(assigned)),
        )
    } else {
        (
            classes,
            object.get("documentExpiresOn").cloned().unwrap_or(Value::Null),
            object.get("lastCheckedOn").cloned().unwrap_or(Value::Null),
            object.get("lastCheckMethod").cloned().unwrap_or(Value::Null),
            object.get("legacyCheckedOn").cloned().unwrap_or(Value::Null),
            object.get("expiryToVerify").cloned().unwrap_or(json!(false)),
        )
    };
    let classes: Vec<Value> = classes
        .iter()
        .filter_map(|c| {
            let class = c.get("class").and_then(Value::as_str)?.trim().to_uppercase();
            Some(json!({ "class": class, "expiresOn": c.get("expiresOn").cloned().unwrap_or(Value::Null) }))
        })
        .collect();
    json!({
        "classes": classes,
        "documentExpiresOn": document,
        "lastCheckedOn": last_checked,
        "lastCheckMethod": last_method,
        "legacyCheckedOn": legacy,
        "expiryToVerify": to_verify,
    })
}

fn empty_of(field: &str) -> Option<Value> {
    Some(match field {
        "salutation" | "title" | "nickname" | "birthPlace" | "phonePrivate" | "phoneWork" | "notes" => json!(""),
        "gender" => json!("unspecified"),
        _ => return None,
    })
}

pub(crate) async fn person_dto(
    auth: &AuthState,
    scope: &Scope<'_>,
    user: &AuthedUser,
    conn: &mut PgConnection,
    id: Uuid,
) -> ApiResult<Value> {
    person_dto_opts(auth, scope, user, conn, id, false).await
}

/// Nest `PersonsService.dto` / `toDto`. With `self`, the own file is fully visible except internal notes.
pub(crate) async fn person_dto_opts(
    auth: &AuthState,
    scope: &Scope<'_>,
    user: &AuthedUser,
    conn: &mut PgConnection,
    id: Uuid,
    self_view: bool,
) -> ApiResult<Value> {
    let row = sqlx::query(
        r#"select personnel_number, salutation, title, first_name, last_name, nickname, street, postal_code, city,
                  phone_private, phone_mobile, phone_work, email, birth_date::text as birth_date, birth_place, gender,
                  employment, employer, bank, joined_on::text as joined_on, status,
                  probation_ends_on::text as probation_ends_on, probation_decided_on::text as probation_decided_on,
                  admitted_on::text as admitted_on, left_on::text as left_on, exit_reason, musician, driver_license,
                  notes, anonymized_at, version
           from masterdata.person where id = $1"#,
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(not_found)?;
    let state = PersonState {
        status: row.get("status"),
        birth_date: row.get("birth_date"),
        joined_on: row.get("joined_on"),
        version: row.get("version"),
        memberships: load_memberships(conn, id).await?,
    };
    let sensitive = self_view || can_person(scope, PERSONS_SENSITIVE, &state);
    let step_up_available = !sensitive && auth.step_up_blocks(user, PERSONS_SENSITIVE).await?;
    let today = berlin_today();

    let membership_rows = sqlx::query(
        r#"select id, department_id, "from"::text as "from", "to"::text as "to", "primary"
           from masterdata.membership where person_id = $1 order by "from""#,
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let memberships: Vec<Value> = membership_rows
        .iter()
        .map(|m| {
            json!({
                "id": m.get::<Uuid, _>("id").to_string(),
                "departmentId": m.get::<Uuid, _>("department_id").to_string(),
                "from": m.get::<String, _>("from"),
                "to": m.get::<Option<String>, _>("to"),
                "primary": m.get::<bool, _>("primary"),
            })
        })
        .collect();
    let qualifications: Vec<Value> = sqlx::query(
        r#"select id, qualification, acquired_on::text as acquired_on, valid_until::text as valid_until,
                  course_attendance_id, notes
           from masterdata.person_qualification where person_id = $1 order by acquired_on"#,
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|q| {
        json!({
            "id": q.get::<Uuid, _>("id").to_string(),
            "qualification": q.get::<String, _>("qualification"),
            "acquiredOn": q.get::<String, _>("acquired_on"),
            "validUntil": q.get::<Option<String>, _>("valid_until"),
            "courseAttendanceId": q.get::<Option<String>, _>("course_attendance_id"),
            "notes": q.get::<String, _>("notes"),
        })
    })
    .collect();
    let rank_rows = sqlx::query(
        r#"select id, rank, since::text as since, notes from masterdata.rank_assignment
           where person_id = $1 order by since"#,
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let current_rank = rank_rows
        .iter()
        .filter(|r| r.get::<String, _>("since") <= today)
        .max_by(|a, b| a.get::<String, _>("since").cmp(&b.get::<String, _>("since")))
        .map(|r| r.get::<String, _>("rank"));
    let ranks: Vec<Value> = rank_rows
        .iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "rank": r.get::<String, _>("rank"),
                "since": r.get::<String, _>("since"),
                "notes": r.get::<String, _>("notes"),
            })
        })
        .collect();
    let honors: Vec<Value> = sqlx::query(
        r#"select id, honor, awarded_on::text as awarded_on, notes from masterdata.honor_award
           where person_id = $1 order by awarded_on"#,
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|h| {
        json!({
            "id": h.get::<Uuid, _>("id").to_string(),
            "honor": h.get::<String, _>("honor"),
            "awardedOn": h.get::<String, _>("awarded_on"),
            "notes": h.get::<String, _>("notes"),
        })
    })
    .collect();
    let offices: Vec<Value> = sqlx::query(
        r#"select id, office, department_id, "from"::text as "from", "to"::text as "to", notes
           from masterdata.office_assignment where person_id = $1 order by "from""#,
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|o| {
        json!({
            "id": o.get::<Uuid, _>("id").to_string(),
            "office": o.get::<String, _>("office"),
            "departmentId": o.get::<Option<String>, _>("department_id"),
            "from": o.get::<String, _>("from"),
            "to": o.get::<Option<String>, _>("to"),
            "notes": o.get::<String, _>("notes"),
        })
    })
    .collect();
    let rest_periods: Vec<Value> = if sensitive {
        sqlx::query(
            r#"select id, reason, "from"::text as "from", "to"::text as "to", notes
               from masterdata.rest_period where person_id = $1 order by "from""#,
        )
        .bind(id)
        .fetch_all(&mut *conn)
        .await?
        .iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "reason": r.get::<String, _>("reason"),
                "from": r.get::<String, _>("from"),
                "to": r.get::<Option<String>, _>("to"),
                "notes": r.get::<String, _>("notes"),
            })
        })
        .collect()
    } else {
        vec![]
    };
    let restricted = forga_core::privacy::is_restricted(&auth.db.pool, &id.to_string()).await?;
    let anonymized_at: Option<chrono::DateTime<chrono::Utc>> = row.get("anonymized_at");
    let mut dto = json!({
        "id": id.to_string(),
        "personnelNumber": row.get::<Option<String>, _>("personnel_number"),
        "salutation": row.get::<String, _>("salutation"),
        "title": row.get::<String, _>("title"),
        "firstName": row.get::<String, _>("first_name"),
        "lastName": row.get::<String, _>("last_name"),
        "nickname": row.get::<String, _>("nickname"),
        "street": row.get::<String, _>("street"),
        "postalCode": row.get::<String, _>("postal_code"),
        "city": row.get::<String, _>("city"),
        "phonePrivate": row.get::<String, _>("phone_private"),
        "phoneMobile": row.get::<String, _>("phone_mobile"),
        "phoneWork": row.get::<String, _>("phone_work"),
        "email": row.get::<String, _>("email"),
        "gender": row.get::<String, _>("gender"),
        "employment": row.get::<String, _>("employment"),
        "joinedOn": state.joined_on,
        "musician": row.get::<bool, _>("musician"),
        "driverLicense": read_driver_license(&row.get::<Value, _>("driver_license")),
        "notes": if self_view || !sensitive { String::new() } else { row.get::<String, _>("notes") },
        "status": state.status,
        "probationEndsOn": row.get::<Option<String>, _>("probation_ends_on"),
        "probationDecidedOn": row.get::<Option<String>, _>("probation_decided_on"),
        "admittedOn": row.get::<Option<String>, _>("admitted_on"),
        "leftOn": row.get::<Option<String>, _>("left_on"),
        "exitReason": if sensitive { row.get::<Option<String>, _>("exit_reason") } else { None },
        "rank": current_rank,
        "memberships": memberships,
        "qualifications": qualifications,
        "ranks": ranks,
        "honors": honors,
        "restPeriods": rest_periods,
        "offices": offices,
        "sensitiveHidden": !sensitive,
        "stepUpAvailable": step_up_available,
        "anonymizedAt": anonymized_at.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        "processingRestricted": restricted,
        "version": state.version,
    });
    if sensitive {
        let object = dto.as_object_mut().unwrap();
        object.insert("birthDate".into(), json!(state.birth_date));
        object.insert("birthPlace".into(), json!(row.get::<String, _>("birth_place")));
        let employer: Option<Value> = row.get("employer");
        let mut merged = json!({
            "name": "", "street": "", "postalCode": "", "city": "", "phone": "", "contact": "", "iban": "",
            "lossOfEarningsAssignedFrom": null,
        });
        if let (Some(Value::Object(stored)), Some(target)) = (employer, merged.as_object_mut()) {
            target.extend(stored);
        }
        object.insert("employer".into(), merged);
        let bank: Option<Value> = row.get("bank");
        object.insert("bank".into(), bank.unwrap_or_else(|| json!({ "iban": "", "accountHolder": "" })));
        // Stored bank data of older persons has no business partner account yet.
        if let Some(Value::Object(stored)) = object.get_mut("bank") {
            for key in ["businessPartner", "contractAccount"] {
                stored.entry(key).or_insert_with(|| json!(""));
            }
        }
    }
    // Switched-off fields are shown empty.
    let disabled = disabled_fields(auth).await?;
    let object = dto.as_object_mut().unwrap();
    for field in OPTIONAL_FIELDS {
        if !disabled.contains(*field) || !object.contains_key(*field) {
            continue;
        }
        match empty_of(field) {
            Some(empty) => {
                object.insert((*field).to_string(), empty);
            }
            None => {
                object.remove(*field);
            }
        }
    }
    Ok(dto)
}

// ---------------------------------------------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------------------------------------------

fn person_fields_for_history(mut fields: Fields) -> Fields {
    for key in ["employer", "bank"] {
        if fields.get(key) == Some(&Value::Null) {
            fields.remove(key);
        }
    }
    fields
}

/// `POST /api/masterdata/persons`: new persons start in probation unless another status is given; the probation end
/// follows the membership settings.
pub async fn create_person(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let input = parse_person_fields(&mut f);
    let status = f.choice("status", CREATE_STATUSES, Some("probation"));
    let memberships = parse_memberships(&mut f, "memberships", true);
    f.done()?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    for m in &memberships {
        scope.require_in(PERSONS_WRITE, &m.department_id.to_string())?;
    }
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    assert_personnel_number_free(&mut tx, &input.personnel_number, None).await?;
    let start = input
        .joined_on
        .clone()
        .or_else(|| memberships.iter().map(|m| m.from.clone()).min())
        .unwrap_or_default();
    let rules = membership_rules(&auth.db.pool).await?;
    let master = master_fields(&auth, &scope, &user, &input, None).await?;
    let birth = master.birth_date.clone().flatten();
    let mut dates: Vec<Option<&str>> = vec![input.joined_on.as_deref()];
    dates.extend(memberships.iter().map(|m| Some(m.from.as_str())));
    assert_not_before_birth(birth.as_deref(), &dates)?;
    assert_minimum_age(&mut tx, birth.as_deref(), &memberships, &rules).await?;
    assert_status_fits_department(&mut tx, &status, &memberships).await?;

    let id = Uuid::now_v7();
    let probation_ends_on = if status == "probation" { probation_end(&start, rules.probation_months) } else { None };
    sqlx::query(
        r#"insert into masterdata.person
           (id, personnel_number, salutation, title, first_name, last_name, nickname, street, postal_code, city,
            phone_private, phone_mobile, phone_work, email, birth_date, birth_place, gender, employment, employer, bank,
            joined_on, status, probation_ends_on, musician, driver_license, notes, version)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21,
                   $22, $23, $24, $25, $26, 1)"#,
    )
    .bind(id)
    .bind(&input.personnel_number)
    .bind(master.salutation.as_deref().unwrap_or(""))
    .bind(master.title.as_deref().unwrap_or(""))
    .bind(&input.first_name)
    .bind(&input.last_name)
    .bind(master.nickname.as_deref().unwrap_or(""))
    .bind(&input.street)
    .bind(&input.postal_code)
    .bind(&input.city)
    .bind(master.phone_private.as_deref().unwrap_or(""))
    .bind(&input.phone_mobile)
    .bind(master.phone_work.as_deref().unwrap_or(""))
    .bind(&input.email)
    .bind(birth.as_deref().and_then(day))
    .bind(master.birth_place.as_deref().unwrap_or(""))
    .bind(master.gender.as_deref().unwrap_or("unspecified"))
    .bind(&input.employment)
    .bind(&master.employer)
    .bind(&master.bank)
    .bind(day(&input.joined_on.clone().unwrap_or_else(|| start.clone())))
    .bind(&status)
    .bind(probation_ends_on.as_deref().and_then(day))
    .bind(input.musician)
    .bind(json!({
        "classes": [], "documentExpiresOn": null, "lastCheckedOn": null, "lastCheckMethod": null,
        "legacyCheckedOn": null, "expiryToVerify": false,
    }))
    .bind(master.notes.as_deref().unwrap_or(""))
    .execute(&mut *tx)
    .await?;
    let fields = load_fields(&mut tx, PERSON_TABLE, id, &[], PERSON_CREATE_SKIP).await?.unwrap_or_default();
    record_history(
        &mut tx,
        &actor,
        HistoryEntry {
            entity: PERSON_TABLE,
            entity_id: id.to_string(),
            parent: None,
            action: CREATED,
            changes: created_changes(&person_fields_for_history(fields)),
        },
    )
    .await?;
    replace_memberships(&mut tx, &actor, id, &memberships).await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `PUT /api/masterdata/persons/{id}`: master data; `version` is the optimistic lock (`409 conflict.stale`).
pub async fn update_person(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let mut f = open(&body)?;
    let input = parse_person_fields(&mut f);
    f.done()?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    assert_version(person.version, input.version)?;
    assert_personnel_number_free(&mut tx, &input.personnel_number, Some(id)).await?;
    let master = master_fields(&auth, &scope, &user, &input, Some(&person)).await?;
    // A changed birth date must not lie after what the file records, a changed joining date not before the birth.
    // Unchanged values are not checked again, so saving other fields works for older entries.
    let birth = match &master.birth_date {
        Some(sent) => sent.clone(),
        None => person.birth_date.clone(),
    };
    if birth != person.birth_date {
        let recorded = recorded_dates(&mut tx, id, &person).await?;
        let mut dates: Vec<Option<&str>> = vec![person.joined_on.as_deref()];
        dates.extend(recorded.iter().map(|d| Some(d.as_str())));
        assert_not_before_birth(birth.as_deref(), &dates)?;
    }
    if input.joined_on != person.joined_on {
        assert_not_before_birth(birth.as_deref(), &[input.joined_on.as_deref()])?;
    }
    let before = load_fields(&mut tx, PERSON_TABLE, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update masterdata.person set
             personnel_number = $2,
             salutation = coalesce($3, salutation), title = coalesce($4, title),
             first_name = $5, last_name = $6, nickname = coalesce($7, nickname),
             street = $8, postal_code = $9, city = $10,
             phone_private = coalesce($11, phone_private), phone_mobile = $12, phone_work = coalesce($13, phone_work),
             email = $14, gender = coalesce($15, gender), employment = $16, joined_on = $17, musician = $18,
             notes = coalesce($19, notes),
             birth_date = case when $20 then $21 else birth_date end,
             birth_place = coalesce($22, birth_place),
             employer = coalesce($23, employer), bank = coalesce($24, bank),
             version = version + 1
           where id = $1"#,
    )
    .bind(id)
    .bind(&input.personnel_number)
    .bind(&master.salutation)
    .bind(&master.title)
    .bind(&input.first_name)
    .bind(&input.last_name)
    .bind(&master.nickname)
    .bind(&input.street)
    .bind(&input.postal_code)
    .bind(&input.city)
    .bind(&master.phone_private)
    .bind(&input.phone_mobile)
    .bind(&master.phone_work)
    .bind(&input.email)
    .bind(&master.gender)
    .bind(&input.employment)
    .bind(opt_day(&input.joined_on))
    .bind(input.musician)
    .bind(&master.notes)
    .bind(master.birth_date.is_some())
    .bind(master.birth_date.clone().flatten().as_deref().and_then(day))
    .bind(&master.birth_place)
    .bind(&master.employer)
    .bind(&master.bank)
    .execute(&mut *tx)
    .await?;
    record_updated(&mut tx, &actor, PERSON_TABLE, id, None, &before, &[]).await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// Dates of the child lists of the person file that must not lie before the birth.
async fn recorded_dates(conn: &mut PgConnection, id: Uuid, person: &PersonState) -> ApiResult<Vec<String>> {
    let mut dates: Vec<String> = person.memberships.iter().map(|m| m.from.clone()).collect();
    for sql in [
        r#"select acquired_on::text from masterdata.person_qualification where person_id = $1"#,
        r#"select since::text from masterdata.rank_assignment where person_id = $1"#,
        r#"select awarded_on::text from masterdata.honor_award where person_id = $1"#,
        r#"select "from"::text from masterdata.office_assignment where person_id = $1"#,
    ] {
        let rows: Vec<String> = sqlx::query_scalar(sql).bind(id).fetch_all(&mut *conn).await?;
        dates.extend(rows);
    }
    Ok(dates)
}

/// `PUT /api/masterdata/persons/{id}/memberships`: replaces the memberships in the departments the user may edit.
/// Memberships in other departments (also past or future ones) are kept as they are; sending them changed is forbidden.
pub async fn set_memberships(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, PERSONS_WRITE).await?;
    let Value::Array(items) = &body else {
        return Err(forga_core::error::validation_failed(json!([
            { "path": "", "code": "invalid_type", "message": "Invalid input: expected array" }
        ])));
    };
    let empty = json!({});
    let mut root = open(&empty)?;
    let memberships = items_to_memberships(&mut root, "", items);
    root.done()?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let person = load_person(&auth, &scope, &user, &mut tx, id, PERSONS_WRITE).await?;
    let can_write = |department: &Uuid| scope.can_in(PERSONS_WRITE, &department.to_string());
    let foreign: Vec<&MembershipRow> = person.memberships.iter().filter(|m| !can_write(&m.department_id)).collect();
    let same = |a: &MembershipIn, b: &MembershipRow| {
        a.department_id == b.department_id && a.from == b.from && a.to == b.to && a.primary == b.primary
    };
    for m in &memberships {
        if !can_write(&m.department_id) && !foreign.iter().any(|f| same(m, f)) {
            return Err(forbidden(PERSONS_WRITE));
        }
    }
    let kept: Vec<MembershipIn> = foreign
        .iter()
        .map(|f| MembershipIn { department_id: f.department_id, from: f.from.clone(), to: f.to.clone(), primary: f.primary })
        .collect();
    // Only new or changed memberships are checked against the minimum age, existing ones stay valid.
    let added: Vec<MembershipIn> =
        memberships.iter().filter(|m| !person.memberships.iter().any(|x| same(m, x))).cloned().collect();
    assert_not_before_birth(
        person.birth_date.as_deref(),
        &added.iter().map(|m| Some(m.from.as_str())).collect::<Vec<_>>(),
    )?;
    let rules = membership_rules(&auth.db.pool).await?;
    assert_minimum_age(&mut tx, person.birth_date.as_deref(), &added, &rules).await?;
    let mut next: Vec<MembershipIn> = memberships.iter().filter(|m| can_write(&m.department_id)).cloned().collect();
    next.extend(kept);
    // Another primary department must fit the status (e.g. no active member with the youth department as primary one).
    if primary_of(&next) != primary_department(&person) {
        assert_status_fits_department(&mut tx, &person.status, &next).await?;
    }
    replace_memberships(&mut tx, &actor, id, &next).await?;
    let dto = person_dto(&auth, &scope, &user, &mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probation_end_is_the_day_before_the_anniversary() {
        assert_eq!(probation_end("2026-03-15", 12).as_deref(), Some("2027-03-14"));
        assert_eq!(probation_end("2026-08-31", 6).as_deref(), Some("2027-02-27"));
        assert_eq!(probation_end("2025-11-01", 12).as_deref(), Some("2026-10-31"));
    }

    #[test]
    fn ages_count_full_years() {
        assert_eq!(age_on("2004-07-20", "2026-07-19"), 21);
        assert_eq!(age_on("2004-07-20", "2026-07-20"), 22);
    }

    #[test]
    fn iban_check_digits() {
        assert!(is_valid_iban("DE40000000000004711703"));
        assert!(!is_valid_iban("DE41000000000004711703"));
    }

    #[test]
    fn old_driver_license_is_upgraded() {
        let license = read_driver_license(&json!({ "classes": ["B", "C"], "expiresOn": "2030-01-01" }));
        assert_eq!(license["classes"][1]["expiresOn"], json!("2030-01-01"));
        assert_eq!(license["classes"][0]["expiresOn"], Value::Null);
        assert_eq!(license["expiryToVerify"], json!(true));
    }

    #[test]
    fn adds_months_and_keeps_the_day() {
        assert_eq!(add_months("2026-03-15", 12).as_deref(), Some("2027-03-15"));
        assert_eq!(add_months("2026-11-30", 3).as_deref(), Some("2027-02-28"));
    }

    #[test]
    fn add_months_clamps_to_the_end_of_the_month() {
        assert_eq!(add_months("2026-01-31", 1).as_deref(), Some("2026-02-28"));
        assert_eq!(add_months("2027-12-31", 2).as_deref(), Some("2028-02-29"));
    }

    #[test]
    fn age_on_counts_full_years() {
        assert_eq!(age_on("2008-10-23", "2026-10-22"), 17);
        assert_eq!(age_on("2008-10-23", "2026-10-23"), 18);
        assert_eq!(age_on("1961-02-28", "2026-02-27"), 64);
    }

    #[test]
    fn old_driver_license_values_are_read_in_the_new_form() {
        assert_eq!(
            read_driver_license(&json!({ "classes": ["B", "ce"], "expiresOn": "2030-01-01", "lastCheckedOn": "2024-05-01" })),
            json!({
                "classes": [{ "class": "B", "expiresOn": null }, { "class": "CE", "expiresOn": "2030-01-01" }],
                "documentExpiresOn": null,
                "lastCheckedOn": "2024-05-01",
                "lastCheckMethod": "legacy",
                "legacyCheckedOn": "2024-05-01",
                "expiryToVerify": true,
            })
        );
        let only_b = read_driver_license(&json!({ "classes": ["B"], "expiresOn": "2030-01-01", "lastCheckedOn": null }));
        assert_eq!(only_b["classes"], json!([{ "class": "B", "expiresOn": null }]));
        assert_eq!(only_b["documentExpiresOn"], json!("2030-01-01"));
        assert_eq!(only_b["expiryToVerify"], json!(false));
        let empty = read_driver_license(&Value::Null);
        assert_eq!(empty["classes"], json!([]));
        assert_eq!(empty["lastCheckedOn"], Value::Null);
    }
}

