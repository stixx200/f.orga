//! Configurable payout export of a run (first consumer of `forga_core::export_profiles`): one row per person and
//! item group for the persons that are paid to a business partner account (or to a bank account, see the profile
//! option `accountKind`). The SEPA files cover the bank accounts, see `export`.
//!
//! Endpoints (permission `compensation.runs`, step-up like the SEPA files, except the preview of an unsaved profile):
//! - `GET  /api/compensation/export-profiles`: profiles for the menu of the run page
//! - `GET  /api/compensation/runs/{id}/export?profile=<key>`: the file; audit entry `compensation.run-exported`
//! - `GET  /api/compensation/runs/{id}/export/preview?profile=<key>`: first rows and the persons left out
//! - `POST /api/compensation/export-profiles/preview`: renders an (unsaved) profile with made-up rows only (settings
//!   permission, no step-up: never real payees)

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{Datelike, Duration, NaiveDate};
use forga_core::auth::AuthState;
use forga_core::documents;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::export_profiles::{self as engine, Cell, Profile, Row};
use forga_core::guard::{require_permission, require_user};
use forga_core::settings_defaults::PAYOUT_EXPORT_SOURCES;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgConnection, Row as _};

use crate::export::{confirmed_person_ids, payable_detail, require_step_up, with_left_out};
use crate::runs::{is_assigned_item, payees, person_name, valid_iban, Detail, Person};
use crate::write::{audit, load_config, round2, ItemRec, RUNS};

const SETTINGS_MANAGE: &str = "compensation.settings.manage";
const CORE_SETTINGS_MANAGE: &str = "core.settings.manage";

const PREVIEW_ROWS: usize = 20;

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/compensation/export-profiles", get(list_profiles))
        .route("/api/compensation/export-profiles/preview", post(preview_profile))
        .route("/api/compensation/runs/{id}/export", get(export_file))
        .route("/api/compensation/runs/{id}/export/preview", get(export_preview))
        .with_state(auth)
}

// ----- options of a profile -----

struct Options {
    grouping: String,
    account_kind: String,
    due_days: Option<i64>,
    language: String,
}

fn options_of(profile: &Profile) -> Options {
    let text = |key: &str, default: &str| profile.options.get(key).and_then(Value::as_str).unwrap_or(default).to_string();
    Options {
        grouping: text("grouping", "per-person-and-kind"),
        account_kind: text("accountKind", "business-partner"),
        due_days: profile.options.get("dueDays").and_then(Value::as_i64),
        language: text("language", "de"),
    }
}

// ----- labels -----

/// Key of the item group used for `{kind}` and the lookup tables: loss of earnings and expenses by their kind, all
/// other items by their source.
pub(crate) fn kind_key(item: &ItemRec) -> &'static str {
    match item.kind.as_str() {
        "loss-of-earnings" => "loss-of-earnings",
        "expenses" => "expenses",
        _ => match item.source.as_str() {
            "incident" => "incidents",
            "training" => "training",
            "function" => "function",
            "duty" => "duty",
            "course" => "courses",
            _ => "other",
        },
    }
}

const KIND_ORDER: [&str; 8] = ["incidents", "training", "duty", "function", "courses", "loss-of-earnings", "expenses", "other"];

pub(crate) fn kind_label(key: &str, de: bool) -> &'static str {
    match (key, de) {
        ("incidents", true) => "Einsätze",
        ("incidents", false) => "Incidents",
        ("training", true) => "Dienste",
        ("training", false) => "Sessions",
        ("duty", true) => "EvD-Dienste",
        ("duty", false) => "Duty officer services",
        ("function", true) => "Funktionspauschale",
        ("function", false) => "Function allowance",
        ("courses", true) => "Lehrgänge",
        ("courses", false) => "Courses",
        ("loss-of-earnings", true) => "Verdienstausfall",
        ("loss-of-earnings", false) => "Loss of earnings",
        ("expenses", true) => "Auslagen",
        ("expenses", false) => "Expenses",
        (_, true) => "Sonstiges",
        (_, false) => "Other",
    }
}

