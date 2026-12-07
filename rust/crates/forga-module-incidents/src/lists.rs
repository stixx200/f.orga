//! Nest lists: compensation check/export, `GET incidents/me`, `GET incidents/persons/:id/assignments`.

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::documents::{self, StyledSheet, XLSX_CONTENT_TYPE};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_permission, require_user};
use forga_core::validate::berlin_day_start;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::access::{can_read, settings, READ};
use crate::compensation::{compute_compensation, effective_times, iso};
use crate::rules::overlaps;
use crate::units::get_unit;
use crate::report_value;

const SELF: &str = "incidents.self";
const COMPENSATION_EXPORT: &str = "incidents.compensation.export";
const PRIVACY_MANAGE: &str = "privacy.manage";

const RELEASED: &[&str] = &["released-compensation", "released-billing"];

const PERSONNEL_RULES: &[&str] = &[
    "no-personnel",
    "vehicle-missing",
    "personnel-overlap-incident",
    "personnel-overlap-other",
    "times-invalid",
    "working-hours-and-loss-of-earnings",
];

#[derive(Debug, Clone)]
pub(crate) struct AssignmentLine {
    report_id: String,
    incident_id: String,
    dispatch_number: String,
    alarm_keyword: String,
    report_number: String,
    report_department: String,
    status: String,
    person_id: Option<String>,
    name: String,
    person_department: String,
    from: String,
    to: String,
    standby: bool,
    compensation_hours: f64,
    compensation_amount: f64,
    breathing_minutes: i64,
}

#[derive(Debug, Clone)]
struct DutyLine {
    person_id: String,
    name: String,
    person_department: String,
    kind: String,
    from: String,
    to: String,
    days: i64,
    rate: Option<f64>,
    amount: f64,
}

#[derive(Debug, Deserialize)]
struct PeriodQuery {
    from: Option<String>,
    to: Option<String>,
    #[serde(rename = "includeUnreleased")]
    include_unreleased: Option<String>,
    lang: Option<String>,
}

#[derive(Debug, Deserialize)]
struct YearQuery {
    year: Option<String>,
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/incidents/compensation/check", get(compensation_check))
        .route("/api/incidents/compensation/export", get(compensation_export))
        .route("/api/incidents/me", get(my_incidents))
        .route(
            "/api/incidents/persons/{person_id}/assignments",
            get(person_assignments),
        )
        .with_state(auth)
}

fn iso_date(value: &str) -> bool {
    NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
}

fn berlin_day_after(date: &str) -> ApiResult<DateTime<Utc>> {
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .map_err(|_| ForgaError::bad_request("validation.failed"))?;
    let next = day
        .succ_opt()
        .ok_or_else(|| ForgaError::bad_request("validation.failed"))?;
    berlin_day_start(&next.format("%Y-%m-%d").to_string())
}

fn parse_period(from: &Option<String>, to: &Option<String>) -> ApiResult<(String, String)> {
    let mut issues = Vec::new();
    for (name, value) in [("from", from), ("to", to)] {
        match value.as_deref() {
            None => issues.push(json!({
                "expected": "string", "code": "invalid_type", "path": [name],
                "message": "Invalid input: expected string, received undefined",
            })),
            Some(v) if !iso_date(v) => issues.push(json!({
                "origin": "string", "code": "invalid_format", "format": "date", "path": [name],
                "message": "Invalid ISO date",
            })),
            _ => {}
        }
    }
    if !issues.is_empty() {
        return Err(forga_core::error::validation_failed(Value::Array(issues)));
    }
    Ok((from.clone().unwrap_or_default(), to.clone().unwrap_or_default()))
}

fn language(user: &AuthedUser, lang: Option<&str>) -> &'static str {
    match lang {
        Some("en") => "en",
        Some("de") => "de",
        _ if user.language == "en" => "en",
        _ => "de",
    }
}

fn year_of(query: &YearQuery) -> i32 {
    query
        .year
        .as_deref()
        .and_then(|y| y.parse().ok())
        .filter(|y| *y > 0)
        .unwrap_or_else(|| Utc::now().with_timezone(&Berlin).year())
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn wall_hours(from: &str, to: &str) -> f64 {
    match (
        DateTime::parse_from_rfc3339(from),
        DateTime::parse_from_rfc3339(to),
    ) {
        (Ok(a), Ok(b)) => (b.timestamp_millis() - a.timestamp_millis()) as f64 / 3_600_000.0,
        _ => 0.0,
    }
}

fn owner_name(
    department_id: Option<&str>,
    unit: Option<&str>,
    departments: &HashMap<String, String>,
    lang: &str,
) -> String {
    if let Some(id) = department_id {
        return departments.get(id).cloned().unwrap_or_default();
    }
    if let Some(u) = get_unit(unit) {
        return if lang == "en" {
            u.short_label.1
        } else {
            u.short_label.0
        }
        .to_string();
    }
    unit.unwrap_or("").to_string()
}

fn readable_report(user: &AuthedUser, department_id: Option<&str>, unit: Option<&str>) -> bool {
    can_read(user, department_id, unit)
}

async fn module_active(auth: &AuthState, module: &str) -> bool {
    sqlx::query_scalar::<_, bool>(r#"select active from core.module where id = $1"#)
        .bind(module)
        .fetch_optional(&auth.db.pool)
        .await
        .ok()
        .flatten()
        .unwrap_or(true)
}

async fn table_exists(auth: &AuthState, table: &str) -> bool {
    sqlx::query_scalar::<_, bool>(r#"select to_regclass($1) is not null"#)
        .bind(table)
        .fetch_one(&auth.db.pool)
        .await
        .unwrap_or(false)
}

async fn assert_not_restricted(auth: &AuthState, user: &AuthedUser, person_id: &str) -> ApiResult<()> {
    if !forga_core::privacy::is_restricted(&auth.db.pool, person_id).await?
        || AuthState::can(user, PRIVACY_MANAGE)
    {
        return Ok(());
    }
    if auth.step_up_blocks(user, PRIVACY_MANAGE).await? {
        return Err(
            ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled),
        );
    }
    Err(ForgaError::new(
        StatusCode::FORBIDDEN,
        "privacy.processingRestricted",
    ))
}

async fn department_names(auth: &AuthState) -> ApiResult<HashMap<String, String>> {
    let rows = sqlx::query(r#"select id::text as id, name from masterdata.department"#)
        .fetch_all(&auth.db.pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get::<String, _>("id"), r.get::<String, _>("name")))
        .collect())
}

async fn primary_departments_on(
    auth: &AuthState,
    person_ids: &[String],
    day: &str,
) -> ApiResult<HashMap<String, String>> {
    let ids: Vec<Uuid> = person_ids.iter().filter_map(|p| Uuid::parse_str(p).ok()).collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        r#"select person_id::text as person_id, department_id::text as department_id
           from masterdata.membership
           where person_id = any($1) and "from" <= $2::date and ("to" is null or "to" >= $2::date)
           order by "primary" desc, "from" asc"#,
    )
    .bind(&ids)
    .bind(day)
    .fetch_all(&auth.db.pool)
    .await?;
    let mut out = HashMap::new();
    for r in rows {
        out.entry(r.get::<String, _>("person_id"))
            .or_insert_with(|| r.get::<String, _>("department_id"));
    }
    Ok(out)
}

