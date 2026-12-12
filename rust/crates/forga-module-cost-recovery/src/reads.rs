//! Cost-recovery read surfaces (Nest `NoticesController` GETs): notice list filters, candidates,
//! notice detail / incident, incident-card notices and offense, address book.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::access;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_permission, require_user};
use forga_core::validate::berlin_day_start;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::calculation::total_of;
use crate::incident_calc::{clean_location, suggest_offense};
use crate::write::{READ, WRITE};
use crate::{is_overdue, refund_due, to_notice_dto, NOTICE_COLUMNS};

const ENDED: &[&str] = &["cancelled", "amended", "discarded"];
const UNIT_SHORT: &[(&str, &str)] = &[("duty-officer", "EvD")];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/cost-recovery/notices", get(list_notices))
        .route("/api/cost-recovery/notices/{id}", get(get_notice))
        .route("/api/cost-recovery/notices/{id}/incident", get(notice_incident))
        .route(
            "/api/cost-recovery/incidents/{incident_id}/summary",
            get(incident_summary),
        )
        .route("/api/cost-recovery/candidates", get(candidates))
        .route(
            "/api/cost-recovery/incidents/{incident_id}/notices",
            get(of_incident),
        )
        .route(
            "/api/cost-recovery/incidents/{incident_id}/assessment",
            get(get_assessment),
        )
        .route("/api/cost-recovery/debtors", get(debtors))
        .with_state(auth)
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NoticeFilter {
    pub status: Option<String>,
    pub year: Option<i32>,
    pub q: Option<String>,
    pub overdue: Option<String>,
    pub refund: Option<String>,
    pub ids: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct CandidatesQuery {
    from: Option<String>,
    to: Option<String>,
}

fn berlin_today() -> String {
    Utc::now()
        .with_timezone(&Berlin)
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

fn berlin_year(at: DateTime<Utc>) -> i32 {
    at.with_timezone(&Berlin).year()
}

/// Nest notices `words(q)`: join-style haystack (not MikroORM `wordsWhere`).
/// Nest splits on whitespace/`,`/`;` with **no** 8-word cap (`searchWords` is for global search only).
pub(crate) fn notice_words(query: &str) -> Vec<String> {
    query
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(|w| w.to_lowercase())
        .collect()
}

fn words(query: &str) -> Vec<String> {
    notice_words(query)
}

/// Nest `find` SQL-side filters: `ids` / `status` / `year` (Berlin calendar). `q` / overdue / refund stay in memory.
pub(crate) struct NoticeSqlFilter {
    pub sql: String,
    pub statuses: Option<Vec<String>>,
    pub ids: Option<Vec<Uuid>>,
    pub year_from: Option<DateTime<Utc>>,
    pub year_to: Option<DateTime<Utc>>,
    /// Soft ILIKE prefilter for `q` (Nest loads then filters; we narrow candidates, then re-check join-style).
    pub q_likes: Vec<String>,
}

pub(crate) fn notice_sql_filter(filter: &NoticeFilter, start_param: usize) -> NoticeSqlFilter {
    let mut param = start_param;
    let mut parts: Vec<String> = Vec::new();
    let mut statuses: Option<Vec<String>> = None;
    let mut ids: Option<Vec<Uuid>> = None;
    let mut year_from = None;
    let mut year_to = None;

    if let Some(raw) = &filter.ids {
        let parsed: Vec<Uuid> = raw
            .split(',')
            .filter(|p| !p.is_empty())
            .filter_map(|s| Uuid::parse_str(s).ok())
            .collect();
        if !parsed.is_empty() {
            parts.push(format!("id = any(${param}::uuid[])"));
            param += 1;
            ids = Some(parsed);
        }
    }
    if let Some(raw) = &filter.status {
        let wanted: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect();
        if !wanted.is_empty() {
            parts.push(format!("status = any(${param}::text[])"));
            param += 1;
            statuses = Some(wanted);
        }
    }
    if let Some(year) = filter.year {
        if let (Ok(from), Ok(to)) = (
            berlin_day_start(&format!("{year}-01-01")),
            berlin_day_start(&format!("{}-01-01", year + 1)),
        ) {
            parts.push(format!("alarmed_at >= ${param} and alarmed_at < ${}", param + 1));
            param += 2;
            year_from = Some(from);
            year_to = Some(to);
        }
    }

    let q_words = words(filter.q.as_deref().unwrap_or(""));
    let mut q_likes = Vec::new();
    if !q_words.is_empty() {
        // Candidate prefilter: every word must hit a scalar field or debtors JSON text (Nest join-style recheck follows).
        let mut ands = Vec::new();
        for _ in &q_words {
            ands.push(format!(
                "(number ilike ${param} escape '\\' \
                  or dispatch_number ilike ${param} escape '\\' \
                  or alarm_keyword ilike ${param} escape '\\' \
                  or cash_reference ilike ${param} escape '\\' \
                  or location ilike ${param} escape '\\' \
                  or debtors::text ilike ${param} escape '\\')"
            ));
            param += 1;
        }
        parts.push(format!("({})", ands.join(" and ")));
        q_likes = q_words
            .into_iter()
            .map(|w| forga_core::data_api::like_word(&w))
            .collect();
    }

    let sql = if parts.is_empty() {
        String::new()
    } else {
        format!(" where {}", parts.join(" and "))
    };
    NoticeSqlFilter {
        sql,
        statuses,
        ids,
        year_from,
        year_to,
        q_likes,
    }
}

/// Load notices with Nest SQL filters (`ids`/`status`/`year`) plus optional `q` candidate prefilter.
pub(crate) async fn fetch_notices(
    pool: &PgPool,
    filter: &NoticeFilter,
) -> Result<Vec<sqlx::postgres::PgRow>, sqlx::Error> {
    let sql_filter = notice_sql_filter(filter, 1);
    let sql = format!(
        "select {NOTICE_COLUMNS} from cost_recovery.notice{} order by alarmed_at desc, number desc",
        sql_filter.sql
    );
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
    if let Some(ids) = &sql_filter.ids {
        q = q.bind(ids);
    }
    if let Some(statuses) = &sql_filter.statuses {
        q = q.bind(statuses);
    }
    if let Some(from) = sql_filter.year_from {
        q = q.bind(from);
    }
    if let Some(to) = sql_filter.year_to {
        q = q.bind(to);
    }
    for like in &sql_filter.q_likes {
        q = q.bind(like);
    }
    q.fetch_all(pool).await
}

fn berlin_day_after(date: &str) -> ApiResult<DateTime<Utc>> {
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| {
        forga_core::validate::invalid("date", "Invalid ISO date")
    })?;
    let next = day.succ_opt().ok_or_else(|| {
        forga_core::validate::invalid("date", "Invalid ISO date")
    })?;
    berlin_day_start(&next.format("%Y-%m-%d").to_string())
}

fn iso(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn iso_opt(ts: Option<DateTime<Utc>>) -> Value {
    match ts {
        Some(t) => json!(iso(t)),
        None => Value::Null,
    }
}

fn location_parts(location: &Value) -> (String, String) {
    let street = [
        location.get("street").and_then(Value::as_str).unwrap_or(""),
        location
            .get("houseNumber")
            .and_then(Value::as_str)
            .unwrap_or(""),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    let city = [
        location
            .get("postalCode")
            .and_then(Value::as_str)
            .unwrap_or(""),
        location.get("city").and_then(Value::as_str).unwrap_or(""),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    let district = location
        .get("district")
        .and_then(Value::as_str)
        .unwrap_or("");
    let text = [street.as_str(), city.as_str(), district]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let object = location
        .get("object")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    (clean_location(&text), object)
}

fn unit_label(unit: Option<&str>) -> String {
    unit.and_then(|u| {
        UNIT_SHORT
            .iter()
            .find(|(k, _)| *k == u)
            .map(|(_, s)| (*s).to_string())
    })
    .unwrap_or_else(|| unit.unwrap_or("").to_string())
}

fn can_read_reports(user: &AuthedUser, department_id: Option<&str>) -> bool {
    match department_id {
        Some(id) => access::can_in(user, "incidents.reports.read", id),
        None => access::is_brigade(user, "incidents.reports.read"),
    }
}

/// Nest `mayReadIncident`: cost notices / costs, or any report of the incident the user may read.
async fn may_read_incident(pool: &PgPool, user: &AuthedUser, incident_id: &str) -> ApiResult<bool> {
    if ["cost-recovery.read", "cost-recovery.write", "incidents.costs"]
        .iter()
        .any(|p| AuthState::can(user, p))
    {
        return Ok(true);
    }
    if !AuthState::can(user, "incidents.reports.read") {
        return Ok(false);
    }
    let id = match Uuid::parse_str(incident_id) {
        Ok(id) => id,
        Err(_) => return Ok(false),
    };
    let exists: Option<bool> =
        sqlx::query_scalar("select true from incidents.incident where id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    if exists.is_none() {
        return Ok(false);
    }
    let rows = sqlx::query("select department_id from incidents.report where incident_id = $1")
        .bind(id)
        .fetch_all(pool)
        .await?;
    Ok(rows.iter().any(|r| {
        let dept: Option<Uuid> = r.get("department_id");
        can_read_reports(user, dept.map(|d| d.to_string()).as_deref())
    }))
}

pub(crate) fn notice_matches(row: &sqlx::postgres::PgRow, filter: &NoticeFilter, today: &str) -> bool {
    let id: Uuid = row.get("id");
    if let Some(ids) = &filter.ids {
        let wanted: Vec<&str> = ids.split(',').filter(|p| !p.is_empty()).collect();
        if !wanted.is_empty() && !wanted.contains(&id.to_string().as_str()) {
            return false;
        }
    }
    let status: String = row.get("status");
    if let Some(statuses) = &filter.status {
        let wanted: Vec<&str> = statuses.split(',').filter(|p| !p.is_empty()).collect();
        if !wanted.is_empty() && !wanted.contains(&status.as_str()) {
            return false;
        }
    }
    if let Some(year) = filter.year {
        let alarmed: DateTime<Utc> = row.get("alarmed_at");
        if berlin_year(alarmed) != year {
            return false;
        }
    }
    let positions: Value = row.get("positions");
    let payments: Value = row.get("payments");
    let reminders: Value = row.get("reminders");
    let due_on: Option<String> = row.get("due_on");
    if filter.overdue.as_deref() == Some("true")
        && !is_overdue(
            &status,
            due_on.as_deref(),
            &reminders,
            &positions,
            &payments,
            today,
        )
    {
        return false;
    }
    if filter.refund.as_deref() == Some("true") && refund_due(&status, &positions, &payments) <= 0.0 {
        return false;
    }
    let query = words(filter.q.as_deref().unwrap_or(""));
    if !query.is_empty() {
        let debtors: Value = row.get("debtors");
        let debtor_names = debtors
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|d| d.get("name").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        let text = format!(
            "{} {} {} {} {} {}",
            row.get::<String, _>("number"),
            row.get::<String, _>("dispatch_number"),
            row.get::<String, _>("alarm_keyword"),
            row.get::<String, _>("cash_reference"),
            row.get::<String, _>("location"),
            debtor_names
        )
        .to_lowercase();
        if !query.iter().all(|w| text.contains(w)) {
            return false;
        }
    }
    true
}

async fn list_notices(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
    Query(filter): Query<NoticeFilter>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let today = berlin_today();
    let rows = fetch_notices(&auth.db.pool, &filter).await?;
    Ok(Json(json!(rows
        .iter()
        .filter(|r| notice_matches(r, &filter, &today))
        .map(|r| to_notice_dto(r, &today))
        .collect::<Vec<_>>())))
}

async fn get_notice(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let uuid = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let today = berlin_today();
    let sql = format!("select {NOTICE_COLUMNS} from cost_recovery.notice where id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(uuid)
        .fetch_optional(&auth.db.pool)
        .await?
        .ok_or_else(ForgaError::not_found)?;
    Ok(Json(to_notice_dto(&row, &today)))
}

async fn of_incident(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
    Path(incident_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let rows = sqlx::query(
        r#"select id, number, status, positions, issued_at, created_at
           from cost_recovery.notice
           where incident_id = $1
           order by created_at asc"#,
    )
    .bind(&incident_id)
    .fetch_all(&auth.db.pool)
    .await?;
    let out: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let positions: Value = r.get("positions");
            let issued_at: Option<DateTime<Utc>> = r.get("issued_at");
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "number": r.get::<String, _>("number"),
                "status": r.get::<String, _>("status"),
                "total": total_of(&positions),
                "issuedAt": iso_opt(issued_at),
            })
        })
        .collect();
    Ok(Json(json!(out)))
}

/// The assessment of an incident for the incident page and the notice: `chargeable` is `null` while nobody assessed it;
/// `locked` once a notice is in effect (the assessment then stays as it is).
async fn get_assessment(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
    Path(incident_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let unknown = || ForgaError::new(axum::http::StatusCode::NOT_FOUND, "cost-recovery.unknownIncident");
    let id = Uuid::parse_str(&incident_id).map_err(|_| unknown())?;
    let exists: Option<bool> = sqlx::query_scalar("select true from incidents.incident where id = $1")
        .bind(id)
        .fetch_optional(&auth.db.pool)
        .await?;
    if exists.is_none() {
        return Err(unknown());
    }
    let row = sqlx::query(
        "select chargeable, reason, set_by, set_at from cost_recovery.incident_assessment where incident_id = $1",
    )
    .bind(&incident_id)
    .fetch_optional(&auth.db.pool)
    .await?;
    let offense_key: Option<String> =
        sqlx::query_scalar("select offense_key from cost_recovery.incident_offense where incident_id = $1")
            .bind(&incident_id)
            .fetch_optional(&auth.db.pool)
            .await?;
    let locked: bool = sqlx::query_scalar(
        "select exists (select 1 from cost_recovery.notice where incident_id = $1 and status = any($2))",
    )
    .bind(&incident_id)
    .bind(crate::write::IN_EFFECT.iter().copied().map(str::to_string).collect::<Vec<_>>())
    .fetch_one(&auth.db.pool)
    .await?;
    Ok(Json(match row {
        Some(r) => json!({
            "chargeable": r.get::<bool, _>("chargeable"),
            "reason": r.get::<String, _>("reason"),
            "setBy": r.get::<String, _>("set_by"),
            "setAt": iso(r.get("set_at")),
            "offenseKey": offense_key,
            "locked": locked,
        }),
        None => json!({ "chargeable": null, "reason": "", "setBy": null, "setAt": null, "offenseKey": offense_key, "locked": locked }),
    }))
}

async fn debtors(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, WRITE).await?;
    let rows = sqlx::query(
        r#"select id, name, street, postal_code, city, role, notes, version
           from cost_recovery.address_book
           order by name asc"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let out: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "name": r.get::<String, _>("name"),
                "street": r.get::<String, _>("street"),
                "postalCode": r.get::<String, _>("postal_code"),
                "city": r.get::<String, _>("city"),
                "role": r.get::<String, _>("role"),
                "notes": r.get::<String, _>("notes"),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(json!(out)))
}

async fn chosen_offenses(pool: &PgPool, incident_ids: &[String]) -> ApiResult<HashMap<String, String>> {
    if incident_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "select incident_id, offense_key from cost_recovery.incident_offense where incident_id = any($1)",
    )
    .bind(incident_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get::<String, _>("incident_id"), r.get::<String, _>("offense_key")))
        .collect())
}