const MONTHS_DE: [&str; 12] =
    ["Januar", "Februar", "März", "April", "Mai", "Juni", "Juli", "August", "September", "Oktober", "November", "Dezember"];
const MONTHS_EN: [&str; 12] =
    ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

fn parse_day(value: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()
}

fn month_label(date: NaiveDate, de: bool) -> String {
    let names = if de { &MONTHS_DE } else { &MONTHS_EN };
    format!("{} {}", names[date.month0() as usize], date.year())
}

fn half_label(date: NaiveDate, de: bool) -> String {
    let n = date.month0() / 6 + 1;
    if de { format!("{n}. Halbjahr {}", date.year()) } else { format!("H{n} {}", date.year()) }
}

fn quarter_label(date: NaiveDate, de: bool) -> String {
    let n = date.month0() / 3 + 1;
    if de { format!("{n}. Quartal {}", date.year()) } else { format!("Q{n} {}", date.year()) }
}

fn last_day_of_month(date: NaiveDate) -> NaiveDate {
    let (y, m) = if date.month() == 12 { (date.year() + 1, 1) } else { (date.year(), date.month() + 1) };
    NaiveDate::from_ymd_opt(y, m, 1).and_then(|d| d.pred_opt()).unwrap_or(date)
}

/// `{period}`: a whole year, half-year, quarter or month by name, otherwise the dates of the run.
pub(crate) fn period_label(from: &str, to: &str, de: bool) -> String {
    let (Some(f), Some(t)) = (parse_day(from), parse_day(to)) else {
        return format!("{from}–{to}");
    };
    let month_start = f.day() == 1;
    let month_end = t == last_day_of_month(t);
    if month_start && month_end && f.year() == t.year() {
        let months = t.month() - f.month() + 1;
        match (months, f.month0()) {
            (12, 0) => return f.year().to_string(),
            (6, m) if m % 6 == 0 => return half_label(f, de),
            (3, m) if m % 3 == 0 => return quarter_label(f, de),
            (1, _) => return month_label(f, de),
            _ => {}
        }
    }
    if de {
        format!("{}–{}", f.format("%d.%m.%Y"), t.format("%d.%m.%Y"))
    } else {
        format!("{from}–{to}")
    }
}

// ----- rows -----

#[derive(Debug, Clone)]
pub(crate) struct LeftOut {
    pub person_id: String,
    pub name: String,
    /// `bank-account` (paid by SEPA), `business-partner` (paid by business partner account), `other-payment`
    /// (confirmed as paid another way when the run was closed), `no-account`.
    pub reason: &'static str,
}

pub(crate) struct Built {
    pub rows: Vec<Row>,
    pub persons: usize,
    pub left_out: Vec<LeftOut>,
}

struct Group {
    kind_keys: Vec<&'static str>,
    department_id: Option<String>,
    amount: f64,
    label: String,
    date: String,
}

fn groups_of(detail: &Detail, person_id: &str, primary: Option<&str>, grouping: &str, own_total: f64) -> Vec<Group> {
    let items: Vec<&ItemRec> = detail
        .items
        .iter()
        .filter(|i| i.person_id == person_id && !is_assigned_item(detail, i))
        .collect();
    let department_of = |i: &ItemRec| i.department_id.clone().or_else(|| primary.map(str::to_string));
    let mut kinds: Vec<&'static str> = Vec::new();
    for i in &items {
        let key = kind_key(i);
        if !kinds.contains(&key) {
            kinds.push(key);
        }
    }
    kinds.sort_by_key(|k| KIND_ORDER.iter().position(|o| o == k).unwrap_or(KIND_ORDER.len()));
    let single = |amount: f64| Group {
        kind_keys: kinds.clone(),
        department_id: primary.map(str::to_string),
        amount,
        label: String::new(),
        date: String::new(),
    };
    let mut groups: Vec<Group> = match grouping {
        "per-person" => vec![single(own_total)],
        "per-item" => items
            .iter()
            .map(|i| Group {
                kind_keys: vec![kind_key(i)],
                department_id: department_of(i),
                amount: i.amount.unwrap_or(0.0),
                label: i.label.clone(),
                date: i.date.clone(),
            })
            .collect(),
        _ => {
            let mut out: Vec<Group> = Vec::new();
            for kind in &kinds {
                for i in items.iter().filter(|i| kind_key(i) == *kind) {
                    let department = department_of(i);
                    match out.iter_mut().find(|g| g.kind_keys == [*kind] && g.department_id == department) {
                        Some(g) => g.amount += i.amount.unwrap_or(0.0),
                        None => out.push(Group {
                            kind_keys: vec![kind],
                            department_id: department,
                            amount: i.amount.unwrap_or(0.0),
                            label: String::new(),
                            date: String::new(),
                        }),
                    }
                }
            }
            out
        }
    };
    for g in &mut groups {
        g.amount = round2(g.amount);
    }
    // The rows must add up to the amount of the payee (same total as the SEPA file); else one row with the total.
    if grouping != "per-person" && round2(groups.iter().map(|g| g.amount).sum()) != own_total {
        groups = vec![single(own_total)];
    }
    groups.retain(|g| g.amount != 0.0);
    groups
}