async fn person_names(auth: &AuthState, person_ids: &[String]) -> ApiResult<HashMap<String, String>> {
    let ids: Vec<Uuid> = person_ids.iter().filter_map(|p| Uuid::parse_str(p).ok()).collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        r#"select id::text as id, first_name, last_name from masterdata.person where id = any($1)"#,
    )
    .bind(&ids)
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.get::<String, _>("id"),
                format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
            )
        })
        .collect())
}

pub(crate) struct LoadOptions<'a> {
    released_only: bool,
    person_id: Option<&'a str>,
    language: &'a str,
    department_id: Option<&'a str>,
    without_restricted: bool,
}

/// Nest `AssignmentLines.load`.
pub(crate) async fn load_assignment_lines(
    auth: &AuthState,
    user: &AuthedUser,
    from: &str,
    to: &str,
    options: LoadOptions<'_>,
) -> ApiResult<Vec<AssignmentLine>> {
    let start = berlin_day_start(from)?;
    let end = berlin_day_after(to)?;
    let settings = settings(&auth.db.pool).await?;
    let departments = department_names(auth).await?;

    let keyword_kinds: HashMap<String, String> = sqlx::query(
        r#"select key, compensation_kind from incidents.alarm_keyword"#,
    )
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .map(|r| (r.get("key"), r.get("compensation_kind")))
    .collect();

    let report_rows = sqlx::query(
        r#"select r.id, r.incident_id, r.department_id, r.unit, r.number, r.status,
                  r.alarmed_at, r.returned_at, i.dispatch_number, i.alarm_keyword
           from incidents.report r
           join incidents.incident i on i.id = r.incident_id
           where r.alarmed_at >= $1 and r.alarmed_at < $2
           order by r.alarmed_at asc"#,
    )
    .bind(start)
    .bind(end)
    .fetch_all(&auth.db.pool)
    .await?;

    let mut reports = Vec::new();
    for r in &report_rows {
        let department_id: Option<String> = r.get("department_id");
        let unit: Option<String> = r.get("unit");
        if options.person_id.is_none() && !readable_report(user, department_id.as_deref(), unit.as_deref()) {
            continue;
        }
        if options.department_id.is_some_and(|d| department_id.as_deref() != Some(d)) {
            continue;
        }
        let status: String = r.get("status");
        if options.released_only && !RELEASED.contains(&status.as_str()) {
            continue;
        }
        reports.push(r);
    }
    if reports.is_empty() {
        return Ok(Vec::new());
    }

    let report_ids: Vec<Uuid> = reports.iter().map(|r| r.get("id")).collect();
    let personnel_rows = sqlx::query(
        r#"select id, report_id, person_id, guest_name, vehicle_id, standby_station_id,
                  "from", "to", during_working_hours, allowances, compensation_override, breathing_minutes
           from incidents.report_personnel
           where report_id = any($1)
           order by id"#,
    )
    .bind(&report_ids)
    .fetch_all(&auth.db.pool)
    .await?;

    let vehicle_rows = sqlx::query(
        r#"select report_id, vehicle_id, alarmed_at, returned_at
           from incidents.report_vehicle where report_id = any($1)"#,
    )
    .bind(&report_ids)
    .fetch_all(&auth.db.pool)
    .await?;
    let mut vehicle_times: HashMap<(Uuid, String), (Option<String>, Option<String>)> = HashMap::new();
    for v in vehicle_rows {
        vehicle_times.insert(
            (v.get("report_id"), v.get::<String, _>("vehicle_id")),
            (iso(v.get("alarmed_at")), iso(v.get("returned_at"))),
        );
    }

    let mut person_ids: Vec<String> = personnel_rows
        .iter()
        .filter_map(|p| p.get::<Option<String>, _>("person_id"))
        .collect();
    person_ids.sort();
    person_ids.dedup();
    let restricted: HashSet<String> = if options.without_restricted {
        forga_core::privacy::restricted_ids(&auth.db.pool, Some(&person_ids)).await?.into_iter().collect()
    } else {
        HashSet::new()
    };
    let names = person_names(auth, &person_ids).await?;
    let primaries = primary_departments_on(auth, &person_ids, to).await?;

    let mut by_report: HashMap<Uuid, Vec<&sqlx::postgres::PgRow>> = HashMap::new();
    for p in &personnel_rows {
        by_report.entry(p.get("report_id")).or_default().push(p);
    }

    let mut lines = Vec::new();
    for report in reports {
        let report_id: Uuid = report.get("id");
        let incident_id: Uuid = report.get("incident_id");
        let department_id: Option<String> = report.get("department_id");
        let unit: Option<String> = report.get("unit");
        let report_alarmed = iso_req(report.get("alarmed_at"));
        let report_returned = iso_req(report.get("returned_at"));
        let alarm_keyword: String = report.get("alarm_keyword");
        let kind = keyword_kinds
            .get(&alarm_keyword)
            .map(String::as_str)
            .unwrap_or("incident");
        let report_department = owner_name(
            department_id.as_deref(),
            unit.as_deref(),
            &departments,
            options.language,
        );

        for p in by_report.get(&report_id).into_iter().flatten() {
            let person_id: Option<String> = p.get("person_id");
            if let Some(wanted) = options.person_id {
                if person_id.as_deref() != Some(wanted) {
                    continue;
                }
            }
            if person_id.as_ref().is_some_and(|id| restricted.contains(id)) {
                continue;
            }
            let vehicle_id: Option<String> = p.get("vehicle_id");
            let standby: Option<String> = p.get("standby_station_id");
            let vehicle = if standby.is_some() {
                None
            } else {
                vehicle_id
                    .as_ref()
                    .and_then(|vid| vehicle_times.get(&(report_id, vid.clone())).cloned())
            };
            let (from, to_time) = effective_times(
                iso(p.get("from")),
                iso(p.get("to")),
                &report_alarmed,
                &report_returned,
                vehicle,
            );
            let allowances: Value = p.get("allowances");
            let allowance_keys: Vec<String> = allowances
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let override_val: Option<Value> = p.get("compensation_override");
            let override_pair = override_val.as_ref().and_then(|o| {
                Some((
                    o.get("amount")?.as_f64()?,
                    o.get("reason")?.as_str()?.to_string(),
                ))
            });
            let during_working_hours: bool = p.get("during_working_hours");
            let comp = compute_compensation(
                &from,
                &to_time,
                person_id.is_none(),
                standby.is_some(),
                during_working_hours,
                &allowance_keys,
                override_pair,
                &settings,
                kind,
            );
            let name = match &person_id {
                Some(id) => names.get(id).cloned().unwrap_or_else(|| id.clone()),
                None => p.get::<String, _>("guest_name"),
            };
            let person_department = person_id
                .as_ref()
                .and_then(|id| primaries.get(id))
                .and_then(|dept| departments.get(dept))
                .cloned()
                .unwrap_or_default();
            lines.push(AssignmentLine {
                report_id: report_id.to_string(),
                incident_id: incident_id.to_string(),
                dispatch_number: report.get("dispatch_number"),
                alarm_keyword: alarm_keyword.clone(),
                report_number: report.get("number"),
                report_department: report_department.clone(),
                status: report.get("status"),
                person_id,
                name,
                person_department,
                from,
                to: to_time,
                standby: standby.is_some(),
                compensation_hours: comp.hours,
                compensation_amount: comp.amount,
                breathing_minutes: p.get::<Option<i32>, _>("breathing_minutes").unwrap_or(0) as i64,
            });
        }
    }
    Ok(lines)
}

