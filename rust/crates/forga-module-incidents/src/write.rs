//! Incident and report write routes (Nest `IncidentsController` / `ReportsService`): create, change and delete
//! incidents and reports, statistics, costs, retention, the report workflow (submit, return, release, unlock, take
//! over), revisions, authors and the lookups the editor needs (matches, authors, previous crew).
//!
//! Every change runs in one transaction and writes `core.history` entries for the historized entities (incident,
//! report and its children) with `forga_core::history`; audit entries (`core.audit`) follow after the commit like
//! Nest `Audit.log`.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::access::{assert_version, can_in, forbidden, grant, is_brigade, Grant};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor, HistoryParent};
use forga_core::mail::{self, Mail};
use forga_core::notifications;
use forga_core::validate::{invalid, parse_body};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::access::{
    actor, assert_not_led, assert_write, bad, can_review, can_see_injuries, conflict, covers, forbidden_any,
    forbidden_code, incident_owner, incident_reports, incident_visible, load_report, may_change_after_release, may_mark_retention, needs_step_up,
    settings, statistics_access, statistics_required, ReportRow, StatisticsAccess, COSTS, DELETE_REPORT, READ, RELEASE, REVIEW, UNLOCK,
    WRITE,
};
use crate::content::{
    delete_children, iso, not_found, normalized, save_report, Content, AGENCY, CHILD_RENAMES, PARTY, PERSONNEL, REPORT,
    REPORT_RENAMES, VEHICLE,
};
use crate::events;
use crate::units::{active_units, get_unit, Unit, UNITS};
use crate::{incident_value, report_value};

const INCIDENT: &str = "incidents.incident";

/// Nest never sets these on creation (`undefined`), so the first history entry does not list them.
const INCIDENT_UNSET: &[&str] = &["chargeable", "chargeableReason", "notes", "statistics", "statisticsExcluded", "statisticsExcludedReason", "retentionSpecial", "anonymizedAt"];
const REPORT_UNSET: &[&str] = &[
    "status",
    "locked",
    "lockedBy",
    "lockedAt",
    "returnComment",
    "departedAt",
    "arrivedAt",
    "endedAt",
    "situation",
    "actions",
    "cause",
    "incidentCommander",
    "equipment",
    "managedBy",
];

const MAIN_TYPES: &[&str] = &["fire", "technical-assistance", "false-alarm", "other"];
const FIRE_SIZES: &[&str] = &["small-a", "small-b", "medium", "large"];
const TECHNICAL_CATEGORIES: &[&str] = &[
    "rescue-persons",
    "hazardous-materials",
    "oil-trace",
    "animal-rescue",
    "insects",
    "flood-weather",
    "storm",
    "other",
];
const FALSE_ALARM_TYPES: &[&str] = &["good-faith", "malicious", "fire-alarm-system"];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/incidents/incidents", post(create_incident))
        .route("/api/incidents/incidents/matches", get(matches))
        .route("/api/incidents/authors", get(authors))
        .route("/api/incidents/incidents/{id}", put(update_incident).delete(delete_incident))
        .route("/api/incidents/incidents/{id}/statistics", put(update_statistics))
        .route("/api/incidents/incidents/{id}/retention", put(update_retention))
        .route("/api/incidents/incidents/{id}/costs", put(update_costs))
        .route("/api/incidents/incidents/{id}/reports", post(add_report))
        .route("/api/incidents/incidents/{id}/billing-release", post(release_incident_billing))
        .route("/api/incidents/incidents/{id}/billing-unrelease", post(unrelease_incident_billing))
        .route("/api/incidents/reports/release", post(release_many))
        .route("/api/incidents/reports/republish", post(republish))
        .route("/api/incidents/reports/{id}", put(update_report).delete(delete_report))
        .route("/api/incidents/reports/{id}/previous-crew", get(previous_crew))
        .route("/api/incidents/reports/{id}/revisions", get(revisions))
        .route("/api/incidents/reports/{id}/revisions/{revision_id}/restore", post(restore))
        .route("/api/incidents/reports/{id}/author", post(assign_author))
        .route("/api/incidents/reports/{id}/primary", post(make_primary))
        .route("/api/incidents/reports/{id}/submit", post(submit))
        .route("/api/incidents/reports/{id}/return", post(return_to_author))
        .route("/api/incidents/reports/{id}/release", post(release))
        .route("/api/incidents/reports/{id}/take-over", post(take_over))
        .route("/api/incidents/reports/{id}/unlock", post(unlock))
        .route("/api/incidents/reports/{id}/pdf", get(crate::report_pdf::report_pdf))
        .route("/api/incidents/open-reports/remind", post(remind_authors))
        .with_state(auth)
}

// ----- helpers -----

type Reply = ApiResult<(StatusCode, Json<Value>)>;

fn ok(value: Value) -> Reply {
    Ok((StatusCode::OK, Json(value)))
}

fn created(value: Value) -> Reply {
    Ok((StatusCode::CREATED, Json(value)))
}

/// CSRF (unless API token), session/token and the permission held anywhere (Nest `@RequirePermissions`).
async fn authorize(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap, permission: &str) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    require_permission(auth, &user, permission).await?;
    Ok(user)
}

/// Like [`authorize`] for several permissions of which one is enough (`auth.forbidden` names all of them).
async fn authorize_any(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap, permissions: &[&str]) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    if !permissions.iter().any(|p| AuthState::can(&user, p)) {
        return Err(forbidden_any(permissions));
    }
    Ok(user)
}

/// CSRF (unless API token) and session/token only; the service decides (Nest actions without `@RequirePermissions`).
async fn session(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    Ok(user)
}

/// Nest `Audit.log`: written right away, outside the transaction of the change.
async fn audit(auth: &AuthState, user: &AuthedUser, action: &str, details: Value) -> ApiResult<()> {
    auth.audit(
        action,
        details,
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await
}

fn parse_id(id: &str) -> ApiResult<Uuid> {
    Uuid::parse_str(id).map_err(|_| not_found())
}

fn berlin_year(at: DateTime<Utc>) -> i32 {
    at.with_timezone(&Berlin).year()
}

fn text_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// The report as the API returns it; readers without `incidents.injuries.read` get only the counts.
pub(crate) async fn report_response(auth: &AuthState, user: &AuthedUser, id: Uuid) -> ApiResult<Value> {
    let mut conn = auth.db.pool.acquire().await?;
    let sql = format!("select {} from incidents.report where id = $1", crate::access::REPORT_COLS);
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id).fetch_optional(&mut *conn).await?;
    let Some(row) = row else { return Err(not_found()) };
    let report = ReportRow::from_row(&row);
    drop(conn);
    let mut dto = report_value(auth, id, None).await?;
    if !can_see_injuries(user, &report) {
        if let Some(list) = dto.get_mut("personnel").and_then(Value::as_array_mut) {
            for entry in list {
                entry["injured"] = json!(false);
                entry["killed"] = json!(false);
            }
        }
        dto["injuries"]["hidden"] = json!(true);
        dto["injuries"]["stepUpAvailable"] = json!(needs_step_up(user, report.department_id.as_deref()));
    }
    Ok(dto)
}