fn person_cells(person: &Person) -> Vec<(&'static str, Cell)> {
    vec![
        ("firstName", Cell::Text(person.first_name.clone())),
        ("lastName", Cell::Text(person.last_name.clone())),
        ("fullName", Cell::Text(format!("{} {}", person.first_name, person.last_name).trim().to_string())),
        ("personnelNumber", Cell::Text(person.personnel_number.clone())),
        ("contractAccount", Cell::Text(person.contract_account.trim().to_string())),
        ("businessPartner", Cell::Text(person.business_partner.trim().to_string())),
        ("iban", Cell::Text(if person.pays_by_partner() { String::new() } else { crate::runs::normalize_iban(&person.iban) })),
    ]
}

/// Rows of the payout export for a run. The amounts are those of the payees of the run (the same totals as the SEPA
/// file); persons whose account does not fit the profile are reported as left out.
pub(crate) fn build(detail: &Detail, profile: &Profile, account_kind: &str, departments: &HashMap<String, String>) -> Built {
    let opts = options_of(profile);
    let de = opts.language != "en";
    let confirmed = confirmed_person_ids(detail);
    let due = opts.due_days.and_then(|days| parse_day(&detail.run.to).map(|d| d + Duration::days(days)));
    let period = period_label(&detail.run.from, &detail.run.to, de);
    let end = parse_day(&detail.run.to);
    let mut built = Built { rows: vec![], persons: 0, left_out: vec![] };
    for payee in payees(detail) {
        if payee.key.starts_with("employer-") {
            continue;
        }
        let person_id = payee.person_ids.first().cloned().unwrap_or_default();
        let Some(person) = detail.people.get(&person_id) else { continue };
        let kind = if confirmed.contains(&person_id) {
            "other-payment"
        } else if person.pays_by_partner() {
            "business-partner"
        } else if valid_iban(&person.iban) {
            "bank"
        } else {
            "none"
        };
        let included = match account_kind {
            "any" => matches!(kind, "business-partner" | "bank"),
            wanted => kind == wanted,
        };
        if !included {
            built.left_out.push(LeftOut {
                person_id: person_id.clone(),
                name: person_name(Some(person)),
                reason: match kind {
                    "business-partner" => "business-partner",
                    "bank" => "bank-account",
                    "other-payment" => "other-payment",
                    _ => "no-account",
                },
            });
            continue;
        }
        let primary = detail.persons.iter().find(|p| p.person_id == person_id).and_then(|p| p.department_id.as_deref());
        let groups = groups_of(detail, &person_id, primary, &opts.grouping, payee.amount);
        if groups.is_empty() {
            continue;
        }
        built.persons += 1;
        for g in groups {
            let kind_text = g.kind_keys.iter().map(|k| kind_label(k, de)).collect::<Vec<_>>().join(", ");
            let department = g.department_id.as_deref().and_then(|d| departments.get(d)).cloned().unwrap_or_default();
            let mut row = Row::default();
            for (key, cell) in person_cells(person) {
                row.cells.insert(key.into(), cell);
            }
            row.cells.insert("amount".into(), Cell::Amount(g.amount));
            row.cells.insert("amountCents".into(), Cell::Int((g.amount * 100.0).round() as i64));
            if let Some(due) = due {
                row.cells.insert("dueDate".into(), Cell::Date(due));
            }
            row.cells.insert("period".into(), Cell::Text(period.clone()));
            row.cells.insert("runNumber".into(), Cell::Text(detail.run.number.clone()));
            row.cells.insert("kind".into(), Cell::Text(kind_text.clone()));
            row.cells.insert("department".into(), Cell::Text(department.clone()));
            let p = &mut row.placeholders;
            p.insert("period".into(), period.clone());
            p.insert("year".into(), end.map(|d| d.year().to_string()).unwrap_or_default());
            p.insert("halfYear".into(), end.map(|d| half_label(d, de)).unwrap_or_default());
            p.insert("quarter".into(), end.map(|d| quarter_label(d, de)).unwrap_or_default());
            p.insert("month".into(), end.map(|d| month_label(d, de)).unwrap_or_default());
            p.insert("kind".into(), kind_text);
            p.insert("department".into(), department);
            p.insert("number".into(), detail.run.number.clone());
            p.insert("from".into(), detail.run.from.clone());
            p.insert("to".into(), detail.run.to.clone());
            p.insert("firstName".into(), person.first_name.clone());
            p.insert("lastName".into(), person.last_name.clone());
            p.insert("personnelNumber".into(), person.personnel_number.clone());
            p.insert("label".into(), g.label);
            p.insert("date".into(), g.date);
            if g.kind_keys.len() == 1 {
                row.lookup.insert("kind".into(), g.kind_keys[0].to_string());
            }
            if let Some(d) = g.department_id {
                row.lookup.insert("department".into(), d);
            }
            built.rows.push(row);
        }
    }
    built
}