fn iso_req(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn to_person_assignment(line: &AssignmentLine) -> Value {
    json!({
        "reportId": line.report_id,
        "incidentId": line.incident_id,
        "dispatchNumber": line.dispatch_number,
        "alarmKeyword": line.alarm_keyword,
        "department": line.report_department,
        "status": line.status,
        "from": line.from,
        "to": line.to,
        "standby": line.standby,
        "hours": line.compensation_hours,
        "amount": line.compensation_amount,
    })
}

async fn my_incidents(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<YearQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, SELF).await?;
    let Some(person_id) = user.person_id.clone() else {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "incidents.noPerson"));
    };
    let year = year_of(&query);
    let from = format!("{year}-01-01");
    let to = format!("{year}-12-31");
    let lines = load_assignment_lines(
        &auth,
        &user,
        &from,
        &to,
        LoadOptions {
            released_only: false,
            person_id: Some(&person_id),
            language: language(&user, None),
            department_id: None,
            without_restricted: false,
        },
    )
    .await?;
    let incidents = lines
        .iter()
        .map(|l| l.incident_id.as_str())
        .collect::<HashSet<_>>()
        .len();
    let hours = (lines.iter().map(|l| wall_hours(&l.from, &l.to)).sum::<f64>() * 10.0).round() / 10.0;
    let assignments: Vec<Value> = lines.iter().rev().map(to_person_assignment).collect();
    Ok(Json(json!({
        "year": year,
        "incidents": incidents,
        "hours": hours,
        "assignments": assignments,
    })))
}

async fn person_assignments(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(person_id): Path<String>,
    Query(query): Query<YearQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    assert_not_restricted(&auth, &user, &person_id).await?;
    let year = year_of(&query);
    let from = format!("{year}-01-01");
    let to = format!("{year}-12-31");
    let lines = load_assignment_lines(
        &auth,
        &user,
        &from,
        &to,
        LoadOptions {
            released_only: false,
            person_id: None,
            language: language(&user, None),
            department_id: None,
            without_restricted: false,
        },
    )
    .await?;
    let assignments: Vec<Value> = lines
        .iter()
        .filter(|l| l.person_id.as_deref() == Some(person_id.as_str()))
        .rev()
        .map(to_person_assignment)
        .collect();
    Ok(Json(json!(assignments)))
}