/// What the user may do with the statistics of the incident: `statisticsEditable` (values; the permission matrix of
/// `statistics_access` on top of open year and no MP-Feuer lead) and `statisticsExcludable` (only releasers).
pub(crate) fn refine_statistics_rights(dto: &mut Value, user: &AuthedUser) {
    let tuples: Vec<(Option<String>, Option<String>, String, bool)> = dto["reports"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|r| {
                    (
                        r["departmentId"].as_str().map(str::to_string),
                        r["unit"].as_str().map(str::to_string),
                        r["status"].as_str().unwrap_or_default().to_string(),
                        r["locked"].as_bool().unwrap_or(false),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let editable = dto["statisticsEditable"].as_bool().unwrap_or(false) && statistics_access(user, &tuples) == StatisticsAccess::Write;
    dto["statisticsEditable"] = json!(editable);
    dto["statisticsExcludable"] = json!(editable && is_brigade(user, RELEASE) && dto["statisticsCounted"].as_bool().unwrap_or(false));
}

/// The incident as the API returns it, with what the user may do with it.
pub(crate) async fn incident_response(auth: &AuthState, user: &AuthedUser, id: Uuid) -> ApiResult<Value> {
    let mut dto = incident_value(auth, id).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let reports = incident_reports(&mut conn, id).await?;
    refine_statistics_rights(&mut dto, user);
    let released = dto["billingReleasedAt"].as_str().is_some();
    let after_release = !released || may_change_after_release(user);
    dto["retentionSpecialEditable"] = json!(may_mark_retention(user, &reports) && after_release);
    dto["costsEditable"] = json!(AuthState::can(user, COSTS) && after_release);
    Ok(dto)
}

// ----- incident input -----

fn yes() -> bool {
    true
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct LocationBody {
    #[serde(default)]
    street: String,
    #[serde(default)]
    house_number: String,
    #[serde(default)]
    postal_code: String,
    #[serde(default)]
    city: String,
    #[serde(default)]
    district: String,
    #[serde(default)]
    object: String,
    #[serde(default)]
    addition: String,
    #[serde(default)]
    latitude: Option<f64>,
    #[serde(default)]
    longitude: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IncidentBody {
    #[serde(default)]
    dispatch_number: Option<String>,
    alarm_keyword: String,
    #[serde(default)]
    alarm_message: String,
    alarmed_at: String,
    #[serde(default)]
    location: LocationBody,
    #[serde(default)]
    department_ids: Vec<String>,
    #[serde(default)]
    units: Vec<String>,
    #[serde(default)]
    version: Option<i32>,
}

/// `IncidentInput` after parsing.
pub(crate) struct IncidentInput {
    pub(crate) dispatch_number: Option<String>,
    pub(crate) alarm_keyword: String,
    pub(crate) alarm_message: String,
    pub(crate) alarmed_at: DateTime<Utc>,
    pub(crate) location: Value,
}

pub(crate) fn incident_input(body: &IncidentBody) -> ApiResult<IncidentInput> {
    let dispatch_number = match &body.dispatch_number {
        None => None,
        Some(n) => {
            let n = n.trim();
            if n.is_empty() {
                return Err(invalid("dispatchNumber", "Too small: expected string to have >=1 characters"));
            }
            Some(n.to_string())
        }
    };
    if body.alarm_keyword.is_empty() {
        return Err(invalid("alarmKeyword", "Too small: expected string to have >=1 characters"));
    }
    let alarmed_at = DateTime::parse_from_rfc3339(&body.alarmed_at)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|_| invalid("alarmedAt", "Invalid ISO datetime"))?;
    let l = &body.location;
    if l.latitude.is_some_and(|v| !(-90.0..=90.0).contains(&v)) {
        return Err(invalid("location.latitude", "Too big: expected number to be <=90"));
    }
    if l.longitude.is_some_and(|v| !(-180.0..=180.0).contains(&v)) {
        return Err(invalid("location.longitude", "Too big: expected number to be <=180"));
    }
    Ok(IncidentInput {
        dispatch_number,
        alarm_keyword: body.alarm_keyword.clone(),
        alarm_message: body.alarm_message.clone(),
        alarmed_at,
        location: json!({
            "street": l.street, "houseNumber": l.house_number, "postalCode": l.postal_code, "city": l.city,
            "district": l.district, "object": l.object, "addition": l.addition,
            "latitude": l.latitude, "longitude": l.longitude,
        }),
    })
}

async fn require_keyword(conn: &mut PgConnection, key: &str) -> ApiResult<()> {
    let exists: bool = sqlx::query_scalar("select exists(select 1 from incidents.alarm_keyword where key = $1)")
        .bind(key)
        .fetch_one(conn)
        .await?;
    if !exists {
        return Err(bad("incidents.unknownKeyword", json!({ "key": key })));
    }
    Ok(())
}

/// Incidents with the dispatch number, ignoring case and spaces.
async fn find_by_dispatch_number(conn: &mut PgConnection, number: &str) -> ApiResult<Vec<Uuid>> {
    let mut pattern = String::new();
    let mut in_space = false;
    for c in number.trim().chars() {
        if c.is_whitespace() {
            if !in_space {
                pattern.push('%');
            }
            in_space = true;
            continue;
        }
        in_space = false;
        if c == '\\' || c == '%' || c == '_' {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    let rows = sqlx::query("select id, dispatch_number from incidents.incident where dispatch_number ilike $1 limit 20")
        .bind(pattern)
        .fetch_all(conn)
        .await?;
    let wanted = normalized(number);
    Ok(rows
        .iter()
        .filter(|r| normalized(&r.get::<String, _>("dispatch_number")) == wanted)
        .map(|r| r.get("id"))
        .collect())
}

pub(crate) struct NewIncident {
    pub(crate) id: Uuid,
    pub(crate) alarmed_at: DateTime<Utc>,
}

pub(crate) async fn create_incident_row(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    input: &IncidentInput,
    via: &str,
) -> ApiResult<NewIncident> {
    require_keyword(&mut *conn, &input.alarm_keyword).await?;
    let dispatch_number = match &input.dispatch_number {
        Some(number) => {
            let taken: bool = sqlx::query_scalar("select exists(select 1 from incidents.incident where dispatch_number = $1)")
                .bind(number)
                .fetch_one(&mut *conn)
                .await?;
            if taken {
                return Err(conflict("incidents.dispatchNumberTaken", json!({})));
            }
            number.clone()
        }
        None => {
            let year = berlin_year(input.alarmed_at);
            let prefix = format!("INT-{year}-");
            // Highest suffix used so far (also by incidents whose number was replaced later), not the count.
            let used: Vec<String> = sqlx::query_scalar("select dispatch_number from incidents.incident where dispatch_number like $1")
                .bind(format!("{prefix}%"))
                .fetch_all(&mut *conn)
                .await?;
            let highest = used
                .iter()
                .map(|n| n[prefix.len()..].parse::<u32>().unwrap_or(0))
                .max()
                .unwrap_or(0);
            format!("{prefix}{:04}", highest + 1)
        }
    };
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into incidents.incident
           (id, dispatch_number, internal_number, alarm_keyword, alarm_message, alarmed_at, location, created_via,
            chargeable, chargeable_reason, notes, retention_special, version)
           values ($1, $2, $3, $4, $5, $6, $7, $8, false, '', '', false, 1)"#,
    )
    .bind(id)
    .bind(&dispatch_number)
    .bind(input.dispatch_number.is_none())
    .bind(&input.alarm_keyword)
    .bind(&input.alarm_message)
    .bind(input.alarmed_at)
    .bind(&input.location)
    .bind(via)
    .execute(&mut *conn)
    .await?;
    history::record_created_skipping(conn, actor, INCIDENT, id, None, &[], INCIDENT_UNSET).await?;
    Ok(NewIncident { id, alarmed_at: input.alarmed_at })
}

// ----- reports: creation and primary role -----

pub(crate) enum Owner<'a> {
    Department(&'a str),
    Unit(&'static Unit),
}

fn highest_number(numbers: &[String], prefix: &str) -> u32 {
    numbers
        .iter()
        .filter_map(|n| n.strip_prefix(prefix))
        .map(|s| s.parse::<u32>().unwrap_or(0))
        .max()
        .unwrap_or(0)
}

/// Only operational departments write incident reports (not e.g. youth, veterans or the command group).
async fn require_operational(conn: &mut PgConnection, department_id: &str) -> ApiResult<()> {
    let row = sqlx::query("select type, name from masterdata.department where id::text = $1")
        .bind(department_id)
        .fetch_optional(conn)
        .await?;
    let Some(row) = row else {
        return Err(bad("masterdata.unknownDepartment", json!({})));
    };
    if row.get::<String, _>("type") != "operational" {
        return Err(bad("incidents.departmentNotOperational", json!({ "name": row.get::<String, _>("name") })));
    }
    Ok(())
}

/// New draft report of an operational department or of a brigade-wide unit. Primary report: the first department
/// report of an incident; while an incident has no department report, its first unit report. The first department
/// report takes over the primary role from a unit report. Times default to alarm + 1 h, with the end unconfirmed
/// until the author confirms or changes it.
///
/// `managed_by`: Nest sets this on the new entity before flush (e.g. external API `'api'`), so the create history
/// includes it; UI creates leave it unset (`REPORT_UNSET`).
pub(crate) async fn create_report(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    incident: &NewIncident,
    owner: Owner<'_>,
    author_person_id: Option<String>,
    managed_by: Option<&str>,
) -> ApiResult<Uuid> {
    let (department_id, unit) = match owner {
        Owner::Department(d) => (Some(d.to_string()), None),
        Owner::Unit(u) => (None, Some(u)),
    };
    if let Some(department) = &department_id {
        require_operational(&mut *conn, department).await?;
    }
    let existing = sqlx::query(r#"select id, department_id, unit, "primary" from incidents.report where incident_id = $1"#)
        .bind(incident.id)
        .fetch_all(&mut *conn)
        .await?;
    let primary = existing.iter().find(|r| r.get::<bool, _>("primary"));
    let primary_is_unit = primary.is_some_and(|r| r.get::<Option<String>, _>("unit").is_some());
    let any_department = existing.iter().any(|r| r.get::<Option<String>, _>("department_id").is_some());
    let year = berlin_year(incident.alarmed_at);
    let number = match (&department_id, unit) {
        (Some(department), _) => {
            let prefix = format!("{year}-");
            let numbers: Vec<String> = sqlx::query_scalar("select number from incidents.report where department_id = $1 and number like $2")
                .bind(department)
                .bind(format!("{prefix}%"))
                .fetch_all(&mut *conn)
                .await?;
            format!("{prefix}{:03}", highest_number(&numbers, &prefix) + 1)
        }
        (None, Some(unit)) => {
            let prefix = format!("{}-{year}-", unit.number_prefix);
            let numbers: Vec<String> = sqlx::query_scalar("select number from incidents.report where unit = $1 and number like $2")
                .bind(unit.key)
                .bind(format!("{prefix}%"))
                .fetch_all(&mut *conn)
                .await?;
            format!("{prefix}{:03}", highest_number(&numbers, &prefix) + 1)
        }
        (None, None) => return Err(bad("incidents.unknownUnit", json!({}))),
    };
    let makes_primary = primary.is_none() && (department_id.is_some() || !any_department);
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into incidents.report
           (id, incident_id, department_id, unit, number, "primary", status, locked, author_person_id, alarmed_at,
            returned_at, end_confirmed, weather, acknowledgements, managed_by, version)
           values ($1, $2, $3, $4, $5, $6, 'draft', false, $7, $8, $9, false,
                   '{"influence": false, "conditions": []}'::jsonb, '[]'::jsonb, $10, 1)"#,
    )
    .bind(id)
    .bind(incident.id)
    .bind(&department_id)
    .bind(unit.map(|u| u.key))
    .bind(&number)
    .bind(makes_primary)
    .bind(&author_person_id)
    .bind(incident.alarmed_at)
    .bind(incident.alarmed_at + Duration::hours(1))
    .bind(managed_by)
    .execute(&mut *conn)
    .await?;
    // Nest create payload omits unset `managedBy`; when the API sets it before flush it appears in the create entry.
    let skip: Vec<&str> = if managed_by.is_some() {
        REPORT_UNSET.iter().copied().filter(|f| *f != "managedBy").collect()
    } else {
        REPORT_UNSET.to_vec()
    };
    history::record_created_skipping(&mut *conn, actor, REPORT, id, None, REPORT_RENAMES, &skip).await?;
    if department_id.is_some() && primary_is_unit {
        set_primary(&mut *conn, actor, id, incident.id, true).await?;
    }
    Ok(id)
}

/// Updates one column set of a report with its history entry; the version goes up only if something changed.
async fn touch_report(conn: &mut PgConnection, actor: &HistoryActor, id: Uuid, before: &history::Fields) -> ApiResult<bool> {
    if history::record_updated(&mut *conn, actor, REPORT, id, None, before, REPORT_RENAMES).await? {
        history::bump_version(conn, REPORT, id).await?;
        return Ok(true);
    }
    Ok(false)
}

/// Makes the report primary. A unit report only while the incident has no department report. `force` (a department
/// report replacing a unit report as primary) also moves the role of released reports.
async fn set_primary(conn: &mut PgConnection, actor: &HistoryActor, report_id: Uuid, incident_id: Uuid, force: bool) -> ApiResult<()> {
    let report = sqlx::query(r#"select "primary", unit from incidents.report where id = $1"#)
        .bind(report_id)
        .fetch_one(&mut *conn)
        .await?;
    if report.get::<bool, _>("primary") {
        return Ok(());
    }
    if report.get::<Option<String>, _>("unit").is_some() {
        let departments: i64 = sqlx::query_scalar("select count(*) from incidents.report where incident_id = $1 and department_id is not null")
            .bind(incident_id)
            .fetch_one(&mut *conn)
            .await?;
        if departments > 0 {
            return Err(bad("incidents.unitReportNotPrimary", json!({})));
        }
    }
    let current = sqlx::query(r#"select id, status from incidents.report where incident_id = $1 and "primary" for update"#)
        .bind(incident_id)
        .fetch_optional(&mut *conn)
        .await?;
    // A released primary report keeps its role: it is unlocked first. The statistics stay with the incident.
    if let Some(current) = &current {
        if !force && current.get::<String, _>("status").starts_with("released") {
            return Err(forbidden_code("incidents.reportReleased", json!({})));
        }
        // The unique index allows one primary report; switch in two steps.
        let current_id: Uuid = current.get("id");
        let before = history::load_fields(&mut *conn, REPORT, current_id, REPORT_RENAMES, &[]).await?.unwrap_or_default();
        sqlx::query(r#"update incidents.report set "primary" = false where id = $1"#)
            .bind(current_id)
            .execute(&mut *conn)
            .await?;
        touch_report(&mut *conn, actor, current_id, &before).await?;
    }
    let before = history::load_fields(&mut *conn, REPORT, report_id, REPORT_RENAMES, &[]).await?.unwrap_or_default();
    sqlx::query(r#"update incidents.report set "primary" = true where id = $1"#)
        .bind(report_id)
        .execute(&mut *conn)
        .await?;
    touch_report(conn, actor, report_id, &before).await?;
    Ok(())
}

/// The department of the creator among the given ones (his membership; else the first one he chose).
async fn own_department(conn: &mut PgConnection, user: &AuthedUser, department_ids: &[String]) -> ApiResult<Option<String>> {
    let Some(person_id) = &user.person_id else { return Ok(None) };
    if department_ids.is_empty() {
        return Ok(None);
    }
    let today = forga_core::validate::berlin_today();
    let mine: Vec<String> = sqlx::query_scalar(
        r#"select department_id::text from masterdata.membership
           where person_id::text = $1 and "from" <= $2::date and ("to" is null or "to" >= $2::date)"#,
    )
    .bind(person_id)
    .bind(&today)
    .fetch_all(conn)
    .await?;
    Ok(department_ids
        .iter()
        .find(|d| mine.contains(d))
        .or_else(|| department_ids.first())
        .cloned())
}

fn can_write_for(user: &AuthedUser, department_id: &str) -> bool {
    can_in(user, WRITE, department_id) || is_brigade(user, RELEASE)
}

/// Creates an incident and a draft report for each given department and unit (e.g. only the EvD report). Writers
/// name at least one department or unit they write for; releasers may create it without reports.
async fn create_incident(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let body: IncidentBody = parse_body(body)?;
    let input = incident_input(&body)?;
    let department_ids: Vec<String> = body
        .department_ids
        .iter()
        .enumerate()
        .map(|(i, d)| crate::content::uuid_text(&format!("departmentIds.{i}"), d))
        .collect::<ApiResult<_>>()?;
    let releaser = is_brigade(&user, RELEASE);
    // Writers of department reports, releasers, or writers of a unit's reports (e.g. the duty officer).
    let active = active_units(&auth.db.pool).await;
    if !AuthState::can(&user, WRITE) && !releaser && !active.iter().any(|u| grant(&user, u.write_permission).is_some()) {
        return Err(forbidden(WRITE));
    }
    for key in &body.units {
        let Some(unit) = active.iter().find(|u| u.key == key) else {
            return Err(bad("incidents.unknownUnit", json!({ "unit": key })));
        };
        if !releaser && grant(&user, unit.write_permission).is_none() {
            return Err(forbidden(unit.write_permission));
        }
    }
    if department_ids.is_empty() && body.units.is_empty() && !releaser {
        return Err(bad("incidents.departmentRequired", json!({})));
    }
    for department in &department_ids {
        if !can_write_for(&user, department) {
            return Err(forbidden(WRITE));
        }
    }
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let incident = create_incident_row(&mut tx, &actor, &input, "ui").await?;
    let own = own_department(&mut tx, &user, &department_ids).await?;
    for department in &department_ids {
        // The creator writes the report of his own department; the others get their authors assigned.
        let author = if own.as_deref() == Some(department.as_str()) { user.person_id.clone() } else { None };
        create_report(&mut tx, &actor, &incident, Owner::Department(department), author, None).await?;
    }
    tx.commit().await?;
    // Nest `publishCreated`: after the commit; other modules add their unit reports (e.g. EvD).
    events::publish_created(&auth, incident.id, "ui", &body.units, user.person_id.as_deref()).await;
    // A requested unit report the owning module did not create is written by the creator.
    for key in &body.units {
        if let Some(unit) = get_unit(Some(key)) {
            let exists: bool = sqlx::query_scalar("select exists(select 1 from incidents.report where incident_id = $1 and unit = $2)")
                .bind(incident.id)
                .bind(unit.key)
                .fetch_one(&auth.db.pool)
                .await?;
            if !exists {
                let mut tx = auth.db.pool.begin().await?;
                create_report(&mut tx, &actor, &incident, Owner::Unit(unit), user.person_id.clone(), None).await?;
                tx.commit().await?;
            }
        }
    }
    created(incident_response(&auth, &user, incident.id).await?)
}

// ----- incident lookups -----

/// Existing incidents that may be the one about to be created: the same dispatch number (ignoring case and spaces),
/// or within two hours of the alarm the same keyword or the same location. Minimal data, also of incidents the user
/// cannot read yet, so writers of another department join the incident with their report.
async fn matches(
    State(auth): State<AuthState>,
    jar: CookieJar, headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, WRITE).await?;
    let Some(raw_alarmed_at) = query.get("alarmedAt") else {
        return Err(forga_core::error::validation_failed(json!([{
            "path": "alarmedAt", "code": "invalid_type",
            "message": "Invalid input: expected string, received undefined",
        }])));
    };
    let alarmed_at = DateTime::parse_from_rfc3339(raw_alarmed_at)
        .ok()
        .map(|d| d.with_timezone(&Utc))
        .ok_or_else(|| invalid("alarmedAt", "Invalid ISO datetime"))?;
    let dispatch = query.get("dispatchNumber").map(|v| v.trim().to_string()).unwrap_or_default();
    let keyword = query.get("alarmKeyword").cloned().unwrap_or_default();
    let street = normalized(query.get("street").map(|s| s.trim()).unwrap_or(""));
    let city = normalized(query.get("city").map(|s| s.trim()).unwrap_or(""));
    let number = normalized(&dispatch);
    let releaser = is_brigade(&user, RELEASE);

    let mut conn = auth.db.pool.acquire().await?;
    let window = Duration::hours(2);
    let select = "select id, dispatch_number, alarm_keyword, alarmed_at, location from incidents.incident";
    let nearby = sqlx::query(sqlx::AssertSqlSafe(format!("{select} where alarmed_at >= $1 and alarmed_at <= $2 order by alarmed_at desc limit 200")))
        .bind(alarmed_at - window)
        .bind(alarmed_at + window)
        .fetch_all(&mut *conn)
        .await?;
    let same_number_ids = if number.is_empty() { vec![] } else { find_by_dispatch_number(&mut conn, &dispatch).await? };
    let same_number = if same_number_ids.is_empty() {
        vec![]
    } else {
        sqlx::query(sqlx::AssertSqlSafe(format!("{select} where id = any($1)")))
            .bind(&same_number_ids)
            .fetch_all(&mut *conn)
            .await?
    };
    let same_place = |location: &Value| {
        let other_street = normalized(text_of(location, "street"));
        let other_city = normalized(text_of(location, "city"));
        if !street.is_empty() && !other_street.is_empty() {
            return street == other_street && (city.is_empty() || other_city.is_empty() || city == other_city);
        }
        !city.is_empty() && city == other_city
    };
    let mut found: Vec<&sqlx::postgres::PgRow> = Vec::new();
    let mut ids: Vec<Uuid> = Vec::new();
    for row in same_number.iter() {
        let id: Uuid = row.get("id");
        if !ids.contains(&id) {
            ids.push(id);
            found.push(row);
        }
    }
    for row in nearby.iter() {
        let id: Uuid = row.get("id");
        let location: Value = row.get("location");
        if ((!keyword.is_empty() && row.get::<String, _>("alarm_keyword") == keyword) || same_place(&location)) && !ids.contains(&id) {
            ids.push(id);
            found.push(row);
        }
    }
    found.sort_by(|a, b| b.get::<DateTime<Utc>, _>("alarmed_at").cmp(&a.get::<DateTime<Utc>, _>("alarmed_at")));
    found.truncate(10);
    let found_ids: Vec<Uuid> = found.iter().map(|r| r.get("id")).collect();
    let reports = sqlx::query(r#"select id, incident_id, department_id from incidents.report where incident_id = any($1) and department_id is not null order by number"#)
        .bind(&found_ids)
        .fetch_all(&mut *conn)
        .await?;
    let items: Vec<Value> = found
        .iter()
        .map(|i| {
            let id: Uuid = i.get("id");
            let location: Value = i.get("location");
            let own: Vec<&sqlx::postgres::PgRow> = reports.iter().filter(|r| r.get::<Uuid, _>("incident_id") == id).collect();
            let dispatch_number: String = i.get("dispatch_number");
            let street_label = [text_of(&location, "street"), text_of(&location, "houseNumber")]
                .iter()
                .filter(|s| !s.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            json!({
                "id": id.to_string(),
                "dispatchNumber": dispatch_number,
                "alarmKeyword": i.get::<String, _>("alarm_keyword"),
                "alarmedAt": iso(i.get("alarmed_at")),
                "city": text_of(&location, "city"),
                "street": street_label,
                "departmentIds": own.iter().filter_map(|r| r.get::<Option<String>, _>("department_id")).collect::<Vec<_>>(),
                // Only department reports: the reports of brigade-wide units are not joined or opened from here.
                "ownReports": own.iter().filter_map(|r| {
                    let department = r.get::<Option<String>, _>("department_id")?;
                    (releaser || can_in(&user, READ, &department))
                        .then(|| json!({ "reportId": r.get::<Uuid, _>("id").to_string(), "departmentId": department }))
                }).collect::<Vec<_>>(),
                "sameDispatchNumber": !number.is_empty() && normalized(&dispatch_number) == number,
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

/// Persons who may be the author of a report of the department (or the brigade-wide unit): linked to an active
/// account that may write its reports (or release reports). Others would never see the report in their tasks.
async fn authors(
    State(auth): State<AuthState>,
    jar: CookieJar, headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let department = query.get("departmentId").filter(|v| !v.is_empty());
    let unit = query.get("unit").filter(|v| !v.is_empty());
    if department.is_some() == unit.is_some() {
        return Err(forga_core::error::validation_failed(json!([{
            "path": "departmentId", "code": "custom", "message": "Department or unit",
        }])));
    }
    if let Some(d) = department {
        crate::content::uuid_text("departmentId", d)?;
    }
    if !crate::access::can_write(&user, department.map(String::as_str), unit.map(String::as_str)) {
        return Err(forbidden(WRITE));
    }
    let write_permission = unit.and_then(|u| get_unit(Some(u))).map(|u| u.write_permission);
    let users: Vec<(Uuid, String)> = sqlx::query(r#"select id, person_id from core."user" where active and person_id is not null order by id"#)
        .fetch_all(&auth.db.pool)
        .await?
        .iter()
        .map(|r| (r.get("id"), r.get("person_id")))
        .collect();
    let mut ids: Vec<String> = Vec::new();
    for (user_id, person_id) in users {
        let held = auth.held_permissions(user_id).await?;
        let grant_of = |permission: &str| -> Option<Grant> {
            match held.get(permission)? {
                Value::String(s) if s == "brigade" => Some(Grant::Brigade),
                Value::Array(items) => Some(Grant::Departments(items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())),
                _ => None,
            }
        };
        let may = grant_of(RELEASE) == Some(Grant::Brigade)
            || match (department, write_permission) {
                (Some(d), _) => covers(grant_of(WRITE), d),
                (None, Some(p)) => grant_of(p) == Some(Grant::Brigade),
                (None, None) => false,
            };
        if may && !ids.contains(&person_id) {
            ids.push(person_id);
        }
    }
    // Persons whose processing is restricted (Art. 18) are not offered.
    let restricted = forga_core::privacy::restricted_ids(&auth.db.pool, Some(&ids)).await?;
    ids.retain(|id| !restricted.contains(id));
    Ok(Json(json!(ids)))
}

// ----- incident data -----

struct IncidentRow {
    id: Uuid,
    dispatch_number: String,
    alarmed_at: DateTime<Utc>,
    version: i32,
    anonymized_at: Option<DateTime<Utc>>,
    billing_released_at: Option<DateTime<Utc>>,
}

/// The incident for a reader (no readable report: 404), locked for update.
async fn load_incident(conn: &mut PgConnection, user: &AuthedUser, id: &str) -> ApiResult<(IncidentRow, Vec<ReportRow>)> {
    let id = parse_id(id)?;
    let row = sqlx::query("select id, dispatch_number, alarmed_at, version, anonymized_at, billing_released_at from incidents.incident where id = $1 for update")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(not_found)?;
    let reports = incident_reports(&mut *conn, id).await?;
    if !incident_visible(user, &reports) {
        return Err(not_found());
    }
    Ok((
        IncidentRow {
            id,
            dispatch_number: row.get("dispatch_number"),
            alarmed_at: row.get("alarmed_at"),
            version: row.get("version"),
            anonymized_at: row.get("anonymized_at"),
            billing_released_at: row.get("billing_released_at"),
        },
        reports,
    ))
}

async fn touch_incident(conn: &mut PgConnection, actor: &HistoryActor, id: Uuid, before: &history::Fields) -> ApiResult<bool> {
    if history::record_updated(&mut *conn, actor, INCIDENT, id, None, before, &[]).await? {
        history::bump_version(conn, INCIDENT, id).await?;
        return Ok(true);
    }
    Ok(false)
}

/// A notice of the cost recovery for the incident (reference `number`) that is not ended: with `issued_only` only one
/// that was already issued (issued, handed over, paid, objection), else any (drafts and notices in review count).
async fn live_notice(conn: &mut PgConnection, incident_id: Uuid, issued_only: bool) -> ApiResult<Option<String>> {
    let excluded: &[&str] = if issued_only { &["draft", "review", "cancelled", "amended", "discarded"] } else { &["cancelled", "amended", "discarded"] };
    let number: Option<String> = sqlx::query_scalar(
        "select number from cost_recovery.notice where incident_id = $1 and status <> all($2) order by created_at limit 1",
    )
    .bind(incident_id.to_string())
    .bind(excluded)
    .fetch_optional(conn)
    .await?;
    Ok(number)
}

/// Locks the incident of a report before the report itself, the order of `add_report` and of the incident release
/// (no deadlock, and a release of the incident cannot slip in between a check and an unlock).
async fn lock_incident_of_report(conn: &mut PgConnection, report_id: &str) -> ApiResult<()> {
    if let Ok(id) = Uuid::parse_str(report_id) {
        sqlx::query("select i.id from incidents.incident i join incidents.report r on r.incident_id = i.id where r.id = $1 for update of i")
            .bind(id)
            .fetch_optional(conn)
            .await?;
    }
    Ok(())
}

/// While the incident is released for billing, no report of it changes (no report is unlocked or added): the release
/// of the incident is taken back first.
async fn assert_billing_open(conn: &mut PgConnection, incident_id: Uuid) -> ApiResult<()> {
    let released: Option<DateTime<Utc>> = sqlx::query_scalar("select billing_released_at from incidents.incident where id = $1")
        .bind(incident_id)
        .fetch_optional(conn)
        .await?
        .flatten();
    if released.is_some() {
        return Err(conflict("incidents.incidentBillingReleased", json!({})));
    }
    Ok(())
}

/// Moves the alarm time of the reports that still start with the old alarm time of the incident, and with it the
/// default end (alarm + 1 h) of reports whose end is not confirmed, and personnel and vehicles starting at that time.
async fn move_alarm(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    incident_id: Uuid,
    previous: DateTime<Utc>,
    next: DateTime<Utc>,
) -> ApiResult<()> {
    let shift = next - previous;
    if shift.is_zero() {
        return Ok(());
    }
    let reports = sqlx::query("select id, end_confirmed, returned_at from incidents.report where incident_id = $1 and alarmed_at = $2")
        .bind(incident_id)
        .bind(previous)
        .fetch_all(&mut *conn)
        .await?;
    for r in reports {
        let id: Uuid = r.get("id");
        let returned_at: DateTime<Utc> = r.get("returned_at");
        let new_returned = if r.get::<bool, _>("end_confirmed") { returned_at } else { returned_at + shift };
        let before = history::load_fields(&mut *conn, REPORT, id, REPORT_RENAMES, &[]).await?.unwrap_or_default();
        sqlx::query("update incidents.report set alarmed_at = $2, returned_at = $3 where id = $1")
            .bind(id)
            .bind(next)
            .bind(new_returned)
            .execute(&mut *conn)
            .await?;
        touch_report(&mut *conn, actor, id, &before).await?;
        let parent = || Some(HistoryParent::new(REPORT, id));
        let personnel: Vec<Uuid> = sqlx::query_scalar(r#"select id from incidents.report_personnel where report_id = $1 and "from" = $2"#)
            .bind(id)
            .bind(previous)
            .fetch_all(&mut *conn)
            .await?;
        for pid in personnel {
            let before = history::load_fields(&mut *conn, PERSONNEL, pid, CHILD_RENAMES, &[]).await?.unwrap_or_default();
            sqlx::query(r#"update incidents.report_personnel set "from" = $2 where id = $1"#)
                .bind(pid)
                .bind(next)
                .execute(&mut *conn)
                .await?;
            history::record_updated(&mut *conn, actor, PERSONNEL, pid, parent(), &before, CHILD_RENAMES).await?;
        }
        let vehicles: Vec<Uuid> = sqlx::query_scalar("select id from incidents.report_vehicle where report_id = $1 and (alarmed_at = $2 or departed_at = $2)")
            .bind(id)
            .bind(previous)
            .fetch_all(&mut *conn)
            .await?;
        for vid in vehicles {
            let before = history::load_fields(&mut *conn, VEHICLE, vid, CHILD_RENAMES, &[]).await?.unwrap_or_default();
            sqlx::query(
                r#"update incidents.report_vehicle set
                       alarmed_at = case when alarmed_at = $2 then $3 else alarmed_at end,
                       departed_at = case when departed_at = $2 then $3 else departed_at end
                   where id = $1"#,
            )
            .bind(vid)
            .bind(previous)
            .bind(next)
            .execute(&mut *conn)
            .await?;
            history::record_updated(&mut *conn, actor, VEHICLE, vid, parent(), &before, CHILD_RENAMES).await?;
        }
    }
    Ok(())
}

/// Changes the incident data (number, keyword, alarm, location) with the version the client loaded. Writers change
/// them only while all reports are unlocked drafts; releasers until one is released (unlock first). Reports starting
/// with the old alarm time move along with it.
async fn update_incident(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let body: IncidentBody = parse_body(body)?;
    let input = incident_input(&body)?;
    let version = body.version.ok_or_else(|| invalid("version", "Invalid input: expected number, received undefined"))?;
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let (incident, reports) = load_incident(&mut tx, &user, &id).await?;
    assert_version(incident.version, Some(version))?;
    // The incident data of MP-Feuer come again with the next import.
    for report in &reports {
        assert_not_led(&auth.db.pool, report).await?;
    }
    if reports.iter().any(ReportRow::released) {
        return Err(conflict("incidents.incidentReleased", json!({})));
    }
    // The incident data belongs to the primary report: only its writers (and releasers) change them.
    let Some(owner) = incident_owner(&reports) else {
        return Err(forbidden_code("incidents.notPrimaryWriter", json!({})));
    };
    if !owner.can_write(&user) {
        return Err(forbidden_code("incidents.notPrimaryWriter", json!({})));
    }
    if !is_brigade(&user, RELEASE) {
        if reports.iter().any(|r| r.locked) {
            return Err(forbidden_code("incidents.reportLocked", json!({})));
        }
        // Submitted reports are checked against these data: the reviewers change them, or return the reports first.
        if reports.iter().any(|r| r.status != "draft") {
            return Err(forbidden_code("incidents.incidentSubmitted", json!({})));
        }
    }
    require_keyword(&mut tx, &input.alarm_keyword).await?;
    let before = history::load_fields(&mut tx, INCIDENT, incident.id, &[], &[]).await?.unwrap_or_default();
    if let Some(number) = &input.dispatch_number {
        if number != &incident.dispatch_number {
            let taken = find_by_dispatch_number(&mut tx, number).await?;
            if taken.iter().any(|other| *other != incident.id) {
                return Err(conflict("incidents.dispatchNumberTaken", json!({})));
            }
            sqlx::query("update incidents.incident set dispatch_number = $2, internal_number = false where id = $1")
                .bind(incident.id)
                .bind(number)
                .execute(&mut *tx)
                .await?;
        }
    }
    move_alarm(&mut tx, &actor, incident.id, incident.alarmed_at, input.alarmed_at).await?;
    sqlx::query("update incidents.incident set alarm_keyword = $2, alarm_message = $3, alarmed_at = $4, location = $5 where id = $1")
        .bind(incident.id)
        .bind(&input.alarm_keyword)
        .bind(&input.alarm_message)
        .bind(input.alarmed_at)
        .bind(&input.location)
        .execute(&mut *tx)
        .await?;
    touch_incident(&mut tx, &actor, incident.id, &before).await?;
    tx.commit().await?;
    ok(incident_response(&auth, &user, incident.id).await?)
}

fn count_field(path: &str, value: Option<i64>) -> ApiResult<i64> {
    match value.unwrap_or(0) {
        n if n >= 0 => Ok(n),
        _ => Err(invalid(path, "Too small: expected number to be >=0")),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatisticsBody {
    #[serde(default = "yes")]
    own_municipality: bool,
    main_type: String,
    #[serde(default)]
    fire_size: Option<String>,
    #[serde(default)]
    technical_category: Option<String>,
    #[serde(default)]
    false_alarm_type: Option<String>,
    #[serde(default)]
    disaster_pre_alarm: bool,
    #[serde(default)]
    disaster_operation: bool,
    #[serde(default)]
    rescued: Option<i64>,
    #[serde(default)]
    rescued_smoke_inhalation: Option<i64>,
    #[serde(default)]
    dead: Option<i64>,
    #[serde(default)]
    vehicle_fire: bool,
    #[serde(default)]
    traffic_accident: bool,
    #[serde(default)]
    animals_rescued: Option<i64>,
}

fn option_of(path: &str, value: &Option<String>, allowed: &[&str]) -> ApiResult<()> {
    match value {
        Some(v) if !allowed.contains(&v.as_str()) => Err(invalid(path, "Invalid option")),
        _ => Ok(()),
    }
}

/// `IncidentStatistics` (Nest contracts): defaults, enums and the main-type dependent requirements.
fn parse_statistics(value: Value) -> ApiResult<Value> {
    let s: StatisticsBody = parse_body(value)?;
    option_of("mainType", &Some(s.main_type.clone()), MAIN_TYPES)?;
    option_of("fireSize", &s.fire_size, FIRE_SIZES)?;
    option_of("technicalCategory", &s.technical_category, TECHNICAL_CATEGORIES)?;
    option_of("falseAlarmType", &s.false_alarm_type, FALSE_ALARM_TYPES)?;
    let required = |condition: bool, path: &str| {
        if condition {
            Err(invalid(path, &format!("Required for main type {}", s.main_type)))
        } else {
            Ok(())
        }
    };
    required(s.main_type == "fire" && s.fire_size.is_none(), "fireSize")?;
    required(s.main_type == "technical-assistance" && s.technical_category.is_none(), "technicalCategory")?;
    required(s.main_type == "false-alarm" && s.false_alarm_type.is_none(), "falseAlarmType")?;
    let rescued = count_field("statistics.rescued", s.rescued)?;
    let smoke = count_field("statistics.rescuedSmokeInhalation", s.rescued_smoke_inhalation)?;
    if smoke > rescued {
        return Err(invalid("rescuedSmokeInhalation", "More than rescued persons"));
    }
    Ok(json!({
        "ownMunicipality": s.own_municipality,
        "mainType": s.main_type,
        "fireSize": s.fire_size,
        "technicalCategory": s.technical_category,
        "falseAlarmType": s.false_alarm_type,
        "disasterPreAlarm": s.disaster_pre_alarm,
        "disasterOperation": s.disaster_operation,
        "rescued": rescued,
        "rescuedSmokeInhalation": smoke,
        "dead": count_field("statistics.dead", s.dead)?,
        "vehicleFire": s.vehicle_fire,
        "trafficAccident": s.traffic_accident,
        "animalsRescued": count_field("statistics.animalsRescued", s.animals_rescued)?,
    }))
}

fn body_version(body: &Value) -> ApiResult<i32> {
    body.get("version")
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .ok_or_else(|| invalid("version", "Invalid input: expected number, received undefined"))
}

/// Statistics of the incident (once per incident, not per report), set or removed (`null`) with the version the
/// client loaded. Releasers change them until the year of the annual statistics is closed; writers of a report of
/// the incident while one of their reports is an unlocked draft.
async fn update_statistics(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, READ).await?;
    let version = body_version(&body)?;
    let statistics = match body.get("statistics") {
        None => return Err(invalid("statistics", "Invalid input: expected object, received undefined")),
        Some(Value::Null) => None,
        Some(value) => Some(parse_statistics(value.clone())?),
    };
    // Optional: exclude the incident from the statistics (`statisticsExcluded`) with a short reason; absent keeps both.
    let excluded = match body.get("statisticsExcluded") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(flag)) => Some(*flag),
        Some(_) => return Err(invalid("statisticsExcluded", "Invalid input: expected boolean")),
    };
    let excluded_reason = match body.get("statisticsExcludedReason") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.trim().chars().count() <= 200 => Some(text.trim().to_string()),
        Some(_) => return Err(invalid("statisticsExcludedReason", "Expected a text of at most 200 characters")),
    };
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let (incident, reports) = load_incident(&mut tx, &user, &id).await?;
    // The statistics feed the calculation of the notice: while the incident is released and a notice exists, they stay.
    if incident.billing_released_at.is_some() {
        if let Some(number) = live_notice(&mut tx, incident.id, false).await? {
            return Err(conflict("incidents.billingNoticeExists", json!({ "number": number })));
        }
    }
    let tuples: Vec<_> = reports
        .iter()
        .map(|r| (r.department_id.clone(), r.unit.clone(), r.status.clone(), r.locked))
        .collect();
    match statistics_access(&user, &tuples) {
        StatisticsAccess::None => return Err(forbidden(WRITE)),
        StatisticsAccess::Submitted => return Err(forbidden_code("incidents.statisticsSubmitted", json!({}))),
        StatisticsAccess::Write => {}
    }
    // The statistics values keep their permission matrix; the exclusion is for those who release.
    let changes_exclusion = excluded.is_some() || excluded_reason.is_some();
    if changes_exclusion && !is_brigade(&user, RELEASE) {
        return Err(forbidden(RELEASE));
    }
    let closed: bool = sqlx::query_scalar("select exists(select 1 from incidents.statistics_year where year = $1 and closed_at is not null)")
        .bind(berlin_year(incident.alarmed_at))
        .fetch_one(&mut *tx)
        .await?;
    if closed {
        return Err(conflict("incidents.statisticsClosed", json!({})));
    }
    assert_version(incident.version, Some(version))?;
    // While MP-Feuer leads, the statistics come with the import of its reports.
    for report in &reports {
        assert_not_led(&auth.db.pool, report).await?;
    }
    let keyword = sqlx::query(
        r#"select k.main_type, i.alarm_keyword, i.statistics_excluded, i.statistics_excluded_reason
           from incidents.incident i left join incidents.alarm_keyword k on k.key = i.alarm_keyword where i.id = $1"#,
    )
    .bind(incident.id)
    .fetch_one(&mut *tx)
    .await?;
    let counted = keyword.get::<Option<String>, _>("main_type").is_some();
    if (statistics.is_some() || excluded == Some(true)) && !counted {
        return Err(bad("incidents.statisticsNotCounted", json!({ "keyword": keyword.get::<String, _>("alarm_keyword") })));
    }
    let excluded_before: bool = keyword.get("statistics_excluded");
    let excluded_after = excluded.unwrap_or(excluded_before);
    // Excluding needs a reason (given now or kept from before).
    if excluded_after && changes_exclusion {
        let reason = excluded_reason.clone().unwrap_or_else(|| keyword.get::<String, _>("statistics_excluded_reason"));
        if reason.trim().is_empty() {
            return Err(bad("incidents.statisticsExcludedReasonRequired", json!({})));
        }
    }
    let before = history::load_fields(&mut tx, INCIDENT, incident.id, &[], &[]).await?.unwrap_or_default();
    // The reason only lives while the incident is excluded.
    sqlx::query(
        r#"update incidents.incident set statistics = $2,
               statistics_excluded = coalesce($3, statistics_excluded),
               statistics_excluded_reason = case when coalesce($3, statistics_excluded) then coalesce($4, statistics_excluded_reason) else '' end
           where id = $1"#,
    )
    .bind(incident.id)
    .bind(&statistics)
    .bind(excluded)
    .bind(&excluded_reason)
    .execute(&mut *tx)
    .await?;
    touch_incident(&mut tx, &actor, incident.id, &before).await?;
    tx.commit().await?;
    audit(
        &auth,
        &user,
        "incidents.statistics-changed",
        json!({ "incidentId": incident.id.to_string(), "dispatchNumber": incident.dispatch_number, "removed": statistics.is_none(), "excludedFrom": excluded_before, "excludedTo": excluded_after }),
    )
    .await?;
    ok(incident_response(&auth, &user, incident.id).await?)
}

/// "30 Jahre aufbewahren (Sonderfall)": keeps the incident like one with special features (retention plan).
/// Releasers, `incidents.costs` and the writers of the primary report, also after the release.
async fn update_retention(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, READ).await?;
    let version = body_version(&body)?;
    let special = body
        .get("retentionSpecial")
        .and_then(Value::as_bool)
        .ok_or_else(|| invalid("retentionSpecial", "Invalid input: expected boolean, received undefined"))?;
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let (incident, reports) = load_incident(&mut tx, &user, &id).await?;
    if !may_mark_retention(&user, &reports) {
        return Err(forbidden_any(&[RELEASE, COSTS]));
    }
    if incident.billing_released_at.is_some() && !may_change_after_release(&user) {
        return Err(forbidden_code("incidents.billingReleasedReadOnly", json!({})));
    }
    if incident.anonymized_at.is_some() {
        return Err(conflict("incidents.anonymized", json!({})));
    }
    assert_version(incident.version, Some(version))?;
    let current: bool = sqlx::query_scalar("select retention_special from incidents.incident where id = $1")
        .bind(incident.id)
        .fetch_one(&mut *tx)
        .await?;
    if current != special {
        let before = history::load_fields(&mut tx, INCIDENT, incident.id, &[], &[]).await?.unwrap_or_default();
        sqlx::query("update incidents.incident set retention_special = $2 where id = $1")
            .bind(incident.id)
            .bind(special)
            .execute(&mut *tx)
            .await?;
        touch_incident(&mut tx, &actor, incident.id, &before).await?;
    }
    tx.commit().await?;
    if current != special {
        audit(
            &auth,
            &user,
            "incidents.retention-changed",
            json!({ "incidentId": incident.id.to_string(), "dispatchNumber": incident.dispatch_number, "retentionSpecial": special }),
        )
        .await?;
    }
    ok(incident_response(&auth, &user, incident.id).await?)
}

/// The notes on the costs apply to the whole incident, not to one report; also after the reports are released. The
/// assessment as chargeable is not made here but in cost recovery, with the notice. After the release of the incident
/// for billing only those who may take it back change the notes (`incidents.billingReleasedReadOnly`).
async fn update_costs(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, COSTS).await?;
    let version = body.get("version").and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok());
    let notes = body.get("notes").and_then(Value::as_str).unwrap_or("").to_string();
    let incident_id = parse_id(&id)?;
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    // `incidents.costs` applies to the whole brigade, like releasing.
    let row = sqlx::query("select version, billing_released_at from incidents.incident where id = $1 for update")
        .bind(incident_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else { return Err(not_found()) };
    let current: i32 = row.get("version");
    // After the release for billing the costs and notes are fixed, except for those who may take the release back.
    if row.get::<Option<DateTime<Utc>>, _>("billing_released_at").is_some() && !may_change_after_release(&user) {
        return Err(forbidden_code("incidents.billingReleasedReadOnly", json!({})));
    }
    assert_version(current, version)?;
    let before = history::load_fields(&mut tx, INCIDENT, incident_id, &[], &[]).await?.unwrap_or_default();
    sqlx::query("update incidents.incident set notes = $2 where id = $1")
        .bind(incident_id)
        .bind(notes)
        .execute(&mut *tx)
        .await?;
    touch_incident(&mut tx, &actor, incident_id, &before).await?;
    tx.commit().await?;
    ok(incident_response(&auth, &user, incident_id).await?)
}

/// Adds the report of a department. Writers of that department may join any incident they know the ID of (e.g. from
/// `incidents/matches`), so a joint incident created by another department is not duplicated.
async fn add_report(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(mut body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, WRITE).await?;
    let department = body
        .get("departmentId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("departmentId", "Invalid input: expected string, received undefined"))
        .and_then(|d| crate::content::uuid_text("departmentId", d))?;
    if !can_write_for(&user, &department) {
        return Err(forbidden(WRITE));
    }
    let incident_id = parse_id(&id)?;
    // Content is saved only when times are given (`NewReportInput`).
    let has_times = body.get("times").is_some_and(|t| !t.is_null());
    let mut tx = auth.db.pool.begin().await?;
    let incident = sqlx::query("select id, alarmed_at from incidents.incident where id = $1 for update")
        .bind(incident_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    assert_billing_open(&mut tx, incident_id).await?;
    let exists: bool = sqlx::query_scalar("select exists(select 1 from incidents.report where incident_id = $1 and department_id = $2)")
        .bind(incident_id)
        .bind(&department)
        .fetch_one(&mut *tx)
        .await?;
    if exists {
        return Err(conflict("incidents.reportExists", json!({})));
    }
    let actor = actor(&user);
    let new = NewIncident {
        id: incident_id,
        alarmed_at: incident.get("alarmed_at"),
    };
    let report_id = create_report(&mut tx, &actor, &new, Owner::Department(&department), user.person_id.clone(), None).await?;
    if has_times {
        if let Some(object) = body.as_object_mut() {
            object.remove("departmentId");
            if object.get("authorPersonId").is_none_or(Value::is_null) {
                object.insert("authorPersonId".into(), json!(user.person_id));
            }
        }
        let content = Content::parse(body)?;
        let sql = format!("select {} from incidents.report where id = $1 for update", crate::access::REPORT_COLS);
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(report_id).fetch_one(&mut *tx).await?;
        save_report(&mut tx, &auth, &user, &ReportRow::from_row(&row), content).await?;
    }
    tx.commit().await?;
    events::publish_saved(&auth, report_id).await;
    created(report_response(&auth, &user, report_id).await?)
}

/// Deletes the incident and every report, including reports of brigade-wide units (e.g. the only EvD report). Every
/// report must be an unlocked draft; a submitted, released or locked report blocks the whole deletion.
async fn delete_incident(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = authorize(&auth, &jar, &headers, DELETE_REPORT).await?;
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let (incident, reports) = load_incident(&mut tx, &user, &id).await?;
    for report in &reports {
        assert_not_led(&auth.db.pool, report).await?;
        if report.released() || report.locked || report.status != "draft" {
            let status = if report.locked && report.status == "draft" { "locked".to_string() } else { report.status.clone() };
            return Err(conflict("incidents.incidentNotDeletable", json!({ "status": status })));
        }
    }
    let report_ids: Vec<String> = reports.iter().map(|r| r.id.to_string()).collect();
    if !report_ids.is_empty() {
        sqlx::query("delete from core.attachment where owner_type = 'incidents.report' and owner_id = any($1)")
            .bind(&report_ids)
            .execute(&mut *tx)
            .await?;
    }
    // Nest removes each report with orphanRemoval children (HistorySubscriber deleted entries when collections
    // are in the UoW). Historize children explicitly before the cascade, like `delete_report` / training sessions.
    for report in &reports {
        for table in [PERSONNEL, VEHICLE, PARTY, AGENCY] {
            delete_children(&mut tx, &actor, table, report.id).await?;
        }
        history::record_deleted(&mut tx, &actor, REPORT, report.id, None).await?;
    }
    history::record_deleted(&mut tx, &actor, INCIDENT, incident.id, None).await?;
    // The reports and their children go with the incident (foreign keys cascade).
    sqlx::query("delete from incidents.incident where id = $1")
        .bind(incident.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    for report in &reports {
        audit(
            &auth,
            &user,
            "incidents.report-deleted",
            json!({ "reportId": report.id.to_string(), "reportNumber": report.number, "dispatchNumber": incident.dispatch_number }),
        )
        .await?;
        // Receivers withdraw what is left of the reports (a deleted draft may have been released before).
        events::publish_unlocked(&auth, report.id, incident.id, "deleted").await;
    }
    audit(
        &auth,
        &user,
        "incidents.incident-deleted",
        json!({ "incidentId": incident.id.to_string(), "dispatchNumber": incident.dispatch_number }),
    )
    .await?;
    events::publish_deleted(&auth, incident.id, &incident.dispatch_number).await;
    Ok(StatusCode::NO_CONTENT)
}

// ----- reports -----

/// Saves the whole report content with the version the client loaded. Releasers lock the report by editing it.
async fn update_report(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, READ).await?;
    // `ReportUpdate`: the version is required.
    body_version(&body)?;
    let content = Content::parse(body)?;
    let mut tx = auth.db.pool.begin().await?;
    let report = load_report(&mut tx, &user, &id).await?;
    assert_write(&user, &report)?;
    save_report(&mut tx, &auth, &user, &report, content).await?;
    tx.commit().await?;
    events::publish_saved(&auth, report.id).await;
    ok(report_response(&auth, &user, report.id).await?)
}

/// Only an unlocked draft of a department can be deleted, and only with `incidents.reports.delete` (the administrator
/// role). A primary report only as the last department report of the incident. Deleting that last report deletes the
/// incident as well, with the drafts of brigade-wide units. Reports of units are removed by their module.
async fn delete_report(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = authorize(&auth, &jar, &headers, DELETE_REPORT).await?;
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let report = load_report(&mut tx, &user, &id).await?;
    if report.unit.is_some() {
        return Err(conflict("incidents.unitReportManaged", json!({})));
    }
    assert_not_led(&auth.db.pool, &report).await?;
    if report.released() {
        return Err(forbidden_code("incidents.reportReleased", json!({})));
    }
    if report.locked {
        return Err(forbidden_code(
            "incidents.reportLocked",
            json!({ "lockedBy": report.locked_by.clone().unwrap_or_default() }),
        ));
    }
    if report.status != "draft" {
        return Err(forbidden_code("incidents.notDraft", json!({ "status": report.status })));
    }
    let siblings: Vec<ReportRow> = incident_reports(&mut tx, report.incident_id)
        .await?
        .into_iter()
        .filter(|s| s.id != report.id)
        .collect();
    let department_siblings = siblings.iter().filter(|s| s.department_id.is_some()).count();
    if report.primary && department_siblings > 0 {
        return Err(conflict("incidents.primaryHasSiblings", json!({})));
    }
    let last_report = department_siblings == 0;
    // Without department reports the reports of the units go as well, while they are unlocked drafts.
    if last_report && siblings.iter().any(|s| s.status != "draft" || s.locked) {
        return Err(conflict("incidents.primaryHasSiblings", json!({})));
    }
    let dispatch_number: String = sqlx::query_scalar("select dispatch_number from incidents.incident where id = $1")
        .bind(report.incident_id)
        .fetch_one(&mut *tx)
        .await?;
    let mut deleted = vec![&report];
    if last_report {
        deleted.extend(siblings.iter());
    }
    // Nest `deleteIncident` removes attachments for every deleted report; `deleteReport` forgot that when the
    // last department report (and unit drafts) go — same end state, so clean them here too.
    let report_ids: Vec<String> = deleted.iter().map(|r| r.id.to_string()).collect();
    sqlx::query("delete from core.attachment where owner_type = 'incidents.report' and owner_id = any($1)")
        .bind(&report_ids)
        .execute(&mut *tx)
        .await?;
    // Nest `load` + REPORT_POPULATE: children of the deleted report leave history. When the last department
    // report removes unit siblings as well, historize their children too (orphanRemoval / HistorySubscriber).
    for r in &deleted {
        for table in [PERSONNEL, VEHICLE, PARTY, AGENCY] {
            delete_children(&mut tx, &actor, table, r.id).await?;
        }
        history::record_deleted(&mut tx, &actor, REPORT, r.id, None).await?;
    }
    if last_report {
        history::record_deleted(&mut tx, &actor, INCIDENT, report.incident_id, None).await?;
        sqlx::query("delete from incidents.incident where id = $1")
            .bind(report.incident_id)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query("delete from incidents.report where id = $1")
            .bind(report.id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    for r in &deleted {
        audit(
            &auth,
            &user,
            "incidents.report-deleted",
            json!({ "reportId": r.id.to_string(), "reportNumber": r.number, "dispatchNumber": dispatch_number }),
        )
        .await?;
    }
    if last_report {
        audit(
            &auth,
            &user,
            "incidents.incident-deleted",
            json!({ "incidentId": report.incident_id.to_string(), "dispatchNumber": dispatch_number }),
        )
        .await?;
    }
    // The drafts may have been released before (and unlocked since): receivers withdraw what is left of them.
    // (Nest publishes no `incidentDeleted` here, only for `DELETE incidents/:id`.)
    for r in &deleted {
        events::publish_unlocked(&auth, r.id, report.incident_id, "deleted").await;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Crew of the vehicle in the latest earlier report of the same department (persons and functions, no guests), so the
/// author takes it over with one click instead of adding everybody again.
async fn previous_crew(
    State(auth): State<AuthState>,
    jar: CookieJar, headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let report = load_report_read(&mut conn, &user, &id).await?;
    let none = json!({ "reportId": null, "dispatchNumber": null, "alarmedAt": null, "personnel": [] });
    let Some(vehicle_id) = query.get("vehicleId").filter(|v| !v.is_empty()) else {
        return Ok(Json(none));
    };
    let latest = sqlx::query(
        r#"select r.id, r.alarmed_at, i.dispatch_number
           from incidents.report_personnel p
           join incidents.report r on r.id = p.report_id
           join incidents.incident i on i.id = r.incident_id
           where p.vehicle_id = $1 and p.person_id is not null and r.id <> $2 and r.alarmed_at < $3
             and (($4::text is not null and r.department_id = $4) or ($4::text is null and r.unit = $5))
           order by r.alarmed_at desc limit 1"#,
    )
    .bind(vehicle_id)
    .bind(report.id)
    .bind(report.alarmed_at)
    .bind(&report.department_id)
    .bind(&report.unit)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(latest) = latest else { return Ok(Json(none)) };
    let latest_id: Uuid = latest.get("id");
    let crew = sqlx::query(
        r#"select person_id, function from incidents.report_personnel
           where report_id = $1 and vehicle_id = $2 and person_id is not null order by id"#,
    )
    .bind(latest_id)
    .bind(vehicle_id)
    .fetch_all(&mut *conn)
    .await?;
    // Persons whose processing is restricted (Art. 18) are not suggested again.
    let person_ids: Vec<String> = crew.iter().map(|r| r.get("person_id")).collect();
    let restricted = forga_core::privacy::restricted_ids(&auth.db.pool, Some(&person_ids)).await?;
    Ok(Json(json!({
        "reportId": latest_id.to_string(),
        "dispatchNumber": latest.get::<String, _>("dispatch_number"),
        "alarmedAt": iso(latest.get("alarmed_at")),
        "personnel": crew.iter()
            .filter(|r| !restricted.contains(&r.get::<String, _>("person_id")))
            .map(|r| json!({ "personId": r.get::<String, _>("person_id"), "function": r.get::<Option<String>, _>("function") }))
            .collect::<Vec<_>>(),
    })))
}

/// Like `load_report` without locking the row (reads).
async fn load_report_read(conn: &mut PgConnection, user: &AuthedUser, id: &str) -> ApiResult<ReportRow> {
    let id = parse_id(id)?;
    let sql = format!("select {} from incidents.report where id = $1", crate::access::REPORT_COLS);
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id).fetch_optional(conn).await?;
    let Some(row) = row else { return Err(not_found()) };
    let report = ReportRow::from_row(&row);
    if !report.can_read(user) {
        return Err(not_found());
    }
    Ok(report)
}

/// Saved states of the report for undo, newest first.
async fn revisions(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let mut conn = auth.db.pool.acquire().await?;
    let report = load_report_read(&mut conn, &user, &id).await?;
    let rows = sqlx::query("select id, saved_at, user_name, content from incidents.report_revision where report_id = $1 order by saved_at desc")
        .bind(report.id)
        .fetch_all(&mut *conn)
        .await?;
    Ok(Json(json!(rows
        .iter()
        .map(|r| {
            let content: Value = r.get("content");
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "savedAt": iso(r.get("saved_at")),
                "userName": r.get::<String, _>("user_name"),
                "personnelCount": content.get("personnel").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
            })
        })
        .collect::<Vec<_>>())))
}

/// Restores a saved state; this is a normal save and can itself be undone.
async fn restore(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, revision_id)): Path<(String, String)>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, READ).await?;
    let mut tx = auth.db.pool.begin().await?;
    let report = load_report(&mut tx, &user, &id).await?;
    assert_write(&user, &report)?;
    let revision_id = parse_id(&revision_id)?;
    let content: Value = sqlx::query_scalar("select content from incidents.report_revision where id = $1 and report_id = $2")
        .bind(revision_id)
        .bind(report.id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    // A restored version replaces the personnel as a whole; its entries belong to the author.
    let mut content = content;
    if let Some(object) = content.as_object_mut() {
        object.remove("version");
    }
    let mut content = Content::parse(content)?;
    for p in &mut content.personnel {
        p.booked_at = None;
    }
    save_report(&mut tx, &auth, &user, &report, content).await?;
    tx.commit().await?;
    events::publish_saved(&auth, report.id).await;
    ok(report_response(&auth, &user, report.id).await?)
}

/// Assigns the author of a report without changing its content (and without locking it).
async fn assign_author(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, READ).await?;
    let author = match body.get("authorPersonId") {
        None => return Err(invalid("authorPersonId", "Invalid input: expected string, received undefined")),
        Some(Value::Null) => None,
        Some(Value::String(s)) => Some(crate::content::uuid_text("authorPersonId", s)?),
        Some(_) => return Err(invalid("authorPersonId", "Invalid input: expected string, received number")),
    };
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let report = load_report(&mut tx, &user, &id).await?;
    if !report.can_write(&user) {
        return Err(forbidden(WRITE));
    }
    if report.released() {
        return Err(forbidden_code("incidents.reportReleased", json!({})));
    }
    if report.locked && !is_brigade(&user, RELEASE) {
        return Err(forbidden_code(
            "incidents.reportLocked",
            json!({ "lockedBy": report.locked_by.clone().unwrap_or_default() }),
        ));
    }
    assert_not_led(&auth.db.pool, &report).await?;
    if let Some(person) = &author {
        let known: bool = sqlx::query_scalar("select exists(select 1 from masterdata.person where id::text = $1)")
            .bind(person)
            .fetch_one(&mut *tx)
            .await?;
        if !known {
            return Err(bad("incidents.unknownPerson", json!({})));
        }
    }
    let before = history::load_fields(&mut tx, REPORT, report.id, REPORT_RENAMES, &[]).await?.unwrap_or_default();
    sqlx::query("update incidents.report set author_person_id = $2 where id = $1")
        .bind(report.id)
        .bind(&author)
        .execute(&mut *tx)
        .await?;
    touch_report(&mut tx, &actor, report.id, &before).await?;
    tx.commit().await?;
    ok(report_response(&auth, &user, report.id).await?)
}

async fn make_primary(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, READ).await?;
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let report = load_report(&mut tx, &user, &id).await?;
    assert_write(&user, &report)?;
    assert_not_led(&auth.db.pool, &report).await?;
    set_primary(&mut tx, &actor, report.id, report.incident_id, false).await?;
    tx.commit().await?;
    ok(report_response(&auth, &user, report.id).await?)
}

// ----- workflow -----

fn acknowledgement_key(rule: &str, subject: Option<&str>) -> String {
    format!("{rule}|{}", subject.unwrap_or(""))
}

/// The stored acknowledgements plus the new ones (the first reason of a warning counts); `None` if nothing is new.
fn with_acknowledgements(stored: &Value, user: &AuthedUser, new: &[(String, Option<String>, String)]) -> Option<Value> {
    let existing: Vec<Value> = stored.as_array().cloned().unwrap_or_default();
    let mut keys: Vec<String> = existing
        .iter()
        .map(|a| acknowledgement_key(text_of(a, "rule"), a.get("subject").and_then(Value::as_str)))
        .collect();
    let mut added = Vec::new();
    for (rule, subject, reason) in new {
        let key = acknowledgement_key(rule, subject.as_deref());
        if keys.contains(&key) {
            continue;
        }
        keys.push(key);
        added.push(json!({
            "rule": rule, "subject": subject, "reason": reason,
            "userId": user.id.to_string(), "at": iso(Utc::now()),
        }));
    }
    if added.is_empty() {
        return None;
    }
    let mut all = existing;
    all.extend(added);
    Some(Value::Array(all))
}

fn parse_acknowledgements(body: &Value) -> ApiResult<Vec<(String, Option<String>, String)>> {
    let mut out = Vec::new();
    let Some(list) = body.get("acknowledgements") else { return Ok(out) };
    let Some(list) = list.as_array() else {
        return Err(invalid("acknowledgements", "Invalid input: expected array"));
    };
    for (i, a) in list.iter().enumerate() {
        let rule = a
            .get("rule")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid(&format!("acknowledgements.{i}.rule"), "Invalid input: expected string"))?
            .to_string();
        let subject = a.get("subject").and_then(Value::as_str).map(str::to_string);
        let reason = text_of(a, "reason").trim().to_string();
        if reason.is_empty() {
            return Err(invalid(&format!("acknowledgements.{i}.reason"), "Too small: expected string to have >=1 characters"));
        }
        out.push((rule, subject, reason));
    }
    Ok(out)
}

fn findings_of(report: &Value) -> Vec<Value> {
    report.get("findings").and_then(Value::as_array).cloned().unwrap_or_default()
}

fn from_status(report: &ReportRow) -> Value {
    json!({ "from": report.status })
}

fn require_text(body: &Value, key: &str) -> ApiResult<String> {
    let value = body
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(key, "Invalid input: expected string, received undefined"))?
        .trim()
        .to_string();
    if value.is_empty() {
        return Err(invalid(key, "Too small: expected string to have >=1 characters"));
    }
    Ok(value)
}

/// Author reports the report as finished. Errors block; warnings need an acknowledgement with reason.
async fn submit(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, READ).await?;
    let acknowledgements = parse_acknowledgements(&body)?;
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let report = load_report(&mut tx, &user, &id).await?;
    assert_write(&user, &report)?;
    if report.status != "draft" {
        return Err(conflict("incidents.invalidTransition", from_status(&report)));
    }
    assert_not_led(&auth.db.pool, &report).await?;
    // The acknowledgements are stored only if the report is submitted: a refused submit changes nothing.
    let acknowledged = with_acknowledgements(&report.acknowledgements, &user, &acknowledgements);
    let effective = acknowledged.clone().unwrap_or_else(|| report.acknowledgements.clone());
    let findings = findings_of(&report_value(&auth, report.id, Some(effective.clone())).await?);
    let blocking: Vec<&Value> = findings
        .iter()
        .filter(|f| text_of(f, "level") == "error" && text_of(f, "rule") != "primary-missing")
        .collect();
    if !blocking.is_empty() {
        return Err(bad("incidents.findingsOpen", json!({ "findings": blocking })));
    }
    let open: Vec<&Value> = findings
        .iter()
        .filter(|f| text_of(f, "level") == "warning" && f.get("acknowledged").and_then(Value::as_bool) != Some(true))
        .collect();
    if !open.is_empty() {
        return Err(bad("incidents.warningsNotAcknowledged", json!({ "findings": open })));
    }
    let before = history::load_fields(&mut tx, REPORT, report.id, REPORT_RENAMES, &[]).await?.unwrap_or_default();
    // A person took the report into the workflow of f.orga: imports and the API leave it alone from now on.
    sqlx::query("update incidents.report set acknowledgements = $2, status = 'review', return_comment = null, managed_by = null where id = $1")
        .bind(report.id)
        .bind(&effective)
        .execute(&mut *tx)
        .await?;
    touch_report(&mut tx, &actor, report.id, &before).await?;
    tx.commit().await?;
    ok(report_response(&auth, &user, report.id).await?)
}

/// Returns a submitted report to its author; releasers for all departments, pre-reviewers for theirs. A report locked
/// by a releaser is returned only by releasers; the lock is lifted only with the permission to unlock.
async fn return_to_author(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, READ).await?;
    let comment = require_text(&body, "comment")?;
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let report = load_report(&mut tx, &user, &id).await?;
    if !report.can_review(&user) {
        return Err(forbidden(RELEASE));
    }
    if report.status != "review" {
        return Err(conflict("incidents.invalidTransition", from_status(&report)));
    }
    if report.locked && !is_brigade(&user, RELEASE) {
        return Err(forbidden_code(
            "incidents.reportLocked",
            json!({ "lockedBy": report.locked_by.clone().unwrap_or_default() }),
        ));
    }
    assert_not_led(&auth.db.pool, &report).await?;
    let unlock = is_brigade(&user, UNLOCK);
    let before = history::load_fields(&mut tx, REPORT, report.id, REPORT_RENAMES, &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update incidents.report set status = 'draft', return_comment = $2, managed_by = null,
               locked = case when $3 then false else locked end,
               locked_by = case when $3 then null else locked_by end,
               locked_at = case when $3 then null else locked_at end
           where id = $1"#,
    )
    .bind(report.id)
    .bind(&comment)
    .bind(unlock)
    .execute(&mut *tx)
    .await?;
    touch_report(&mut tx, &actor, report.id, &before).await?;
    let incident = sqlx::query("select dispatch_number, alarm_keyword from incidents.incident where id = $1")
        .bind(report.incident_id)
        .fetch_one(&mut *tx)
        .await?;
    let dispatch_number: String = incident.get("dispatch_number");
    let alarm_keyword: String = incident.get("alarm_keyword");
    tx.commit().await?;
    audit(
        &auth,
        &user,
        "incidents.report-returned",
        json!({ "reportId": report.id.to_string(), "reportNumber": report.number, "dispatchNumber": dispatch_number, "comment": comment }),
    )
    .await?;
    // Nest `tellAuthor`: mail + audit; never fails the return itself.
    tell_author(&auth, &user, &report, &alarm_keyword, &dispatch_number, &comment).await;
    ok(report_response(&auth, &user, report.id).await?)
}

/// Nest `tellAuthor`: e-mail to the author of a returned report (skips Art. 18 restricted authors).
async fn tell_author(
    auth: &AuthState,
    user: &AuthedUser,
    report: &ReportRow,
    alarm_keyword: &str,
    dispatch_number: &str,
    comment: &str,
) {
    let Some(author_person_id) = report.author_person_id.as_deref() else {
        return;
    };
    if let Err(error) = tell_author_inner(auth, user, report, author_person_id, alarm_keyword, dispatch_number, comment).await
    {
        tracing::warn!(
            report_id = %report.id,
            "notifying the author of a returned report failed: {error:?}"
        );
    }
}

async fn tell_author_inner(
    auth: &AuthState,
    user: &AuthedUser,
    report: &ReportRow,
    author_person_id: &str,
    alarm_keyword: &str,
    dispatch_number: &str,
    comment: &str,
) -> ApiResult<()> {
    if forga_core::privacy::is_restricted(&auth.db.pool, author_person_id).await? {
        return Ok(());
    }
    let Some(author) = sqlx::query(
        r#"select first_name, email from masterdata.person where id::text = $1"#,
    )
    .bind(author_person_id)
    .fetch_optional(&auth.db.pool)
    .await?
    else {
        return Ok(());
    };
    let email: String = author.get("email");
    if email.trim().is_empty() {
        return Ok(());
    }
    let first_name: String = author.get("first_name");
    let language: String = sqlx::query_scalar(
        r#"select language from core."user" where person_id::text = $1 and active limit 1"#,
    )
    .bind(author_person_id)
    .fetch_optional(&auth.db.pool)
    .await?
    .unwrap_or_else(|| "de".into());
    let de = language != "en";
    let date = if de {
        report.alarmed_at.with_timezone(&Berlin).format("%d.%m.%Y").to_string()
    } else {
        report.alarmed_at.with_timezone(&Berlin).format("%d/%m/%Y").to_string()
    };
    let subject = if de {
        format!("Einsatzbericht zurückgegeben: {date} {alarm_keyword}")
    } else {
        format!("Incident report returned: {date} {alarm_keyword}")
    };
    let hello = if de {
        format!("Hallo {first_name},")
    } else {
        format!("Hello {first_name},")
    };
    let returned = if de {
        format!(
            "{} hat Ihren Einsatzbericht vom {date} ({alarm_keyword} {dispatch_number}) zur Überarbeitung zurückgegeben:",
            user.display_name
        )
    } else {
        format!(
            "{} returned your incident report of {date} ({alarm_keyword} {dispatch_number}) for revision:",
            user.display_name
        )
    };
    let mut lines = vec![hello, String::new(), returned, String::new(), comment.to_string()];
    if let Some(link) = notifications::link(auth, &format!("/incidents/reports/{}", report.id)).await {
        lines.push(String::new());
        lines.push(link);
    }
    mail::send_mail(&auth.db.pool, &auth.config, &Mail::text(email, subject, lines.join("\n"))).await?;
    audit(
        auth,
        user,
        "incidents.author-notified",
        json!({ "reportId": report.id.to_string() }),
    )
    .await?;
    Ok(())
}

/// Releases a report for compensation (the payout is based on the report). Errors block; releasing acknowledges the
/// remaining warnings. The report gets locked. The release for billing is a separate act on the incident
/// ([`release_incident_billing`]).
async fn release_report(auth: &AuthState, user: &AuthedUser, id: &str) -> ApiResult<Uuid> {
    let level = "compensation";
    let target = "released-compensation";
    let actor = actor(user);
    let mut tx = auth.db.pool.begin().await?;
    let report = load_report(&mut tx, user, id).await?;
    // Only submitted reports are released (drafts are submitted first, with their warnings explained).
    if report.status != "review" {
        return Err(conflict("incidents.invalidTransition", from_status(&report)));
    }
    assert_not_led(&auth.db.pool, &report).await?;
    let findings = findings_of(&report_value(auth, report.id, None).await?);
    let blocking: Vec<&Value> = findings.iter().filter(|f| text_of(f, "level") == "error").collect();
    if !blocking.is_empty() {
        return Err(bad("incidents.findingsOpen", json!({ "findings": blocking })));
    }
    let open: Vec<(String, Option<String>, String)> = findings
        .iter()
        .filter(|f| text_of(f, "level") == "warning" && f.get("acknowledged").and_then(Value::as_bool) != Some(true))
        .map(|f| (text_of(f, "rule").to_string(), f.get("subject").and_then(Value::as_str).map(str::to_string), "released".to_string()))
        .collect();
    let acknowledgements = with_acknowledgements(&report.acknowledgements, user, &open).unwrap_or_else(|| report.acknowledgements.clone());
    let lock = is_brigade(user, RELEASE);
    let before = history::load_fields(&mut tx, REPORT, report.id, REPORT_RENAMES, &[]).await?.unwrap_or_default();
    // Released in f.orga: a new import must not take the release back.
    sqlx::query(
        r#"update incidents.report set acknowledgements = $2, status = $3, managed_by = null,
               locked = locked or $4, locked_by = case when $4 then $5 else locked_by end,
               locked_at = case when $4 then now() else locked_at end
           where id = $1"#,
    )
    .bind(report.id)
    .bind(&acknowledgements)
    .bind(target)
    .bind(lock)
    .bind(&user.display_name)
    .execute(&mut *tx)
    .await?;
    touch_report(&mut tx, &actor, report.id, &before).await?;
    let dispatch_number: String = sqlx::query_scalar("select dispatch_number from incidents.incident where id = $1")
        .bind(report.incident_id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    audit(
        auth,
        user,
        "incidents.report-released",
        json!({ "reportId": report.id.to_string(), "reportNumber": report.number, "dispatchNumber": dispatch_number, "level": level }),
    )
    .await?;
    // Nest `publishReleased`: compensation, respiratory protection and equipment take their data from the report.
    events::publish_released(auth, report.id, level).await;
    Ok(report.id)
}

/// A report is released for compensation only; `level` may be sent (`compensation`) but nothing else is accepted.
fn release_level(body: &Value) -> ApiResult<()> {
    match body.get("level").and_then(Value::as_str) {
        None | Some("compensation") => Ok(()),
        Some(_) => Err(invalid("level", "Invalid option: expected \"compensation\"")),
    }
}

async fn release(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, RELEASE).await?;
    release_level(&body)?;
    let id = release_report(&auth, &user, &id).await?;
    ok(report_response(&auth, &user, id).await?)
}

/// Error code of a failed action (Nest `errorCode`): unexpected errors give `incidents.releaseFailed`.
fn error_code(error: &ForgaError) -> String {
    match error.body.code.as_str() {
        "not_found" => "notFound".to_string(),
        "internal.error" => "incidents.releaseFailed".to_string(),
        code => code.to_string(),
    }
}

/// Releases several reports one after another, e.g. all error-free reports for review or all reports of an incident.
/// A report that cannot be released is reported back with its error code; the others are released.
async fn release_many(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, RELEASE).await?;
    release_level(&body)?;
    let ids = body
        .get("reportIds")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("reportIds", "Invalid input: expected array, received undefined"))?;
    if ids.is_empty() || ids.len() > 200 {
        return Err(invalid("reportIds", "Expected between 1 and 200 report IDs"));
    }
    let mut unique: Vec<String> = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        let id = id.as_str().ok_or_else(|| invalid(&format!("reportIds.{i}"), "Invalid UUID"))?;
        let id = crate::content::uuid_text(&format!("reportIds.{i}"), id)?;
        if !unique.contains(&id) {
            unique.push(id);
        }
    }
    let mut released = Vec::new();
    let mut failed = Vec::new();
    for id in unique {
        match release_report(&auth, &user, &id).await {
            Ok(_) => released.push(json!(id)),
            Err(error) => failed.push(json!({ "reportId": id, "code": error_code(&error) })),
        }
    }
    audit(
        &auth,
        &user,
        "incidents.reports-released",
        json!({ "level": "compensation", "released": released.len(), "failed": failed }),
    )
    .await?;
    ok(json!({ "released": released, "failed": failed }))
}

/// Publishes the release of all released reports of a period again (for modules installed later); the receivers replace
/// their data. Brigade-wide releasers only.
async fn republish(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, RELEASE).await?;
    if !is_brigade(&user, RELEASE) {
        return Err(forbidden(RELEASE));
    }
    let date = |key: &str| -> ApiResult<chrono::NaiveDate> {
        let text = body.get(key).and_then(Value::as_str).unwrap_or_default();
        chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").map_err(|_| invalid(key, "Invalid ISO date"))
    };
    let (from, to) = (date("from")?, date("to")?);
    let local_midnight = |day: chrono::NaiveDate| {
        day.and_hms_opt(0, 0, 0)
            .and_then(|t| Berlin.from_local_datetime(&t).earliest())
            .map(|t| t.with_timezone(&Utc))
    };
    let (start, end) = match (local_midnight(from), to.succ_opt().and_then(local_midnight)) {
        (Some(start), Some(end)) => (start, end),
        _ => return Err(invalid("from", "Invalid ISO date")),
    };
    let rows = sqlx::query_as::<_, (Uuid, String)>(
        "select id, status from incidents.report where status = 'released-compensation' and alarmed_at >= $1 and alarmed_at < $2 order by alarmed_at",
    )
    .bind(start)
    .bind(end)
    .fetch_all(&auth.db.pool)
    .await?;
    for (id, _) in &rows {
        events::publish_released(&auth, *id, "compensation").await;
    }
    ok(json!({ "reports": rows.len() }))
}

/// Parallel operation with MP-Feuer: a releaser continues an imported report in f.orga; later imports leave it alone.
async fn take_over(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, RELEASE).await?;
    if !is_brigade(&user, RELEASE) {
        return Err(forbidden(RELEASE));
    }
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let report = load_report(&mut tx, &user, &id).await?;
    if report.managed_by.as_deref() != Some("mp-feuer") {
        return Err(conflict("incidents.notFromMpFeuer", json!({})));
    }
    let before = history::load_fields(&mut tx, REPORT, report.id, REPORT_RENAMES, &[]).await?.unwrap_or_default();
    sqlx::query("update incidents.report set managed_by = null where id = $1")
        .bind(report.id)
        .execute(&mut *tx)
        .await?;
    touch_report(&mut tx, &actor, report.id, &before).await?;
    let dispatch_number: String = sqlx::query_scalar("select dispatch_number from incidents.incident where id = $1")
        .bind(report.incident_id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    audit(
        &auth,
        &user,
        "incidents.report-taken-over",
        json!({ "reportId": report.id.to_string(), "reportNumber": report.number, "dispatchNumber": dispatch_number }),
    )
    .await?;
    ok(report_response(&auth, &user, report.id).await?)
}

/// The statistics guard of the incident release: statistics belong to the incident, so releasing an incident with a
/// counted keyword waits for them (`incidents.statisticsMissing`), unless the setting `statisticsRequired` is off or
/// the incident is excluded from the statistics (`statistics_excluded`).
async fn assert_statistics_present(conn: &mut PgConnection, pool: &sqlx::PgPool, incident_id: Uuid) -> ApiResult<()> {
    if !statistics_required(&settings(pool).await?) {
        return Ok(());
    }
    let row = sqlx::query(
        r#"select i.statistics is null and not i.statistics_excluded and k.main_type is not null as missing, i.alarmed_at
           from incidents.incident i left join incidents.alarm_keyword k on k.key = i.alarm_keyword where i.id = $1"#,
    )
    .bind(incident_id)
    .fetch_one(&mut *conn)
    .await?;
    // Once the annual statistics of the year are closed nobody can set them any more: the release must not wait.
    let closed: bool = sqlx::query_scalar("select exists(select 1 from incidents.statistics_year where year = $1 and closed_at is not null)")
        .bind(berlin_year(row.get("alarmed_at")))
        .fetch_one(&mut *conn)
        .await?;
    if row.get::<bool, _>("missing") && !closed {
        return Err(bad("incidents.statisticsMissing", json!({})));
    }
    Ok(())
}

/// Releases the incident for billing (Kostenersatz): all reports of the incident must be released for compensation,
/// and there is at least one. Releasers (`incidents.reports.release`, brigade-wide) do it; the reports are locked and
/// no report changes until the release is taken back. Publishes
/// `incidents.incident.billing-released`.
async fn release_incident_billing(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, RELEASE).await?;
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let (incident, reports) = load_incident(&mut tx, &user, &id).await?;
    // Repeating the release changes nothing (and publishes nothing).
    if incident.billing_released_at.is_some() {
        tx.rollback().await?;
        return ok(incident_response(&auth, &user, incident.id).await?);
    }
    let open: Vec<Value> = reports
        .iter()
        .filter(|r| r.status != "released-compensation")
        .map(|r| json!({ "reportId": r.id.to_string(), "reportNumber": r.number, "status": r.status }))
        .collect();
    if reports.is_empty() || !open.is_empty() {
        return Err(conflict("incidents.reportsNotReleased", json!({ "reports": open })));
    }
    assert_statistics_present(&mut tx, &auth.db.pool, incident.id).await?;
    let before = history::load_fields(&mut tx, INCIDENT, incident.id, &[], &[]).await?.unwrap_or_default();
    sqlx::query("update incidents.incident set billing_released_at = now(), billing_released_by = $2 where id = $1")
        .bind(incident.id)
        .bind(&user.display_name)
        .execute(&mut *tx)
        .await?;
    touch_incident(&mut tx, &actor, incident.id, &before).await?;
    // Locked like every released report, reports released earlier without a lock included. A person acted on the
    // reports: an import no longer touches them (`managed_by`), like after `release_report`.
    for report in reports.iter().filter(|r| !r.locked || r.managed_by.is_some()) {
        let before = history::load_fields(&mut tx, REPORT, report.id, REPORT_RENAMES, &[]).await?.unwrap_or_default();
        sqlx::query(
            "update incidents.report set locked_by = case when locked then locked_by else $2 end, locked_at = case when locked then locked_at else now() end, locked = true, managed_by = null where id = $1",
        )
            .bind(report.id)
            .bind(&user.display_name)
            .execute(&mut *tx)
            .await?;
        touch_report(&mut tx, &actor, report.id, &before).await?;
    }
    tx.commit().await?;
    audit(
        &auth,
        &user,
        "incidents.incident-billing-released",
        json!({ "incidentId": incident.id.to_string(), "dispatchNumber": incident.dispatch_number, "reports": reports.len() }),
    )
    .await?;
    events::publish_billing_released(&auth, incident.id, &incident.dispatch_number).await;
    ok(incident_response(&auth, &user, incident.id).await?)
}

/// Takes the release of the incident for billing back (with a reason): costs, statistics and the reports can be
/// changed again (the reports stay released for compensation until they are unlocked one by one). Publishes
/// `incidents.incident.billing-unreleased`.
async fn unrelease_incident_billing(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize_any(&auth, &jar, &headers, &[UNLOCK, RELEASE]).await?;
    let reason = require_text(&body, "reason")?;
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    let (incident, reports) = load_incident(&mut tx, &user, &id).await?;
    // Repeating the un-release changes nothing (and publishes nothing).
    if incident.billing_released_at.is_none() {
        tx.rollback().await?;
        return ok(incident_response(&auth, &user, incident.id).await?);
    }
    // An issued notice rests on the release: the notice is cancelled in the cost recovery first.
    if let Some(number) = live_notice(&mut tx, incident.id, true).await? {
        return Err(conflict("incidents.billingNoticeIssued", json!({ "number": number })));
    }
    let before = history::load_fields(&mut tx, INCIDENT, incident.id, &[], &[]).await?.unwrap_or_default();
    sqlx::query("update incidents.incident set billing_released_at = null, billing_released_by = null where id = $1")
        .bind(incident.id)
        .execute(&mut *tx)
        .await?;
    touch_incident(&mut tx, &actor, incident.id, &before).await?;
    // A person took the release back: an import must not release the incident again.
    for report in reports.iter().filter(|r| r.managed_by.is_some()) {
        let before = history::load_fields(&mut tx, REPORT, report.id, REPORT_RENAMES, &[]).await?.unwrap_or_default();
        sqlx::query("update incidents.report set managed_by = null where id = $1")
            .bind(report.id)
            .execute(&mut *tx)
            .await?;
        touch_report(&mut tx, &actor, report.id, &before).await?;
    }
    tx.commit().await?;
    audit(
        &auth,
        &user,
        "incidents.incident-billing-unreleased",
        json!({ "incidentId": incident.id.to_string(), "dispatchNumber": incident.dispatch_number, "reason": reason }),
    )
    .await?;
    events::publish_billing_unreleased(&auth, incident.id, &incident.dispatch_number, &reason).await;
    ok(incident_response(&auth, &user, incident.id).await?)
}

/// Lifts the lock (the holders of `incidents.reports.unlock` and the releasers, who locked the report by releasing it); a locked draft can only go back to `draft`, a released report to `review` or `draft`.
async fn unlock(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize_any(&auth, &jar, &headers, &[UNLOCK, RELEASE]).await?;
    let reason = require_text(&body, "reason")?;
    let to_status = match body.get("toStatus").and_then(Value::as_str) {
        None => "review",
        Some(s @ ("draft" | "review")) => s,
        Some(_) => return Err(invalid("toStatus", "Invalid option: expected one of \"draft\"|\"review\"")),
    };
    let actor = actor(&user);
    let mut tx = auth.db.pool.begin().await?;
    lock_incident_of_report(&mut tx, &id).await?;
    let report = load_report(&mut tx, &user, &id).await?;
    if !report.locked && !report.released() {
        return Err(conflict("incidents.notLocked", json!({})));
    }
    // A locked draft was never submitted: it stays a draft, so submitting and its warnings are not skipped.
    if report.status == "draft" && to_status != "draft" {
        return Err(conflict("incidents.invalidTransition", from_status(&report)));
    }
    assert_not_led(&auth.db.pool, &report).await?;
    // The incident release for billing rests on the released reports: take it back first.
    assert_billing_open(&mut tx, report.incident_id).await?;
    let before = history::load_fields(&mut tx, REPORT, report.id, REPORT_RENAMES, &[]).await?.unwrap_or_default();
    // Corrected in f.orga from now on; a new import would otherwise restore the state of MP-Feuer.
    sqlx::query("update incidents.report set locked = false, managed_by = null, locked_by = null, locked_at = null, status = $2 where id = $1")
        .bind(report.id)
        .bind(to_status)
        .execute(&mut *tx)
        .await?;
    touch_report(&mut tx, &actor, report.id, &before).await?;
    let dispatch_number: String = sqlx::query_scalar("select dispatch_number from incidents.incident where id = $1")
        .bind(report.incident_id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    audit(
        &auth,
        &user,
        "incidents.report-unlocked",
        json!({
            "reportId": report.id.to_string(), "reportNumber": report.number, "dispatchNumber": dispatch_number,
            "reason": reason, "toStatus": to_status,
        }),
    )
    .await?;
    events::publish_unlocked(&auth, report.id, report.incident_id, &reason).await;
    // The corrected report counts as a draft again until it is released.
    events::publish_saved(&auth, report.id).await;
    ok(report_response(&auth, &user, report.id).await?)
}

/// Nest `POST open-reports/remind`: one e-mail per author with their open drafts and findings.
async fn remind_authors(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, READ).await?;
    let unit_reviewer = UNITS.iter().any(|u| grant(&user, u.review_permission).is_some());
    if !is_brigade(&user, RELEASE) && grant(&user, REVIEW).is_none() && !unit_reviewer {
        return Err(forbidden(RELEASE));
    }
    let person_ids: Vec<String> = body
        .get("personIds")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if person_ids.is_empty() {
        return Err(invalid("personIds", "Too small: expected array to have >=1 items"));
    }
    let message = body
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let report_rows = sqlx::query(
        r#"select r.id, r.department_id, r.unit, r.author_person_id, r.alarmed_at,
                  i.dispatch_number, i.alarm_keyword
           from incidents.report r
           join incidents.incident i on i.id = r.incident_id
           where r.status = 'draft' and r.author_person_id = any($1)
           order by r.alarmed_at asc"#,
    )
    .bind(&person_ids)
    .fetch_all(&auth.db.pool)
    .await?;
    let visible: Vec<_> = report_rows
        .into_iter()
        .filter(|r| {
            can_review(
                &user,
                r.get::<Option<String>, _>("department_id").as_deref(),
                r.get::<Option<String>, _>("unit").as_deref(),
            )
        })
        .collect();

    let restricted = forga_core::privacy::restricted_ids(&auth.db.pool, Some(&person_ids)).await?;

    let authors = sqlx::query(
        r#"select id::text as id, first_name, last_name, email from masterdata.person where id::text = any($1)"#,
    )
    .bind(&person_ids)
    .fetch_all(&auth.db.pool)
    .await?;

    let departments: HashMap<String, String> = sqlx::query("select id::text as id, name from masterdata.department")
        .fetch_all(&auth.db.pool)
        .await?
        .into_iter()
        .map(|r| (r.get("id"), r.get("name")))
        .collect();

    let mut sent = Vec::new();
    let mut missing_email = Vec::new();
    for author in &authors {
        let id: String = author.get("id");
        if restricted.contains(&id) {
            continue;
        }
        let own: Vec<_> = visible
            .iter()
            .filter(|r| r.get::<Option<String>, _>("author_person_id").as_deref() == Some(id.as_str()))
            .collect();
        if own.is_empty() {
            continue;
        }
        let first: String = author.get("first_name");
        let last: String = author.get("last_name");
        let name = format!("{first} {last}");
        let email: String = author.get("email");
        if email.trim().is_empty() {
            missing_email.push(name);
            continue;
        }
        let language: String = sqlx::query_scalar(
            r#"select language from core."user" where person_id::text = $1 and active limit 1"#,
        )
        .bind(&id)
        .fetch_optional(&auth.db.pool)
        .await?
        .unwrap_or_else(|| "de".into());
        let de = language != "en";
        let subject = if de {
            format!("Offene Einsatzberichte ({})", own.len())
        } else {
            format!("Open incident reports ({})", own.len())
        };
        let intro = if de {
            "folgende Einsatzberichte sind noch offen:"
        } else {
            "the following incident reports are still open:"
        };
        let hello = if de {
            format!("Hallo {first},")
        } else {
            format!("Hello {first},")
        };
        let regards = if de { "Viele Grüße" } else { "Kind regards" };
        let mut lines = Vec::new();
        for r in &own {
            let report_id: Uuid = r.get("id");
            let findings = report_value(&auth, report_id, None).await?;
            let open = findings
                .get("findings")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter(|f| {
                            let level = f.get("level").and_then(Value::as_str).unwrap_or("error");
                            level == "error" || f.get("acknowledged").and_then(Value::as_bool) != Some(true)
                        })
                        .count()
                })
                .unwrap_or(0);
            let points = if open == 0 {
                if de {
                    "bereit zum Fertigmelden".to_string()
                } else {
                    "ready to submit".to_string()
                }
            } else if de {
                if open == 1 {
                    "1 offener Punkt".into()
                } else {
                    format!("{open} offene Punkte")
                }
            } else if open == 1 {
                "1 open point".into()
            } else {
                format!("{open} open points")
            };
            let alarmed_at: DateTime<Utc> = r.get("alarmed_at");
            let date = if de {
                alarmed_at.with_timezone(&Berlin).format("%d.%m.%Y").to_string()
            } else {
                alarmed_at.with_timezone(&Berlin).format("%d/%m/%Y").to_string()
            };
            let owner = if let Some(dept) = r.get::<Option<String>, _>("department_id") {
                departments.get(&dept).cloned().unwrap_or_default()
            } else if let Some(unit) = get_unit(r.get::<Option<String>, _>("unit").as_deref()) {
                if de {
                    unit.short_label.0.to_string()
                } else {
                    unit.short_label.1.to_string()
                }
            } else {
                String::new()
            };
            lines.push(format!(
                "- {date} {} {} ({owner}): {points}",
                r.get::<String, _>("alarm_keyword"),
                r.get::<String, _>("dispatch_number"),
            ));
        }
        let mut body_lines = vec![hello, String::new(), intro.to_string(), String::new()];
        body_lines.extend(lines);
        body_lines.push(String::new());
        if !message.is_empty() {
            body_lines.push(message.clone());
            body_lines.push(String::new());
        }
        body_lines.push(regards.to_string());
        body_lines.push(user.display_name.clone());
        let text = body_lines.join("\n");
        mail::send_mail(&auth.db.pool, &auth.config, &Mail::text(email, subject, text)).await?;
        sent.push(name);
    }
    audit(
        &auth,
        &user,
        "incidents.authors-reminded",
        json!({ "sent": sent, "missingEmail": missing_email }),
    )
    .await?;
    ok(json!({ "sent": sent, "missingEmail": missing_email }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statistics_get_defaults_and_main_type_requirements() {
        let ok = parse_statistics(json!({ "mainType": "other" })).unwrap();
        assert_eq!(ok["ownMunicipality"], json!(true));
        assert_eq!(ok["rescued"], json!(0));
        assert!(parse_statistics(json!({ "mainType": "fire" })).is_err());
        assert!(parse_statistics(json!({ "mainType": "fire", "fireSize": "large" })).is_ok());
        assert!(parse_statistics(json!({ "mainType": "technical-assistance" })).is_err());
        assert!(parse_statistics(json!({ "mainType": "other", "rescued": 1, "rescuedSmokeInhalation": 2 })).is_err());
        assert!(parse_statistics(json!({ "mainType": "nonsense" })).is_err());
    }

    #[test]
    fn numbers_follow_the_highest_used() {
        let used = vec!["2026-001".to_string(), "2026-007".to_string(), "2025-099".to_string()];
        assert_eq!(highest_number(&used, "2026-"), 7);
        assert_eq!(highest_number(&[], "2026-"), 0);
    }

    #[test]
    fn incident_input_validates_number_and_coordinates() {
        let body = |v: Value| serde_json::from_value::<IncidentBody>(v).unwrap();
        let ok = body(json!({ "alarmKeyword": "B1", "alarmedAt": "2026-11-24T10:00:00Z", "dispatchNumber": " L-1 " }));
        assert_eq!(incident_input(&ok).unwrap().dispatch_number.as_deref(), Some("L-1"));
        let empty = body(json!({ "alarmKeyword": "B1", "alarmedAt": "2026-11-24T10:00:00Z", "dispatchNumber": "  " }));
        assert!(incident_input(&empty).is_err());
        let far = body(json!({ "alarmKeyword": "B1", "alarmedAt": "2026-11-24T10:00:00Z", "location": { "latitude": 91 } }));
        assert!(incident_input(&far).is_err());
    }

    #[test]
    fn release_codes_follow_nest() {
        assert_eq!(error_code(&ForgaError::not_found()), "notFound");
        assert_eq!(error_code(&bad("incidents.findingsOpen", json!({}))), "incidents.findingsOpen");
    }

    #[tokio::test]
    async fn routes_register_without_overlap() {
        use forga_core::config::Config;
        use forga_core::db::Db;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://forga:forga@localhost:1/forga")
            .unwrap();
        let config = Config {
            database_url: String::new(),
            stage: "test".into(),
            public_url: None,
            trust_proxy: None,
            secure_cookies: false,
            secret_key: None,
            setup_token: None,
            listen: String::new(),
            rust_modules: Default::default(),
            login_lock: false,
        };
        let auth = AuthState { db: Db { pool }, config: std::sync::Arc::new(config) };
        let _ = crate::routes(auth);
    }
}