/// Synthetic rows for the settings preview when no run offers rows.
fn sample_rows(profile: &Profile) -> Vec<Row> {
    let opts = options_of(profile);
    let de = opts.language != "en";
    let period = period_label("2026-01-01", "2026-06-30", de);
    let mut rows = Vec::new();
    for (first, last, partner, contract, kind, amount) in [
        ("Erika", "Mustermann", "1111111111", "3333333333", "incidents", 120.0),
        ("Max", "Beispiel", "2222222222", "4444444444", "training", 60.0),
    ] {
        let mut row = Row::default();
        let label = kind_label(kind, de).to_string();
        row.cells.insert("firstName".into(), Cell::Text(first.into()));
        row.cells.insert("lastName".into(), Cell::Text(last.into()));
        row.cells.insert("fullName".into(), Cell::Text(format!("{first} {last}")));
        row.cells.insert("personnelNumber".into(), Cell::Text("0001".into()));
        row.cells.insert("iban".into(), Cell::Text(String::new()));
        row.cells.insert("department".into(), Cell::Text("Abteilung Beispiel".into()));
        row.placeholders.insert("department".into(), "Abteilung Beispiel".into());
        row.placeholders.insert("number".into(), "2026-1".into());
        row.placeholders.insert("from".into(), "2026-01-01".into());
        row.placeholders.insert("to".into(), "2026-06-30".into());
        row.placeholders.insert("personnelNumber".into(), "0001".into());
        row.placeholders.insert("label".into(), String::new());
        row.placeholders.insert("date".into(), String::new());
        row.cells.insert("businessPartner".into(), Cell::Text(partner.into()));
        row.cells.insert("contractAccount".into(), Cell::Text(contract.into()));
        row.cells.insert("amount".into(), Cell::Amount(amount));
        row.cells.insert("amountCents".into(), Cell::Int((amount * 100.0) as i64));
        row.cells.insert("period".into(), Cell::Text(period.clone()));
        row.cells.insert("runNumber".into(), Cell::Text("2026-1".into()));
        row.cells.insert("kind".into(), Cell::Text(label.clone()));
        if let Some(days) = opts.due_days {
            if let Some(d) = NaiveDate::from_ymd_opt(2026, 6, 30) {
                row.cells.insert("dueDate".into(), Cell::Date(d + Duration::days(days)));
            }
        }
        row.placeholders.insert("period".into(), period.clone());
        row.placeholders.insert("year".into(), "2026".into());
        row.placeholders.insert("halfYear".into(), half_label(NaiveDate::from_ymd_opt(2026, 6, 30).unwrap_or_default(), de));
        row.placeholders.insert("quarter".into(), quarter_label(NaiveDate::from_ymd_opt(2026, 6, 30).unwrap_or_default(), de));
        row.placeholders.insert("month".into(), month_label(NaiveDate::from_ymd_opt(2026, 6, 30).unwrap_or_default(), de));
        row.placeholders.insert("kind".into(), label);
        row.placeholders.insert("firstName".into(), first.into());
        row.placeholders.insert("lastName".into(), last.into());
        row.lookup.insert("kind".into(), kind.into());
        rows.push(row);
    }
    rows
}