async fn compensation_check(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<PeriodQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, COMPENSATION_EXPORT).await?;
    let (from, to) = parse_period(&query.from, &query.to)?;
    Ok(Json(run_check(&auth, &user, &from, &to).await?))
}

async fn run_check(auth: &AuthState, user: &AuthedUser, from: &str, to: &str) -> ApiResult<Value> {
    let start = berlin_day_start(from)?;
    let end = berlin_day_after(to)?;
    let departments = department_names(auth).await?;
    let lang = language(user, None);
    let incident_settings = settings(&auth.db.pool).await?;
    let keyword_kinds: HashMap<String, String> = sqlx::query(
        r#"select key, compensation_kind from incidents.alarm_keyword"#,
    )
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .map(|r| (r.get("key"), r.get("compensation_kind")))
    .collect();

    let report_rows = sqlx::query(
        r#"select r.id, r.department_id, r.unit, r.number, r.status, r.alarmed_at,
                  i.dispatch_number, i.alarm_keyword
           from incidents.report r
           join incidents.incident i on i.id = r.incident_id
           where r.alarmed_at >= $1 and r.alarmed_at < $2
           order by r.alarmed_at asc"#,
    )
    .bind(start)
    .bind(end)
    .fetch_all(&auth.db.pool)
    .await?;

    let mut problems: Vec<Value> = Vec::new();
    let mut reports_checked = 0i64;
    let mut reports_released = 0i64;

    for r in report_rows {
        let department_id: Option<String> = r.get("department_id");
        let unit: Option<String> = r.get("unit");
        if !readable_report(user, department_id.as_deref(), unit.as_deref()) {
            continue;
        }
        reports_checked += 1;
        let status: String = r.get("status");
        if status.starts_with("released") {
            reports_released += 1;
        }
        let report_id: Uuid = r.get("id");
        let base = json!({
            "reportId": report_id.to_string(),
            "dispatchNumber": r.get::<String, _>("dispatch_number"),
            "alarmedAt": iso_req(r.get("alarmed_at")),
            "department": owner_name(department_id.as_deref(), unit.as_deref(), &departments, lang),
            "reportNumber": r.get::<String, _>("number"),
            "status": status,
        });
        if !status.starts_with("released") {
            let mut problem = base.clone();
            if let Some(obj) = problem.as_object_mut() {
                obj.insert("code".into(), json!("not-released"));
                obj.insert("person".into(), Value::Null);
            }
            problems.push(problem);
        }

        let dto = report_value(auth, report_id, None).await?;
        for finding in dto
            .get("findings")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let rule = finding.get("rule").and_then(Value::as_str).unwrap_or("");
            if !PERSONNEL_RULES.contains(&rule) {
                continue;
            }
            let person = finding
                .get("params")
                .and_then(|p| p.get("person"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let mut problem = base.clone();
            if let Some(obj) = problem.as_object_mut() {
                obj.insert("code".into(), json!(rule));
                obj.insert("person".into(), json!(person));
            }
            problems.push(problem);
        }

        let alarm_keyword: String = r.get("alarm_keyword");
        let kind = keyword_kinds
            .get(&alarm_keyword)
            .map(String::as_str)
            .unwrap_or("incident");
        let personnel = dto
            .get("personnel")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for p in personnel {
            let person_id = p.get("personId").and_then(Value::as_str);
            let Some(person_id) = person_id else { continue };
            if p.get("duringWorkingHours").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let from = p.get("from").and_then(Value::as_str).unwrap_or("");
            let to_time = p.get("to").and_then(Value::as_str).unwrap_or("");
            let allowances: Vec<String> = p
                .get("allowances")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let override_pair = p.get("compensationOverride").and_then(|o| {
                Some((
                    o.get("amount")?.as_f64()?,
                    o.get("reason")?.as_str()?.to_string(),
                ))
            });
            let standby = p.get("standbyStationId").and_then(Value::as_str).is_some();
            let comp = compute_compensation(
                from,
                to_time,
                false,
                standby,
                false,
                &allowances,
                override_pair,
                &incident_settings,
                kind,
            );
            if comp.amount == 0.0 && !comp.overridden {
                let pid = person_id.to_string();
                let names = person_names(auth, &[pid.clone()]).await?;
                let label = names.get(&pid).cloned().unwrap_or(pid);
                let mut problem = base.clone();
                if let Some(obj) = problem.as_object_mut() {
                    obj.insert("code".into(), json!("zero-amount"));
                    obj.insert("person".into(), json!(label));
                }
                problems.push(problem);
            }
        }
    }

    Ok(json!({
        "from": from,
        "to": to,
        "reportsChecked": reports_checked,
        "reportsReleased": reports_released,
        "problems": problems,
    }))
}

async fn compensation_export(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<PeriodQuery>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, COMPENSATION_EXPORT).await?;
    let (from, to) = parse_period(&query.from, &query.to)?;
    let include_unreleased = query.include_unreleased.as_deref() == Some("true");
    let lang = language(&user, query.lang.as_deref());
    let lines = load_assignment_lines(
        &auth,
        &user,
        &from,
        &to,
        LoadOptions {
            released_only: !include_unreleased,
            person_id: None,
            language: lang,
        department_id: None,
        without_restricted: false,
        },
    )
    .await?;
    let brigade = brigade_name(&auth).await?;
    let duties = load_duties(&auth, &from, &to, lang).await?;
    let check = run_check(&auth, &user, &from, &to).await?;
    let problems = check
        .get("problems")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let bytes = build_workbook(&lines, &duties, &from, &to, lang, &brigade, &problems)?;
    auth.audit(
        "incidents.compensation-exported",
        json!({ "from": from, "to": to, "lines": lines.len() }),
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok(documents::file_response(
        bytes,
        XLSX_CONTENT_TYPE,
        &format!("Entschaedigung_{from}_{to}.xlsx"),
        false,
    ))
}

async fn brigade_name(auth: &AuthState) -> ApiResult<String> {
    let value: Option<Value> =
        sqlx::query_scalar(r#"select value from core.setting where section = 'brigade'"#)
            .fetch_optional(&auth.db.pool)
            .await?;
    Ok(value
        .as_ref()
        .and_then(|v| v.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string())
}

/// Nest `DutyRoster.startingIn` when the duty-officer module is active.
async fn load_duties(auth: &AuthState, from: &str, to: &str, lang: &str) -> ApiResult<Vec<DutyLine>> {
    if !module_active(auth, "duty-officer").await
        || !table_exists(auth, "duty_officer.duty_assignment").await
    {
        return Ok(Vec::new());
    }
    let start = berlin_day_start(from)?;
    let end = berlin_day_after(to)?;
    let kinds_value: Option<Value> = sqlx::query_scalar(
        r#"select value from core.setting where section = 'duty-officer.general'"#,
    )
    .fetch_optional(&auth.db.pool)
    .await?;
    let kinds = kinds_value
        .as_ref()
        .and_then(|v| v.get("dutyKinds"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let rows = sqlx::query(
        r#"select person_id, kind, "from", "to"
           from duty_officer.duty_assignment
           where "from" >= $1 and "from" < $2
           order by "from" asc"#,
    )
    .bind(start)
    .bind(end)
    .fetch_all(&auth.db.pool)
    .await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }

    let person_ids: Vec<String> = rows
        .iter()
        .map(|r| r.get::<String, _>("person_id"))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let names = person_names(auth, &person_ids).await?;
    let departments = department_names(auth).await?;
    let primaries = primary_departments_on(auth, &person_ids, to).await?;

    let mut duties = Vec::new();
    for r in rows {
        let person_id: String = r.get("person_id");
        let kind_key: String = r.get("kind");
        let from_ts: DateTime<Utc> = r.get("from");
        let to_ts: DateTime<Utc> = r.get("to");
        let from_iso = iso_req(from_ts);
        let to_iso = iso_req(to_ts);
        let kind = kinds.iter().find(|k| k.get("key").and_then(Value::as_str) == Some(kind_key.as_str()));
        let kind_name = kind
            .and_then(|k| k.get("name"))
            .and_then(|n| n.get(lang).or_else(|| n.get("de")))
            .and_then(Value::as_str)
            .unwrap_or(&kind_key)
            .to_string();
        let unit = kind
            .and_then(|k| k.get("unit"))
            .and_then(Value::as_str)
            .unwrap_or("full-day");
        let rates = kind
            .and_then(|k| k.get("rates"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let days = duty_days(&from_iso, &to_iso, unit);
        let rate = duty_rate(&rates, &from_iso);
        let amount = round2(days as f64 * rate.unwrap_or(0.0));
        let person_department = primaries
            .get(&person_id)
            .and_then(|d| departments.get(d))
            .cloned()
            .unwrap_or_default();
        duties.push(DutyLine {
            person_id: person_id.clone(),
            name: names.get(&person_id).cloned().unwrap_or(person_id),
            person_department,
            kind: kind_name,
            from: from_iso,
            to: to_iso,
            days,
            rate,
            amount,
        });
    }
    Ok(duties)
}

fn duty_days(from: &str, to: &str, unit: &str) -> i64 {
    let (Some(a), Some(b)) = (
        DateTime::parse_from_rfc3339(from).ok(),
        DateTime::parse_from_rfc3339(to).ok(),
    ) else {
        return 0;
    };
    let ms = b.timestamp_millis() - a.timestamp_millis();
    if ms <= 0 {
        return 0;
    }
    match unit {
        "started-day" => ((ms as f64) / 86_400_000.0).ceil() as i64,
        "midnight" => midnight_days(from, to),
        _ => ms / 86_400_000,
    }
}

fn midnight_days(from: &str, to: &str) -> i64 {
    let (Ok(a), Ok(b)) = (
        DateTime::parse_from_rfc3339(from),
        DateTime::parse_from_rfc3339(to),
    ) else {
        return 0;
    };
    let a = a.with_timezone(&Utc);
    let b = b.with_timezone(&Utc);
    if b <= a {
        return 0;
    }
    let first = a.with_timezone(&Berlin).date_naive();
    let last = b.with_timezone(&Berlin).date_naive();
    let dates = (last - first).num_days() + 1;
    let at_midnight = |dt: DateTime<Utc>| {
        let local = dt.with_timezone(&Berlin);
        local.time().hour() == 0 && local.time().minute() == 0 && local.time().second() == 0
    };
    (dates - if at_midnight(a) { 0 } else { 1 } - if at_midnight(b) { 1 } else { 0 }).max(0)
}

fn duty_rate(rates: &[Value], from: &str) -> Option<f64> {
    let date = DateTime::parse_from_rfc3339(from)
        .ok()
        .map(|d| {
            d.with_timezone(&Berlin)
                .date_naive()
                .format("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_else(|| from.chars().take(10).collect());
    let mut applicable: Vec<&Value> = rates
        .iter()
        .filter(|r| {
            r.get("validFrom")
                .and_then(Value::as_str)
                .map(|vf| vf <= date.as_str())
                .unwrap_or(false)
        })
        .collect();
    applicable.sort_by(|a, b| {
        let va = a.get("validFrom").and_then(Value::as_str).unwrap_or("");
        let vb = b.get("validFrom").and_then(Value::as_str).unwrap_or("");
        vb.cmp(va)
    });
    applicable
        .first()
        .and_then(|r| r.get("amountPerDay").and_then(Value::as_f64))
}

fn problem_text(code: &str, lang: &str) -> String {
    let (de, en) = match code {
        "not-released" => (
            "Bericht nicht freigegeben (fehlt in der Auszahlung)",
            "Report not released (missing from payout)",
        ),
        "zero-amount" => (
            "Kein Betrag (Stundensatz oder Zeit fehlt)",
            "No amount (rate or time missing)",
        ),
        "no-personnel" => ("Kein Personal eingetragen", "No personnel"),
        "vehicle-missing" => (
            "Kein Fahrzeug und keine Bereitschaft",
            "No vehicle and no standby",
        ),
        "personnel-overlap-incident" => (
            "Person doppelt im selben Einsatz",
            "Person twice in the same incident",
        ),
        "personnel-overlap-other" => (
            "Überschneidung mit anderem Einsatz",
            "Overlap with another incident",
        ),
        "times-invalid" => (
            "Zeit fehlt oder Ende vor Beginn",
            "Time missing or end before begin",
        ),
        "working-hours-and-loss-of-earnings" => (
            "Arbeitszeit und Verdienstausfall zugleich",
            "Working hours and loss of earnings together",
        ),
        other => return other.to_string(),
    };
    if lang == "en" { en } else { de }.to_string()
}

fn format_date(value: &str, lang: &str) -> String {
    if lang == "en" {
        value.to_string()
    } else if let Ok(d) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        d.format("%d.%m.%Y").to_string()
    } else {
        value.to_string()
    }
}

fn format_date_time(iso: &str, lang: &str) -> String {
    let Ok(dt) = DateTime::parse_from_rfc3339(iso) else {
        return iso.to_string();
    };
    let local = dt.with_timezone(&Berlin);
    if lang == "en" {
        // Nest en-GB medium+short, approximate.
        local.format("%d %b %Y, %H:%M").to_string()
    } else {
        local.format("%d.%m.%Y, %H:%M").to_string()
    }
}

fn format_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn build_workbook(
    lines: &[AssignmentLine],
    duties: &[DutyLine],
    from: &str,
    to: &str,
    lang: &str,
    brigade: &str,
    problems: &[Value],
) -> ApiResult<Vec<u8>> {
    let sheets_names = if lang == "en" {
        (
            "Amount per person",
            "Total per department",
            "Assignments",
            "Duty officer services",
            "Notes",
            "Overlaps",
        )
    } else {
        (
            "Betrag pro Person",
            "Summe je Abteilung",
            "Einsätze",
            "EvD-Dienste",
            "Hinweise",
            "Überschneidungen",
        )
    };
    let h = if lang == "en" {
        [
            "Department", "Name", "Incidents", "Hours", "Amount (€)", "Persons", "Begin", "End",
            "Dispatch no.", "Keyword", "Report", "Status", "Note", "Overlaps with", "TOTAL",
            "Period", "Created on", "Service", "Days", "Rate (€)", "Duty officer services",
        ]
    } else {
        [
            "Abteilung", "Name", "Einsätze", "Stunden", "Betrag (€)", "Personen", "Beginn", "Ende",
            "Leitstellen-Nr.", "Stichwort", "Bericht", "Status", "Hinweis", "Überschneidet mit",
            "GESAMT", "Zeitraum", "Erstellt am", "Dienst", "Tage", "Satz (€)", "EvD-Dienste",
        ]
    };
    let created = format_date_time(&Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true), lang);
    let subtitle = format!(
        "{} · {} {} – {} · {} {}",
        brigade,
        h[15],
        format_date(from, lang),
        format_date(to, lang),
        h[16],
        created
    );

    let persons: Vec<&AssignmentLine> = lines.iter().filter(|l| l.person_id.is_some()).collect();
    let mut by_person: HashMap<String, Vec<&AssignmentLine>> = HashMap::new();
    for line in &persons {
        if let Some(pid) = &line.person_id {
            by_person.entry(pid.clone()).or_default().push(line);
        }
    }

    #[derive(Default)]
    struct PersonTotal {
        department: String,
        name: String,
        incidents: usize,
        hours: f64,
        duties: f64,
        amount: f64,
    }
    let mut totals: HashMap<String, PersonTotal> = HashMap::new();
    for (person_id, list) in &by_person {
        let first = list[0];
        totals.insert(
            person_id.clone(),
            PersonTotal {
                department: first.person_department.clone(),
                name: first.name.clone(),
                incidents: list
                    .iter()
                    .map(|l| l.incident_id.as_str())
                    .collect::<HashSet<_>>()
                    .len(),
                hours: list.iter().map(|l| l.compensation_hours).sum(),
                duties: 0.0,
                amount: list.iter().map(|l| l.compensation_amount).sum(),
            },
        );
    }
    for duty in duties {
        let entry = totals.entry(duty.person_id.clone()).or_insert_with(|| PersonTotal {
            department: duty.person_department.clone(),
            name: duty.name.clone(),
            ..Default::default()
        });
        entry.duties += duty.amount;
        entry.amount += duty.amount;
    }
    let mut person_rows: Vec<Vec<String>> = totals
        .values()
        .map(|t| {
            vec![
                t.department.clone(),
                t.name.clone(),
                format_number(t.incidents as f64),
                format_number(round2(t.hours)),
                format_number(round2(t.duties)),
                format_number(round2(t.amount)),
            ]
        })
        .collect();
    person_rows.sort_by(|a, b| a[0].cmp(&b[0]).then(a[1].cmp(&b[1])));
    let sum_of = |idx: usize| {
        round2(
            person_rows
                .iter()
                .filter_map(|r| r.get(idx).and_then(|s| s.parse::<f64>().ok()))
                .sum(),
        )
    };
    person_rows.push(vec![
        String::new(),
        h[14].to_string(),
        String::new(),
        format_number(sum_of(3)),
        format_number(sum_of(4)),
        format_number(sum_of(5)),
    ]);

    let mut by_department: HashMap<String, Vec<&AssignmentLine>> = HashMap::new();
    for line in &persons {
        by_department
            .entry(line.report_department.clone())
            .or_default()
            .push(line);
    }
    let mut department_rows: Vec<Vec<String>> = by_department
        .iter()
        .map(|(department, list)| {
            vec![
                department.clone(),
                format_number(
                    list.iter()
                        .filter_map(|l| l.person_id.as_deref())
                        .collect::<HashSet<_>>()
                        .len() as f64,
                ),
                format_number(
                    list.iter()
                        .map(|l| l.incident_id.as_str())
                        .collect::<HashSet<_>>()
                        .len() as f64,
                ),
                format_number(round2(list.iter().map(|l| l.compensation_amount).sum())),
            ]
        })
        .collect();
    department_rows.sort_by(|a, b| a[0].cmp(&b[0]));
    department_rows.push(vec![
        h[14].to_string(),
        format_number(
            persons
                .iter()
                .filter_map(|l| l.person_id.as_deref())
                .collect::<HashSet<_>>()
                .len() as f64,
        ),
        format_number(
            persons
                .iter()
                .map(|l| l.incident_id.as_str())
                .collect::<HashSet<_>>()
                .len() as f64,
        ),
        format_number(round2(persons.iter().map(|l| l.compensation_amount).sum())),
    ]);

    let assignment_rows: Vec<Vec<String>> = lines
        .iter()
        .map(|l| {
            vec![
                l.report_department.clone(),
                l.name.clone(),
                format_date_time(&l.from, lang),
                format_date_time(&l.to, lang),
                l.dispatch_number.clone(),
                l.alarm_keyword.clone(),
                l.report_number.clone(),
                format_number(l.compensation_hours),
                format_number(l.compensation_amount),
                l.status.clone(),
            ]
        })
        .collect();

    let duty_rows: Vec<Vec<String>> = duties
        .iter()
        .map(|d| {
            vec![
                d.person_department.clone(),
                d.name.clone(),
                d.kind.clone(),
                format_date_time(&d.from, lang),
                format_date_time(&d.to, lang),
                format_number(d.days as f64),
                d.rate.map(format_number).unwrap_or_default(),
                format_number(d.amount),
            ]
        })
        .collect();

    let problem_rows: Vec<Vec<String>> = problems
        .iter()
        .map(|p| {
            vec![
                problem_text(p.get("code").and_then(Value::as_str).unwrap_or(""), lang),
                p.get("person")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                format_date_time(p.get("alarmedAt").and_then(Value::as_str).unwrap_or(""), lang),
                p.get("dispatchNumber")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                format!(
                    "{} {}",
                    p.get("department").and_then(Value::as_str).unwrap_or(""),
                    p.get("reportNumber").and_then(Value::as_str).unwrap_or("")
                ),
            ]
        })
        .collect();

    let mut overlap_rows: Vec<Vec<String>> = Vec::new();
    for list in by_person.values() {
        let mut sorted: Vec<&&AssignmentLine> = list
            .iter()
            .filter(|l| wall_hours(&l.from, &l.to) <= 24.0)
            .collect();
        sorted.sort_by(|a, b| a.from.cmp(&b.from));
        for i in 0..sorted.len() {
            for j in (i + 1)..sorted.len() {
                if sorted[i].incident_id != sorted[j].incident_id
                    && overlaps(&sorted[i].from, &sorted[i].to, &sorted[j].from, &sorted[j].to)
                {
                    overlap_rows.push(vec![
                        sorted[i].name.clone(),
                        format_date_time(&sorted[i].from, lang),
                        sorted[i].dispatch_number.clone(),
                        format!(
                            "{} ({})",
                            sorted[j].dispatch_number,
                            format_date_time(&sorted[j].from, lang)
                        ),
                    ]);
                }
            }
        }
    }

    let mut sheets = [
        StyledSheet {
            name: sheets_names.0.into(),
            title: sheets_names.0.into(),
            subtitle: subtitle.clone(),
            headers: vec![
                h[0].into(),
                h[1].into(),
                h[2].into(),
                h[3].into(),
                h[20].into(),
                h[4].into(),
            ],
            rows: person_rows,
            widths: vec![26.0, 30.0, 12.0, 12.0, 16.0, 14.0],
            purpose: None,
            footer: None, numeric: Vec::new() },
        StyledSheet {
            name: sheets_names.1.into(),
            title: sheets_names.1.into(),
            subtitle: subtitle.clone(),
            headers: vec![h[0].into(), h[5].into(), h[2].into(), h[4].into()],
            rows: department_rows,
            widths: vec![30.0, 12.0, 12.0, 14.0],
            purpose: None,
            footer: None, numeric: Vec::new() },
        StyledSheet {
            name: sheets_names.2.into(),
            title: sheets_names.2.into(),
            subtitle: subtitle.clone(),
            headers: vec![
                h[0].into(),
                h[1].into(),
                h[6].into(),
                h[7].into(),
                h[8].into(),
                h[9].into(),
                h[10].into(),
                h[3].into(),
                h[4].into(),
                h[11].into(),
            ],
            rows: assignment_rows,
            widths: vec![22.0, 26.0, 18.0, 18.0, 16.0, 16.0, 10.0, 10.0, 12.0, 22.0],
            purpose: None,
            footer: None, numeric: Vec::new() },
        StyledSheet {
            name: sheets_names.3.into(),
            title: sheets_names.3.into(),
            subtitle: subtitle.clone(),
            headers: vec![
                h[0].into(),
                h[1].into(),
                h[17].into(),
                h[6].into(),
                h[7].into(),
                h[18].into(),
                h[19].into(),
                h[4].into(),
            ],
            rows: duty_rows,
            widths: vec![22.0, 26.0, 28.0, 18.0, 18.0, 8.0, 10.0, 12.0],
            purpose: None,
            footer: None, numeric: Vec::new() },
        StyledSheet {
            name: sheets_names.4.into(),
            title: sheets_names.4.into(),
            subtitle: subtitle.clone(),
            headers: vec![
                h[12].into(),
                h[1].into(),
                h[6].into(),
                h[8].into(),
                h[10].into(),
            ],
            rows: problem_rows,
            widths: vec![46.0, 26.0, 18.0, 16.0, 26.0],
            purpose: None,
            footer: None, numeric: Vec::new() },
        StyledSheet {
            name: sheets_names.5.into(),
            title: sheets_names.5.into(),
            subtitle,
            headers: vec![h[1].into(), h[6].into(), h[8].into(), h[13].into()],
            rows: overlap_rows,
            widths: vec![26.0, 18.0, 16.0, 34.0],
            purpose: None,
            footer: None, numeric: Vec::new() },
    ];

    for sheet in sheets.iter_mut() {
        sheet.mark_numbers();
    }
    documents::render_styled_workbook(&sheets).map_err(|err| {
        tracing::error!(?err, "compensation workbook failed");
        ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error")
    })
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn line_hours(line: &AssignmentLine) -> f64 {
    let ms = |t: &str| DateTime::parse_from_rfc3339(t).map(|d| d.timestamp_millis()).unwrap_or(0);
    (ms(&line.to) - ms(&line.from)) as f64 / 3_600_000.0
}

/// Nest `incidents.per-department` rows.
pub(crate) async fn per_department_rows(
    auth: &AuthState,
    user: &AuthedUser,
    from: &str,
    to: &str,
    language: &str,
) -> ApiResult<Vec<Value>> {
    let lines = load_assignment_lines(
        auth,
        user,
        from,
        to,
        LoadOptions { released_only: false, person_id: None, language, department_id: None, without_restricted: false },
    )
    .await?;
    let primary: HashMap<String, bool> = sqlx::query("select id::text as id, \"primary\" from incidents.report where id::text = any($1)")
        .bind(lines.iter().map(|l| l.report_id.clone()).collect::<HashSet<_>>().into_iter().collect::<Vec<_>>())
        .fetch_all(&auth.db.pool)
        .await?
        .into_iter()
        .map(|r| (r.get("id"), r.get("primary")))
        .collect();
    // Insertion order of departments like the Nest Map; sorted afterwards.
    let mut order: Vec<String> = Vec::new();
    let mut by_department: HashMap<String, Vec<&AssignmentLine>> = HashMap::new();
    for line in &lines {
        if !by_department.contains_key(&line.report_department) {
            order.push(line.report_department.clone());
        }
        by_department.entry(line.report_department.clone()).or_default().push(line);
    }
    let mut rows: Vec<Value> = order
        .into_iter()
        .map(|department| {
            let list = &by_department[&department];
            let reports: HashSet<&String> = list.iter().map(|l| &l.report_id).collect();
            json!({
                "department": department,
                "reports": reports.len(),
                "primary": reports.iter().filter(|id| primary.get(**id).copied().unwrap_or(false)).count(),
                "persons": list.len(),
                "hours": round1(list.iter().map(|l| line_hours(l)).sum()),
            })
        })
        .collect();
    rows.sort_by(|a, b| {
        forga_core::collation::locale_compare(
            a["department"].as_str().unwrap_or(""),
            b["department"].as_str().unwrap_or(""),
        )
    });
    Ok(rows)
}

/// Nest `incidents.hours-per-person` rows and the person IDs for the read log.
pub(crate) async fn hours_per_person_rows(
    auth: &AuthState,
    user: &AuthedUser,
    from: &str,
    to: &str,
    department_id: Option<&str>,
    language: &str,
) -> ApiResult<(Vec<Value>, Vec<String>)> {
    let lines = load_assignment_lines(
        auth,
        user,
        from,
        to,
        LoadOptions { released_only: false, person_id: None, language, department_id, without_restricted: true },
    )
    .await?;
    let mut order: Vec<String> = Vec::new();
    let mut by_person: HashMap<String, Vec<&AssignmentLine>> = HashMap::new();
    for line in lines.iter().filter(|l| l.person_id.is_some()) {
        let id = line.person_id.clone().unwrap_or_default();
        if !by_person.contains_key(&id) {
            order.push(id.clone());
        }
        by_person.entry(id).or_default().push(line);
    }
    let mut rows: Vec<(f64, String, Value)> = order
        .iter()
        .map(|id| {
            let list = &by_person[id];
            let hours = round1(list.iter().map(|l| line_hours(l)).sum());
            let incidents: HashSet<&String> = list.iter().map(|l| &l.incident_id).collect();
            (
                hours,
                list[0].name.clone(),
                json!({
                    "name": list[0].name,
                    "department": list[0].person_department,
                    "incidents": incidents.len(),
                    "hours": hours,
                    "standby": list.iter().filter(|l| l.standby).count(),
                    "breathing": list.iter().map(|l| l.breathing_minutes).sum::<i64>(),
                }),
            )
        })
        .collect();
    rows.sort_by(|a, b| {
        b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| forga_core::collation::locale_compare(&a.1, &b.1))
    });
    Ok((rows.into_iter().map(|r| r.2).collect(), order))
}