async fn open_notices_by_incident(
    pool: &PgPool,
    incident_ids: &[String],
) -> ApiResult<HashMap<String, (String, String)>> {
    if incident_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        r#"select id, incident_id, status from cost_recovery.notice
           where incident_id = any($1) and status <> all($2)"#,
    )
    .bind(incident_ids)
    .bind(ENDED)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.get::<String, _>("incident_id"),
                (
                    r.get::<Uuid, _>("id").to_string(),
                    r.get::<String, _>("status"),
                ),
            )
        })
        .collect())
}

/// `none`: not all reports are released for compensation yet; `compensation`: all are, but the incident is not
/// released for billing; `billing`: the incident is released for billing (Kostenersatz needs exactly that).
fn release_level(statuses: &[String], billing_released: bool) -> &'static str {
    if statuses.is_empty() || statuses.iter().any(|s| !s.starts_with("released")) {
        "none"
    } else if billing_released {
        "billing"
    } else {
        "compensation"
    }
}

/// Nest `NoticesService.candidates`.
pub(crate) async fn load_candidates(pool: &PgPool, from: &str, to: &str) -> ApiResult<Vec<Value>> {
    let from_at = berlin_day_start(from)?;
    let to_at = berlin_day_after(to)?;
    // The worklist of whoever prepares notices: incidents released for billing (plus those already assessed or with a
    // notice), assessed or not. The assessment itself is stored in cost recovery.
    let incidents = sqlx::query(
        r#"select i.id, i.dispatch_number, i.alarm_keyword, i.alarmed_at, i.location,
                  a.chargeable as assessed, coalesce(a.reason, '') as assessed_reason,
                  i.statistics, i.billing_released_at, k.false_alarm_type, k.compensation_kind, k.main_type
           from incidents.incident i
           left join incidents.alarm_keyword k on k.key = i.alarm_keyword
           left join cost_recovery.incident_assessment a on a.incident_id = i.id::text
           where i.alarmed_at >= $1 and i.alarmed_at < $2
             and (i.billing_released_at is not null
                  or a.incident_id is not null
                  or exists (select 1 from cost_recovery.notice n where n.incident_id = i.id::text))
           order by i.alarmed_at desc"#,
    )
    .bind(from_at)
    .bind(to_at)
    .fetch_all(pool)
    .await?;

    let incident_ids: Vec<String> = incidents
        .iter()
        .map(|r| r.get::<Uuid, _>("id").to_string())
        .collect();
    let reports = if incident_ids.is_empty() {
        Vec::new()
    } else {
        sqlx::query(
            r#"select incident_id::text as incident_id, status, department_id::text as department_id
               from incidents.report where incident_id::text = any($1) order by id"#,
        )
        .bind(&incident_ids)
        .fetch_all(pool)
        .await?
    };
    let mut statuses_by: HashMap<String, Vec<String>> = HashMap::new();
    let mut departments_by: HashMap<String, Vec<String>> = HashMap::new();
    for r in reports {
        let incident = r.get::<String, _>("incident_id");
        if let Some(department) = r.get::<Option<String>, _>("department_id") {
            departments_by.entry(incident.clone()).or_default().push(department);
        }
        statuses_by.entry(incident).or_default().push(r.get::<String, _>("status"));
    }
    let chosen = chosen_offenses(pool, &incident_ids).await?;
    let notices = open_notices_by_incident(pool, &incident_ids).await?;

    let mut out = Vec::new();
    for r in incidents {
        let id = r.get::<Uuid, _>("id").to_string();
        let location: Value = r.get("location");
        let (location_text, object) = location_parts(&location);
        let statistics: Option<Value> = r.get("statistics");
        let false_alarm = statistics
            .as_ref()
            .and_then(|s| s.get("falseAlarmType"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| r.get::<Option<String>, _>("false_alarm_type"));
        // Nest `NoticesService.candidates` suggests from a `ChargeableIncident`, which has no compensation kind: a
        // fire watch is therefore not suggested as "voluntary" in this list (only when the notice is created).
        let compensation_kind = String::new();
        let suggested = chosen
            .get(&id)
            .cloned()
            .or_else(|| {
                suggest_offense(false_alarm.as_deref(), &compensation_kind).map(str::to_string)
            });
        let billing_released = r.get::<Option<DateTime<Utc>>, _>("billing_released_at").is_some();
        let level = release_level(statuses_by.get(&id).map(Vec::as_slice).unwrap_or(&[]), billing_released);
        let notice = notices.get(&id);
        out.push(json!({
            "incidentId": id,
            "dispatchNumber": r.get::<String, _>("dispatch_number"),
            "alarmKeyword": r.get::<String, _>("alarm_keyword"),
            "alarmedAt": iso(r.get("alarmed_at")),
            "location": location_text,
            "object": object,
            "assessment": match r.get::<Option<bool>, _>("assessed") {
                Some(true) => json!("chargeable"),
                Some(false) => json!("declined"),
                None => Value::Null,
            },
            "chargeableReason": r.get::<String, _>("assessed_reason"),
            "mainType": statistics
                .as_ref()
                .and_then(|s| s.get("mainType"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| r.get::<Option<String>, _>("main_type")),
            "falseAlarmType": false_alarm,
            "released": level == "billing",
            "releaseLevel": level,
            "departmentIds": departments_by.get(&id).cloned().unwrap_or_default(),
            "suggestedOffense": suggested,
            "noticeId": notice.map(|(id, _)| id.clone()),
            "noticeStatus": notice.map(|(_, status)| status.clone()),
        }));
    }
    Ok(out)
}

async fn candidates(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
    Query(query): Query<CandidatesQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let year = berlin_today()[..4].parse::<i32>().unwrap_or(2026);
    let from = query
        .from
        .unwrap_or_else(|| format!("{}-01-01", year - 1));
    let to = query.to.unwrap_or_else(|| format!("{year}-12-31"));
    Ok(Json(json!(
        load_candidates(&auth.db.pool, &from, &to).await?
    )))
}

/// `incidentState`: the incident is assessed as chargeable (in cost recovery), and released for billing.
async fn incident_state(pool: &PgPool, incident_id: &str) -> ApiResult<(bool, bool)> {
    let unknown = || {
        ForgaError::new(
            axum::http::StatusCode::NOT_FOUND,
            "cost-recovery.unknownIncident",
        )
    };
    let id = Uuid::parse_str(incident_id).map_err(|_| unknown())?;
    let row = sqlx::query(r#"select billing_released_at from incidents.incident where id = $1"#)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(unknown)?;
    let chargeable: bool = sqlx::query_scalar(
        "select coalesce((select chargeable from cost_recovery.incident_assessment where incident_id = $1), false)",
    )
    .bind(incident_id)
    .fetch_one(pool)
    .await?;
    let statuses: Vec<String> = sqlx::query_scalar(
        "select status from incidents.report where incident_id = $1",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    let billing_released = row.get::<Option<DateTime<Utc>>, _>("billing_released_at").is_some();
    let released = release_level(&statuses, billing_released) == "billing";
    Ok((chargeable, released))
}

async fn notice_incident(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let uuid = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let incident_id: Option<String> =
        sqlx::query_scalar("select incident_id from cost_recovery.notice where id = $1")
            .bind(uuid)
            .fetch_optional(&auth.db.pool)
            .await?;
    let Some(incident_id) = incident_id else {
        return Err(ForgaError::not_found());
    };
    Ok(Json(incident_payload(&auth, incident_id).await?))
}

/// `GET /api/cost-recovery/incidents/{incident_id}/summary`: the incident with its reports, as beside a notice, for the
/// worklist (whoever decides on a notice sees the essentials without opening the incident).
async fn incident_summary(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
    Path(incident_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let uuid = Uuid::parse_str(&incident_id).map_err(|_| ForgaError::not_found())?;
    Ok(Json(incident_payload(&auth, uuid.to_string()).await?))
}

async fn incident_payload(auth: &AuthState, incident_id: String) -> ApiResult<Value> {
    let (chargeable, released) = incident_state(&auth.db.pool, &incident_id).await?;
    let iid = Uuid::parse_str(&incident_id).map_err(|_| {
        ForgaError::new(
            axum::http::StatusCode::NOT_FOUND,
            "cost-recovery.unknownIncident",
        )
    })?;

    let incident = sqlx::query(
        r#"select id, dispatch_number, alarm_keyword, alarm_message, alarmed_at, location, notes
           from incidents.incident where id = $1"#,
    )
    .bind(iid)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(|| {
        ForgaError::new(
            axum::http::StatusCode::NOT_FOUND,
            "cost-recovery.unknownIncident",
        )
    })?;

    let location: Value = incident.get("location");
    let (location_text, _) = location_parts(&location);
    let assessment_reason: String = sqlx::query_scalar(
        "select coalesce((select reason from cost_recovery.incident_assessment where incident_id = $1), '')",
    )
    .bind(&incident_id)
    .fetch_one(&auth.db.pool)
    .await?;

    let departments: HashMap<String, String> =
        sqlx::query("select id::text, name from masterdata.department")
            .fetch_all(&auth.db.pool)
            .await?
            .into_iter()
            .map(|r| (r.get::<String, _>(0), r.get::<String, _>(1)))
            .collect();
    let vehicles: HashMap<String, String> = sqlx::query(
        r#"select id::text, coalesce(nullif(radio_call_sign, ''), designation) from masterdata.vehicle"#,
    )
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .map(|r| (r.get::<String, _>(0), r.get::<String, _>(1)))
    .collect();

    let reports_rows = sqlx::query(
        r#"select id, department_id, unit, status, number, situation, actions, cause,
                  incident_commander, alarmed_at, departed_at, returned_at, "primary"
           from incidents.report where incident_id = $1
           order by "primary" desc, alarmed_at"#,
    )
    .bind(iid)
    .fetch_all(&auth.db.pool)
    .await?;

    let mut person_ids = Vec::new();
    let mut report_payloads = Vec::new();
    for r in &reports_rows {
        let report_id: Uuid = r.get("id");
        let vehicles_rows = sqlx::query(
            r#"select vehicle_id, departed_at, returned_at
               from incidents.report_vehicle where report_id = $1"#,
        )
        .bind(report_id)
        .fetch_all(&auth.db.pool)
        .await?;
        let personnel_rows = sqlx::query(
            r#"select person_id, guest_name, vehicle_id, standby_station_id, "function", "from", "to"
               from incidents.report_personnel where report_id = $1
               order by (select last_name from masterdata.person where id::text = person_id), guest_name, id"#,
        )
        .bind(report_id)
        .fetch_all(&auth.db.pool)
        .await?;
        for p in &personnel_rows {
            if let Some(pid) = p.get::<Option<String>, _>("person_id") {
                person_ids.push(pid);
            }
        }
        let parties_rows = sqlx::query(
            r#"select role, name, street, postal_code, city
               from incidents.involved_party where report_id = $1"#,
        )
        .bind(report_id)
        .fetch_all(&auth.db.pool)
        .await?;
        report_payloads.push((r, vehicles_rows, personnel_rows, parties_rows));
    }

    person_ids.sort();
    person_ids.dedup();
    let person_names: HashMap<String, String> = if person_ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query(
            r#"select id::text, first_name, last_name from masterdata.person where id::text = any($1)"#,
        )
        .bind(&person_ids)
        .fetch_all(&auth.db.pool)
        .await?
        .into_iter()
        .map(|r| {
            (
                r.get::<String, _>(0),
                format!(
                    "{}, {}",
                    r.get::<String, _>("last_name"),
                    r.get::<String, _>("first_name")
                ),
            )
        })
        .collect()
    };

    let functions: HashMap<String, Value> =
        sqlx::query("select key, name from masterdata.catalog_entry where kind = 'function'")
            .fetch_all(&auth.db.pool)
            .await?
            .into_iter()
            .map(|r| (r.get::<String, _>(0), r.get::<Value, _>(1)))
            .collect();

    let mut reports = Vec::new();
    for (r, vehicles_rows, personnel_rows, parties_rows) in report_payloads {
        let department_id: Option<String> = r.get("department_id");
        let unit: Option<String> = r.get("unit");
        let department = match department_id {
            Some(id) => departments.get(&id).cloned().unwrap_or_default(),
            None => unit_label(unit.as_deref()),
        };
        let personnel: Vec<Value> = personnel_rows
            .iter()
            .map(|p| {
                let person_id: Option<String> = p.get("person_id");
                let guest: Option<String> = p.get("guest_name");
                let vehicle_id: Option<String> = p.get("vehicle_id");
                let name = person_id
                    .as_ref()
                    .and_then(|id| person_names.get(id).cloned())
                    .or(guest)
                    .unwrap_or_default();
                let vehicle = vehicle_id
                    .as_ref()
                    .and_then(|id| vehicles.get(id).cloned())
                    .unwrap_or_default();
                let from = p
                    .get::<Option<DateTime<Utc>>, _>("from")
                    .map(iso)
                    .unwrap_or_else(|| iso(r.get("alarmed_at")));
                let to = p
                    .get::<Option<DateTime<Utc>>, _>("to")
                    .map(iso)
                    .unwrap_or_else(|| iso(r.get("returned_at")));
                // Every booked person is listed, with or without vehicle and standby.
                let function = p.get::<Option<String>, _>("function").map(|key| {
                    functions.get(&key).cloned().unwrap_or_else(|| json!({ "de": key, "en": key }))
                });
                json!({
                    "name": name,
                    "function": function,
                    "vehicle": vehicle,
                    "from": from,
                    "to": to,
                    "standby": p.get::<Option<String>, _>("standby_station_id").is_some(),
                })
            })
            .collect();
        let crew_of = |vehicle_id: &str| -> i64 {
            personnel_rows
                .iter()
                .filter(|p| {
                    p.get::<Option<String>, _>("vehicle_id").as_deref() == Some(vehicle_id)
                        && p.get::<Option<String>, _>("standby_station_id").is_none()
                })
                .count() as i64
        };
        let vehicles_json: Vec<Value> = vehicles_rows
            .iter()
            .map(|v| {
                let vehicle_id: String = v.get("vehicle_id");
                json!({
                    "vehicleId": vehicle_id,
                    "name": vehicles.get(&vehicle_id).cloned().unwrap_or_default(),
                    "departedAt": iso_opt(v.get("departed_at")),
                    "returnedAt": iso_opt(v.get("returned_at")),
                    "crew": crew_of(&vehicle_id),
                })
            })
            .collect();
        let parties: Vec<Value> = parties_rows
            .iter()
            .map(|p| {
                json!({
                    "role": p.get::<String, _>("role"),
                    "name": p.get::<String, _>("name"),
                    "street": p.get::<String, _>("street"),
                    "postalCode": p.get::<String, _>("postal_code"),
                    "city": p.get::<String, _>("city"),
                })
            })
            .collect();
        reports.push(json!({
            "reportId": r.get::<Uuid, _>("id").to_string(),
            "department": department,
            "unit": unit,
            "number": r.get::<String, _>("number"),
            "status": r.get::<String, _>("status"),
            "alarmedAt": iso(r.get("alarmed_at")),
            "departedAt": iso_opt(r.get("departed_at")),
            "returnedAt": iso(r.get("returned_at")),
            "incidentCommander": r.get::<String, _>("incident_commander"),
            "situation": r.get::<String, _>("situation"),
            "actions": r.get::<String, _>("actions"),
            "cause": r.get::<String, _>("cause"),
            "vehicles": vehicles_json,
            "personnel": personnel,
            "parties": parties,
        }));
    }

    Ok(json!({
        "incidentId": incident_id,
        "dispatchNumber": incident.get::<String, _>("dispatch_number"),
        "alarmKeyword": incident.get::<String, _>("alarm_keyword"),
        "alarmMessage": incident.get::<String, _>("alarm_message"),
        "alarmedAt": iso(incident.get("alarmed_at")),
        "location": location_text,
        "chargeableReason": assessment_reason,
        "notes": incident.get::<String, _>("notes"),
        "chargeable": chargeable,
        "released": released,
        "reports": reports,
    }))
}