// ----- handlers -----

async fn department_names(conn: &mut PgConnection) -> ApiResult<HashMap<String, String>> {
    let rows = sqlx::query("select id::text as id, name from masterdata.department").fetch_all(&mut *conn).await?;
    Ok(rows.into_iter().map(|r| (r.get::<String, _>("id"), r.get::<String, _>("name"))).collect())
}

#[derive(Deserialize)]
struct ProfileQuery {
    profile: Option<String>,
}

fn pick_profile(profiles: &[Profile], key: Option<&str>) -> ApiResult<Profile> {
    let found = match key {
        Some(key) => profiles.iter().find(|p| p.key == key),
        None => profiles.first(),
    };
    found.cloned().ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "compensation.exportProfileUnknown"))
}

fn json_response(value: Value) -> Response {
    let mut response = Response::new(axum::body::Body::from(value.to_string()));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(axum::http::header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/json"));
    response
}

async fn list_profiles(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, RUNS).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let config = load_config(&mut conn).await?;
    let list: Vec<Value> = config
        .export_profiles
        .iter()
        .map(|p| json!({ "key": p.key, "name": p.name, "kind": p.format.kind, "accountKind": options_of(p).account_kind }))
        .collect();
    Ok(json_response(json!(list)))
}

fn export_failed(e: engine::ExportError) -> ForgaError {
    match e {
        engine::ExportError::Unmappable { character, column, row } => {
            ForgaError::new(StatusCode::UNPROCESSABLE_ENTITY, "compensation.exportCharacterUnsupported")
                .with_params(json!({ "character": character.to_string(), "column": column, "row": row }))
        }
        _ => ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "compensation.exportFailed"),
    }
}

fn preview_json(profile: &Profile, built: &Built, sample: &str) -> ApiResult<Value> {
    let table = engine::render(profile, PAYOUT_EXPORT_SOURCES, &built.rows).map_err(export_failed)?;
    let unsupported = engine::unmappable(profile, &table);
    Ok(json!({
        "columns": table.headers,
        "rows": table.rows.iter().take(PREVIEW_ROWS).map(|r| r.iter().map(|c| c.text.clone()).collect::<Vec<_>>()).collect::<Vec<_>>(),
        "rowCount": table.rows.len(),
        "persons": built.persons,
        "sample": sample,
        "leftOut": built.left_out.iter().map(|l| json!({ "personId": l.person_id, "name": l.name, "reason": l.reason })).collect::<Vec<_>>(),
        // Characters the character set of the profile cannot represent: the export is refused until they are replaced.
        "unsupportedCharacters": unsupported.iter().map(|(c, column, _)| json!({ "character": c.to_string(), "column": column })).collect::<Vec<_>>(),
    }))
}

async fn export_preview(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<ProfileQuery>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, RUNS).await?;
    require_step_up(&auth, &user).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let config = load_config(&mut conn).await?;
    let profile = pick_profile(&config.export_profiles, q.profile.as_deref())?;
    let detail = payable_detail(&mut conn, &id).await?;
    let departments = department_names(&mut conn).await?;
    let built = build(&detail, &profile, &options_of(&profile).account_kind, &departments);
    // The preview shows account numbers of a real run: it is logged like the export (counts only).
    audit(
        &auth.db.pool,
        &user,
        "compensation.run-export-previewed",
        json!({
            "runId": detail.run.id.to_string(),
            "number": detail.run.number,
            "profile": profile.key,
            "rows": built.rows.len(),
            "persons": built.persons,
            "leftOut": built.left_out.len(),
        }),
    )
    .await?;
    Ok(json_response(preview_json(&profile, &built, "run")?))
}

async fn export_file(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<ProfileQuery>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, RUNS).await?;
    require_step_up(&auth, &user).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let config = load_config(&mut conn).await?;
    let profile = pick_profile(&config.export_profiles, q.profile.as_deref())?;
    let detail = payable_detail(&mut conn, &id).await?;
    let departments = department_names(&mut conn).await?;
    let built = build(&detail, &profile, &options_of(&profile).account_kind, &departments);
    let encoded = engine::render_file(&profile, PAYOUT_EXPORT_SOURCES, &built.rows).map_err(export_failed)?;
    audit(
        &auth.db.pool,
        &user,
        "compensation.run-exported",
        json!({
            "runId": detail.run.id.to_string(),
            "number": detail.run.number,
            "profile": profile.key,
            "rows": built.rows.len(),
            "persons": built.persons,
            "leftOut": built.left_out.len(),
        }),
    )
    .await?;
    let filename = format!(
        "Auszahlung_{}_{}.{}",
        engine::safe_file_stem(&detail.run.number),
        engine::safe_file_stem(&profile.key),
        encoded.extension
    );
    Ok(with_left_out(
        documents::file_response(encoded.bytes, encoded.content_type, &filename, false),
        built.left_out.len(),
    ))
}

#[derive(Deserialize)]
struct PreviewBody {
    profile: Value,
}

/// Preview of an unsaved profile in the settings. Only made-up rows, never data of persons: the permission to manage
/// the settings is enough and no step-up is needed.
async fn preview_profile(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<PreviewBody>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    if !AuthState::can(&user, SETTINGS_MANAGE) && !AuthState::can(&user, CORE_SETTINGS_MANAGE) {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden"));
    }
    let mut issues = Vec::new();
    engine::validate_profiles(
        &json!([body.profile]),
        PAYOUT_EXPORT_SOURCES,
        forga_core::settings_defaults::PAYOUT_LOOKUP_KEYS,
        forga_core::settings_defaults::PAYOUT_PLACEHOLDERS,
        "profile",
        &mut issues,
    );
    if !issues.is_empty() {
        return Err(forga_core::error::validation_failed(Value::Array(issues)));
    }
    let profile: Profile = serde_json::from_value(body.profile)
        .map_err(|_| ForgaError::bad_request("compensation.exportProfileInvalid"))?;
    let built = Built { rows: sample_rows(&profile), persons: 2, left_out: vec![] };
    Ok(json_response(preview_json(&profile, &built, "synthetic")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn period_names_whole_periods_and_falls_back_to_dates() {
        assert_eq!(period_label("2026-01-01", "2026-06-30", true), "1. Halbjahr 2026");
        assert_eq!(period_label("2026-07-01", "2026-12-31", true), "2. Halbjahr 2026");
        assert_eq!(period_label("2026-07-01", "2026-12-31", false), "H2 2026");
        assert_eq!(period_label("2026-04-01", "2026-06-30", true), "2. Quartal 2026");
        assert_eq!(period_label("2026-05-01", "2026-05-31", true), "Mai 2026");
        assert_eq!(period_label("2026-01-01", "2026-12-31", true), "2026");
        assert_eq!(period_label("2026-02-01", "2026-07-31", true), "01.02.2026–31.07.2026");
        assert_eq!(period_label("2026-02-03", "2026-03-04", false), "2026-02-03–2026-03-04");
    }

    #[test]
    fn kind_labels_are_bilingual() {
        assert_eq!(kind_label("incidents", true), "Einsätze");
        assert_eq!(kind_label("incidents", false), "Incidents");
        assert_eq!(kind_label("unknown", true), "Sonstiges");
    }
}
