//! Incidents HTTP routes (Phase 4 – keywords, incidents, reports).

mod access;
mod annual_statistics;
mod audit_references;
mod compensation;
mod content;
mod digest;
mod export;
mod external;
pub mod events;
pub mod import_personnel;
mod list_registry;

/// Nest incidents history access.
pub fn register_history() {
    use access::{can_see_injuries, incident_visible, ReportRow, REPORT_COLS, RELEASE, READ};
    use forga_core::access::is_brigade;
    use forga_core::history_api::{self, HistoryAccess};
    use uuid::Uuid;

    history_api::register_permission("incidents.alarm_keyword", "incidents.settings.manage");
    history_api::register_permission("incidents.statistics_year", "incidents.statistics");
    history_api::register("incidents.report", |auth, user, id| async move {
        let Ok(uuid) = Uuid::parse_str(&id) else {
            return Ok(HistoryAccess {
                allowed: false,
                hidden_fields: vec![],
            });
        };
        let sql = format!("select {REPORT_COLS} from incidents.report where id = $1");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(uuid)
            .fetch_optional(&auth.db.pool)
            .await?;
        let Some(row) = row else {
            return Ok(HistoryAccess {
                allowed: false,
                hidden_fields: vec![],
            });
        };
        let report = ReportRow::from_row(&row);
        if !report.can_read(&user) {
            return Ok(HistoryAccess {
                allowed: false,
                hidden_fields: vec![],
            });
        }
        Ok(HistoryAccess {
            allowed: true,
            hidden_fields: if can_see_injuries(&user, &report) {
                vec![]
            } else {
                vec![
                    "incidents.report_personnel.injured".into(),
                    "incidents.report_personnel.killed".into(),
                ]
            },
        })
    });
    history_api::register("incidents.incident", |auth, user, id| async move {
        let Ok(uuid) = Uuid::parse_str(&id) else {
            return Ok(HistoryAccess {
                allowed: false,
                hidden_fields: vec![],
            });
        };
        // Nest: brigade READ/RELEASE, else any readable report of the incident.
        if is_brigade(&user, RELEASE) || is_brigade(&user, READ) {
            return Ok(HistoryAccess {
                allowed: true,
                hidden_fields: vec![],
            });
        }
        let sql = format!("select {REPORT_COLS} from incidents.report where incident_id = $1");
        let reports: Vec<ReportRow> = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(uuid)
            .fetch_all(&auth.db.pool)
            .await?
            .iter()
            .map(ReportRow::from_row)
            .collect();
        Ok(HistoryAccess {
            allowed: incident_visible(&user, &reports),
            hidden_fields: vec![],
        })
    });
}

/// Nest attachment access for incident reports (`canRead` / `assertWrite` per record).
pub fn register_attachments() {
    use access::{assert_write, ReportRow, REPORT_COLS};

    forga_core::attachments::register(
        "incidents.report",
        |auth, user, id| {
            Box::pin(async move {
                let Ok(uuid) = Uuid::parse_str(&id) else {
                    return false;
                };
                let row = sqlx::query(sqlx::AssertSqlSafe(format!("select {REPORT_COLS} from incidents.report where id = $1")))
                    .bind(uuid)
                    .fetch_optional(&auth.db.pool)
                    .await
                    .ok()
                    .flatten();
                row.is_some_and(|r| ReportRow::from_row(&r).can_read(&user))
            })
        },
        |auth, user, id| {
            Box::pin(async move {
                let Ok(uuid) = Uuid::parse_str(&id) else {
                    return false;
                };
                let row = sqlx::query(sqlx::AssertSqlSafe(format!("select {REPORT_COLS} from incidents.report where id = $1")))
                    .bind(uuid)
                    .fetch_optional(&auth.db.pool)
                    .await
                    .ok()
                    .flatten();
                let Some(row) = row else {
                    return false;
                };
                assert_write(&user, &ReportRow::from_row(&row)).is_ok()
            })
        },
        None,
        false,
    );
}
mod keywords;
mod lists;
mod person_data;
mod incident_export;
mod report_pdf;
mod rules;
mod search;
mod statistics;
mod third_party;
mod units;
mod write;

/// Registers incident-report deadlines with the weekly digest (Nest `IncidentsDeadlines`).
pub fn register_digest() {
    digest::register_digest();
}

/// Registers incidents `describePerson` / erasure handlers.
pub fn register_person_data() {
    person_data::register_person_data();
}

/// Registers `incidents.involved-parties` with the third-party registry (L14).
pub fn register_third_party() {
    third_party::register_third_party();
}

/// Registers incidents with the global search (Nest `SearchRegistry`).
pub fn register_search() {
    search::register_search();
}

/// Nest `ExportRegistry.register('incidents', …)`.
pub fn register_export() {
    export::register_export();
}

/// Registers incidents ListRegistry templates.
pub fn register_lists() {
    list_registry::register_lists();
}

/// Registers incidents audit reference resolvers.
pub fn register_audit_references() {
    audit_references::register_audit_references();
}

/// Nest `reportToInput` as JSON (terminal booking revisions / undo).
pub async fn report_to_input(
    conn: &mut sqlx::PgConnection,
    report_id: uuid::Uuid,
) -> forga_core::error::ApiResult<serde_json::Value> {
    Ok(content::load_content(conn, report_id).await?.to_json())
}

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use forga_core::auth::AuthState;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_permission, require_user};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use compensation::{compute_compensation, effective_times, iso};
use rules::{
    evaluate_rules, Assignment, PersonFacts, RuleInput, Times, VehicleTimes,
};

pub fn routes(auth: AuthState) -> Router {
    // Nest `IncidentsModule`: area of the read log for the full export.
    forga_core::access_log::register_area(
        "incidents.export",
        "Vollständiger Export von Einsätzen (Personal, Zeiten, Beteiligte)",
        "Full export of incidents (personnel, times, parties)",
    );
    Router::new()
        .route("/api/incidents/keywords", get(keywords))
        .route("/api/incidents/incidents", get(incidents))
        .route("/api/incidents/incidents/{id}", get(incident_detail))
        .route("/api/incidents/incidents/{id}/export", get(incident_export::export_incident))
        .route("/api/incidents/reports/{id}", get(report_detail))
        .with_state(auth.clone())
        .merge(units::routes(auth.clone()))
        .merge(keywords::routes(auth.clone()))
        .merge(statistics::routes(auth.clone()))
        .merge(external::routes(auth.clone()))
        .merge(lists::routes(auth.clone()))
        .merge(write::routes(auth))
}

fn iso_req(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Nest `GET /api/incidents/keywords` — session only (global AuthGuard, no extra permission).
async fn keywords(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let _user = require_user(&auth, &jar, &headers).await?;
    let rows = sqlx::query(
        r#"select id, key, name, main_type, technical_category, false_alarm_type,
                  requires_vehicle, compensation_kind, active, version
           from incidents.alarm_keyword
           order by key"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "key": r.get::<String, _>("key"),
                "name": r.get::<Value, _>("name"),
                "mainType": r.get::<Option<String>, _>("main_type"),
                "technicalCategory": r.get::<Option<String>, _>("technical_category"),
                "falseAlarmType": r.get::<Option<String>, _>("false_alarm_type"),
                "requiresVehicle": r.get::<bool, _>("requires_vehicle"),
                "compensationKind": r.get::<String, _>("compensation_kind"),
                "active": r.get::<bool, _>("active"),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

async fn load_keyword_map(
    auth: &AuthState,
) -> ApiResult<HashMap<String, (Option<String>, Option<String>, Option<String>, String)>> {
    let rows = sqlx::query(
        r#"select key, main_type, technical_category, false_alarm_type, compensation_kind
           from incidents.alarm_keyword"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.get::<String, _>("key"),
                (
                    r.get("main_type"),
                    r.get("technical_category"),
                    r.get("false_alarm_type"),
                    r.get::<String, _>("compensation_kind"),
                ),
            )
        })
        .collect())
}

async fn closed_years(auth: &AuthState) -> ApiResult<HashSet<i32>> {
    Ok(sqlx::query_scalar(
        r#"select year from incidents.statistics_year where closed_at is not null"#,
    )
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .collect())
}

async fn incident_settings(auth: &AuthState) -> ApiResult<Value> {
    // Nest `ReportContextLoader.settingsOnly` — compensation statute overlay included.
    access::settings(&auth.db.pool).await
}

async fn reports_summaries(
    auth: &AuthState,
    ids: &[Uuid],
) -> ApiResult<HashMap<Uuid, Vec<Value>>> {
    let mut reports_by: HashMap<Uuid, Vec<Value>> = HashMap::new();
    if ids.is_empty() {
        return Ok(reports_by);
    }
    let reports = sqlx::query(
        r#"select id, incident_id, department_id, unit, number, "primary", status, locked,
                  author_person_id, managed_by
           from incidents.report
           where incident_id = any($1)
           order by "primary" desc, number"#,
    )
    .bind(ids)
    .fetch_all(&auth.db.pool)
    .await?;
    for r in reports {
        let incident_id: Uuid = r.get("incident_id");
        reports_by.entry(incident_id).or_default().push(json!({
            "id": r.get::<Uuid, _>("id").to_string(),
            "departmentId": r.get::<Option<String>, _>("department_id"),
            "unit": r.get::<Option<String>, _>("unit"),
            "number": r.get::<String, _>("number"),
            "primary": r.get::<bool, _>("primary"),
            "status": r.get::<String, _>("status"),
            "locked": r.get::<bool, _>("locked"),
            "authorPersonId": r.get::<Option<String>, _>("author_person_id"),
            "managedBy": r.get::<Option<String>, _>("managed_by"),
        }));
    }
    Ok(reports_by)
}

fn incident_dto(
    r: &sqlx::postgres::PgRow,
    keywords: &HashMap<String, (Option<String>, Option<String>, Option<String>, String)>,
    closed: &HashSet<i32>,
    home_lower: &[String],
    external_leading: &str,
    statistics_required: bool,
    reports: Vec<Value>,
) -> Value {
    let id: Uuid = r.get("id");
    let alarm_keyword: String = r.get("alarm_keyword");
    let kw = keywords.get(&alarm_keyword);
    let counted = kw.and_then(|(mt, _, _, _)| mt.as_ref()).is_some();
    let statistics: Option<Value> = r.get("statistics");
    let location: Value = r.get("location");
    let alarmed_at: DateTime<Utc> = r.get("alarmed_at");
    let year = alarmed_at.with_timezone(&chrono_tz::Europe::Berlin).year();
    let mp_led = external_leading == "mp-feuer"
        && reports
            .iter()
            .any(|rep| rep.get("managedBy").and_then(|v| v.as_str()) == Some("mp-feuer"));
    let statistics_editable = !closed.contains(&year) && !mp_led;
    let excluded: bool = r.get("statistics_excluded");
    let suggestion = if counted && statistics.is_none() && !excluded {
        let city = location
            .get("city")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let own = home_lower.is_empty()
            || city.is_empty()
            || home_lower.iter().any(|m| m == &city);
        Some(json!({
            "ownMunicipality": own,
            "mainType": kw.and_then(|(mt, _, _, _)| mt.clone()),
            "technicalCategory": kw.and_then(|(_, tc, _, _)| tc.clone()),
            "falseAlarmType": kw.and_then(|(_, _, fa, _)| fa.clone()),
        }))
    } else {
        None
    };
    let anonymized_at: Option<DateTime<Utc>> = r.get("anonymized_at");
    json!({
        "id": id.to_string(),
        "dispatchNumber": r.get::<String, _>("dispatch_number"),
        "internalNumber": r.get::<bool, _>("internal_number"),
        "alarmKeyword": alarm_keyword,
        "alarmMessage": r.get::<String, _>("alarm_message"),
        "alarmedAt": iso_req(alarmed_at),
        "location": location,
        "createdVia": r.get::<String, _>("created_via"),
        "notes": r.get::<String, _>("notes"),
        "statistics": statistics,
        "statisticsSuggestion": suggestion,
        "statisticsCounted": counted,
        "statisticsMissing": statistics_required && counted && statistics.is_none() && !excluded && !closed.contains(&year),
        "statisticsExcluded": excluded,
        "statisticsExcludedReason": r.get::<String, _>("statistics_excluded_reason"),
        "statisticsEditable": statistics_editable,
        "retentionSpecial": r.get::<bool, _>("retention_special"),
        "retentionSpecialEditable": true,
        "costsEditable": true,
        "anonymizedAt": anonymized_at.map(iso_req),
        "billingReleasedAt": r.get::<Option<DateTime<Utc>>, _>("billing_released_at").map(iso_req),
        "billingReleasedBy": r.get::<Option<String>, _>("billing_released_by"),
        "reports": reports,
        "version": r.get::<i32, _>("version"),
    })
}

#[derive(Debug, Deserialize, Default)]
struct IncidentsQuery {
    from: Option<String>,
    to: Option<String>,
    #[serde(rename = "departmentId")]
    department_id: Option<String>,
    status: Option<String>,
    mine: Option<String>,
    #[serde(rename = "withoutStatistics")]
    without_statistics: Option<String>,
    limit: Option<String>,
}

/// Nest `GET /api/incidents/incidents` — `readableFilter` + query filters, cap 500.
async fn incidents(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<IncidentsQuery>,
) -> ApiResult<Json<Value>> {
    use search::{readable_filter, ReadableFilter};

    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, access::READ).await?;
    let filter = readable_filter(&user);
    if matches!(filter, ReadableFilter::None) {
        return Ok(Json(json!([])));
    }

    let keywords = load_keyword_map(&auth).await?;
    let closed = closed_years(&auth).await?;
    let settings = incident_settings(&auth).await?;
    let statistics_required = access::statistics_required(&settings);
    let home: Vec<String> = settings
        .get("homeMunicipalities")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let home_lower: Vec<String> = home.iter().map(|m| m.to_lowercase()).collect();
    let external_leading = settings
        .get("externalLeading")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let cap = query
        .limit
        .as_deref()
        .and_then(|s| s.parse::<i64>().ok())
        .map(|n| n.clamp(1, 500))
        .unwrap_or(500);

    let mut sql = String::from(
        r#"select i.id, i.dispatch_number, i.internal_number, i.alarm_keyword, i.alarm_message, i.alarmed_at,
                  i.location, i.created_via, i.notes, i.statistics, i.statistics_excluded, i.statistics_excluded_reason,
                  i.retention_special, i.anonymized_at, i.billing_released_at, i.billing_released_by, i.version
           from incidents.incident i
           where 1=1"#,
    );
    let mut binds: Vec<BindValue> = Vec::new();
    let mut next = 1u32;

    if let ReadableFilter::Scoped {
        departments,
        units,
    } = &filter
    {
        let mut parts = Vec::new();
        if !departments.is_empty() {
            parts.push(format!("r.department_id::uuid = any(${next}::uuid[])"));
            binds.push(BindValue::Uuids(departments.clone()));
            next += 1;
        }
        if !units.is_empty() {
            parts.push(format!("r.unit = any(${next}::text[])"));
            binds.push(BindValue::Texts(
                units.iter().map(|u| (*u).to_string()).collect(),
            ));
            next += 1;
        }
        sql.push_str(&format!(
            " and exists (select 1 from incidents.report r where r.incident_id = i.id and ({}))",
            parts.join(" or ")
        ));
    }

    if let Some(from) = query.from.as_deref().filter(|d| d.len() == 10) {
        if let Ok(start) = forga_core::validate::berlin_day_start(from) {
            sql.push_str(&format!(" and i.alarmed_at >= ${next}"));
            binds.push(BindValue::Ts(start));
            next += 1;
        }
    }
    if let Some(to) = query.to.as_deref().filter(|d| d.len() == 10) {
        // Nest `berlinDayAfter(to)` = start of the next calendar day in Berlin.
        if let Ok(day) = NaiveDate::parse_from_str(to, "%Y-%m-%d") {
            if let Some(next_day) = day.succ_opt() {
                if let Ok(end) =
                    forga_core::validate::berlin_day_start(&next_day.format("%Y-%m-%d").to_string())
                {
                    sql.push_str(&format!(" and i.alarmed_at < ${next}"));
                    binds.push(BindValue::Ts(end));
                    next += 1;
                }
            }
        }
    }
    if let Some(dept) = query.department_id.as_deref().filter(|s| !s.is_empty()) {
        sql.push_str(&format!(
            " and exists (select 1 from incidents.report r where r.incident_id = i.id and r.department_id = ${next})"
        ));
        binds.push(BindValue::Text(dept.to_string()));
        next += 1;
    }
    if let Some(status) = query.status.as_deref().filter(|s| !s.is_empty()) {
        sql.push_str(&format!(
            " and exists (select 1 from incidents.report r where r.incident_id = i.id and r.status = ${next})"
        ));
        binds.push(BindValue::Text(status.to_string()));
        next += 1;
    }
    if query.mine.as_deref() == Some("true") {
        let person = user.person_id.clone().unwrap_or_else(|| "-".into());
        sql.push_str(&format!(
            " and exists (select 1 from incidents.report r where r.incident_id = i.id and r.author_person_id = ${next})"
        ));
        binds.push(BindValue::Text(person));
        next += 1;
    }
    if query.without_statistics.as_deref() == Some("true") {
        sql.push_str(
            " and i.statistics is null and not i.statistics_excluded and i.alarm_keyword in (select key from incidents.alarm_keyword where main_type is not null)",
        );
    }

    sql.push_str(&format!(" order by i.alarmed_at desc, i.id asc limit ${next}"));
    binds.push(BindValue::I64(cap));

    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
    for b in &binds {
        q = match b {
            BindValue::Uuids(v) => q.bind(v),
            BindValue::Texts(v) => q.bind(v),
            BindValue::Text(v) => q.bind(v),
            BindValue::Ts(v) => q.bind(v),
            BindValue::I64(v) => q.bind(v),
        };
    }
    let incident_rows = q.fetch_all(&auth.db.pool).await?;

    let ids: Vec<Uuid> = incident_rows.iter().map(|r| r.get("id")).collect();
    let reports_by = reports_summaries(&auth, &ids).await?;

    let items: Vec<Value> = incident_rows
        .iter()
        .map(|r| {
            let id: Uuid = r.get("id");
            let mut dto = incident_dto(
                r,
                &keywords,
                &closed,
                &home_lower,
                external_leading,
                statistics_required,
                reports_by.get(&id).cloned().unwrap_or_default(),
            );
            write::refine_statistics_rights(&mut dto, &user);
            dto
        })
        .collect();
    Ok(Json(json!(items)))
}

enum BindValue {
    Uuids(Vec<Uuid>),
    Texts(Vec<String>),
    Text(String),
    Ts(DateTime<Utc>),
    I64(i64),
}

async fn incident_detail(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, access::READ).await?;
    // Nest: 404 unless the user can read at least one report of the incident.
    let sql = format!("select {} from incidents.report where incident_id = $1", access::REPORT_COLS);
    let reports: Vec<access::ReportRow> = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(id)
        .fetch_all(&auth.db.pool)
        .await?
        .iter()
        .map(access::ReportRow::from_row)
        .collect();
    if !access::incident_visible(&user, &reports) {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "incidents.unknownIncident"));
    }
    Ok(Json(write::incident_response(&auth, &user, id).await?))
}

/// The incident as the API returns it (`statisticsEditable` and `retentionSpecialEditable` are refined per user by
/// the write routes).
async fn incident_value(auth: &AuthState, id: Uuid) -> ApiResult<Value> {
    let keywords = load_keyword_map(auth).await?;
    let closed = closed_years(auth).await?;
    let settings = incident_settings(auth).await?;
    let statistics_required = access::statistics_required(&settings);
    let home: Vec<String> = settings
        .get("homeMunicipalities")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let home_lower: Vec<String> = home.iter().map(|m| m.to_lowercase()).collect();
    let external_leading = settings
        .get("externalLeading")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let row = sqlx::query(
        r#"select id, dispatch_number, internal_number, alarm_keyword, alarm_message, alarmed_at,
                  location, created_via, notes, statistics, statistics_excluded, statistics_excluded_reason,
                  retention_special, anonymized_at, billing_released_at, billing_released_by, version
           from incidents.incident where id = $1"#,
    )
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "incidents.unknownIncident"))?;

    let reports = reports_summaries(auth, &[id])
        .await?
        .remove(&id)
        .unwrap_or_default();
    Ok(incident_dto(
        &row,
        &keywords,
        &closed,
        &home_lower,
        external_leading,
        statistics_required,
        reports,
    ))
}

async fn report_detail(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, access::READ).await?;
    let sql = format!("select {} from incidents.report where id = $1", access::REPORT_COLS);
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(id)
        .fetch_optional(&auth.db.pool)
        .await?
        .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "incidents.unknownReport"))?;
    let report = access::ReportRow::from_row(&row);
    if !report.can_read(&user) {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "incidents.unknownReport"));
    }
    // Readers without `incidents.injuries.read` get only the counts (L5).
    Ok(Json(write::report_response(&auth, &user, id).await?))
}

/// The report as the API returns it, with its findings. `acknowledgements` replaces the stored ones (e.g. those sent
/// with a submit). The write routes hide injuries for readers without the permission.
pub(crate) async fn report_value(
    auth: &AuthState,
    id: Uuid,
    acknowledgements_override: Option<Value>,
) -> ApiResult<Value> {
    let auth = auth.clone();
    let report = sqlx::query(
        r#"select r.id, r.incident_id, r.department_id, r.unit, r.number, r."primary", r.status,
                  r.locked, r.locked_by, r.locked_at, r.return_comment, r.author_person_id,
                  r.managed_by, r.end_confirmed, r.alarmed_at, r.departed_at, r.arrived_at,
                  r.ended_at, r.returned_at, r.situation, r.actions, r.cause,
                  r.incident_commander, r.weather, r.equipment, r.acknowledgements, r.version,
                  i.alarm_keyword
           from incidents.report r
           join incidents.incident i on i.id = r.incident_id
           where r.id = $1"#,
    )
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "incidents.unknownReport"))?;

    let keywords = load_keyword_map(&auth).await?;
    let settings = incident_settings(&auth).await?;
    let alarm_keyword: String = report.get("alarm_keyword");
    let kind = keywords
        .get(&alarm_keyword)
        .map(|(_, _, _, k)| k.as_str())
        .unwrap_or("incident");

    let alarmed_at: DateTime<Utc> = report.get("alarmed_at");
    let returned_at: DateTime<Utc> = report.get("returned_at");
    let report_alarmed = iso_req(alarmed_at);
    let report_returned = iso_req(returned_at);

    let vehicles_rows = sqlx::query(
        r#"select id, vehicle_id, alarmed_at, departed_at, returned_at, kilometres
           from incidents.report_vehicle where report_id = $1"#,
    )
    .bind(id)
    .fetch_all(&auth.db.pool)
    .await?;
    let vehicle_times: HashMap<String, (Option<String>, Option<String>)> = vehicles_rows
        .iter()
        .map(|v| {
            (
                v.get::<String, _>("vehicle_id"),
                (
                    iso(v.get("alarmed_at")),
                    iso(v.get("returned_at")),
                ),
            )
        })
        .collect();
    let vehicles: Vec<Value> = vehicles_rows
        .iter()
        .map(|v| {
            json!({
                "id": v.get::<Uuid, _>("id").to_string(),
                "vehicleId": v.get::<String, _>("vehicle_id"),
                "alarmedAt": iso(v.get("alarmed_at")),
                "departedAt": iso(v.get("departed_at")),
                "returnedAt": iso(v.get("returned_at")),
                "kilometres": v.get::<Option<i32>, _>("kilometres"),
            })
        })
        .collect();

    let personnel_rows = sqlx::query(
        r#"select id, person_id, guest_name, vehicle_id, standby_station_id, function,
                  breathing_apparatus, breathing_minutes, chemical_suit, breathing_device,
                  "from", "to", loss_of_earnings, during_working_hours, allowances,
                  compensation_override, injured, killed, booked_via, booked_at,
                  terminal_editable
           from incidents.report_personnel where report_id = $1"#,
    )
    .bind(id)
    .fetch_all(&auth.db.pool)
    .await?;

    let mut compensation_total = 0.0;
    let mut injured_count = 0i64;
    let mut killed_count = 0i64;
    let mut latest_booking: Option<DateTime<Utc>> = None;

    let personnel: Vec<Value> = personnel_rows
        .iter()
        .map(|p| {
            let person_id: Option<String> = p.get("person_id");
            let vehicle_id: Option<String> = p.get("vehicle_id");
            let standby: Option<String> = p.get("standby_station_id");
            let entry_from = iso(p.get("from"));
            let entry_to = iso(p.get("to"));
            let vehicle = if standby.is_some() {
                None
            } else {
                vehicle_id
                    .as_ref()
                    .and_then(|vid| vehicle_times.get(vid).cloned())
            };
            let (from, to) = effective_times(
                entry_from,
                entry_to,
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
            let comp = compute_compensation(
                &from,
                &to,
                person_id.is_none(),
                standby.is_some(),
                p.get::<bool, _>("during_working_hours"),
                &allowance_keys,
                override_pair,
                &settings,
                kind,
            );
            compensation_total += comp.amount;
            let injured: bool = p.get("injured");
            let killed: bool = p.get("killed");
            if killed {
                killed_count += 1;
            } else if injured {
                injured_count += 1;
            }
            let booked_at: Option<DateTime<Utc>> = p.get("booked_at");
            if let Some(b) = booked_at {
                if latest_booking.map(|l| b > l).unwrap_or(true) {
                    latest_booking = Some(b);
                }
            }
            json!({
                "id": p.get::<Uuid, _>("id").to_string(),
                "personId": person_id,
                "guestName": p.get::<String, _>("guest_name"),
                "vehicleId": vehicle_id,
                "standbyStationId": standby,
                "function": p.get::<Option<String>, _>("function"),
                "breathingApparatus": p.get::<bool, _>("breathing_apparatus"),
                "breathingMinutes": p.get::<Option<i32>, _>("breathing_minutes"),
                "chemicalSuit": p.get::<bool, _>("chemical_suit"),
                "breathingDevice": p.get::<Option<String>, _>("breathing_device"),
                "from": from,
                "to": to,
                "lossOfEarnings": p.get::<bool, _>("loss_of_earnings"),
                "duringWorkingHours": p.get::<bool, _>("during_working_hours"),
                "allowances": allowances,
                "compensationOverride": override_val,
                "injured": injured,
                "killed": killed,
                "bookedVia": p.get::<Option<String>, _>("booked_via"),
                "bookedAt": iso(booked_at),
                "terminalEditable": p.get::<bool, _>("terminal_editable"),
                "compensation": {
                    "hours": comp.hours,
                    "rate": comp.rate,
                    "allowances": comp.allowances,
                    "amount": comp.amount,
                    "overridden": comp.overridden,
                },
            })
        })
        .collect();

    let involved: Vec<Value> = sqlx::query(
        r#"select id, role, name, street, postal_code, city, phone, license_plate, notes
           from incidents.involved_party where report_id = $1"#,
    )
    .bind(id)
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .map(|p| {
        json!({
            "id": p.get::<Uuid, _>("id").to_string(),
            "role": p.get::<String, _>("role"),
            "name": p.get::<String, _>("name"),
            "street": p.get::<String, _>("street"),
            "postalCode": p.get::<String, _>("postal_code"),
            "city": p.get::<String, _>("city"),
            "phone": p.get::<String, _>("phone"),
            "licensePlate": p.get::<String, _>("license_plate"),
            "notes": p.get::<String, _>("notes"),
        })
    })
    .collect();

    let agencies: Vec<Value> = sqlx::query(
        r#"select id, organization, forces, vehicles, notes
           from incidents.other_agency where report_id = $1"#,
    )
    .bind(id)
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .map(|a| {
        json!({
            "id": a.get::<Uuid, _>("id").to_string(),
            "organization": a.get::<String, _>("organization"),
            "forces": a.get::<Option<i32>, _>("forces"),
            "vehicles": a.get::<Option<i32>, _>("vehicles"),
            "notes": a.get::<String, _>("notes"),
        })
    })
    .collect();

    let incident_id: Uuid = report.get("incident_id");
    let incident_row = sqlx::query(
        r#"select alarmed_at from incidents.incident where id = $1"#,
    )
    .bind(incident_id)
    .fetch_one(&auth.db.pool)
    .await?;
    let incident_alarmed: DateTime<Utc> = incident_row.get("alarmed_at");

    let sibling_primary: bool = sqlx::query_scalar(
        r#"select exists(select 1 from incidents.report where incident_id = $1 and id <> $2 and "primary")"#,
    )
    .bind(incident_id)
    .bind(id)
    .fetch_one(&auth.db.pool)
    .await?;

    let primary: bool = report.get("primary");
    let unit: Option<String> = report.get("unit");
    let department_id: Option<String> = report.get("department_id");
    let kw_meta = keywords.get(&alarm_keyword);

    let assignments: Vec<Assignment> = personnel
        .iter()
        .map(|p| {
            let person_id = p
                .get("personId")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let guest = p
                .get("guestName")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let label = person_id
                .as_ref()
                .map(|id| id.clone()) // filled below if we load names; fallback to id
                .unwrap_or(guest.clone());
            let rate = p
                .get("compensation")
                .and_then(|c| c.get("rate"));
            let rate_missing = person_id.is_some()
                && p.get("duringWorkingHours").and_then(|v| v.as_bool()) != Some(true)
                && p.get("compensationOverride").is_none()
                && rate.map(|v| v.is_null()).unwrap_or(true);
            Assignment {
                key: person_id
                    .clone()
                    .unwrap_or_else(|| format!("guest:{guest}")),
                person_id,
                label,
                vehicle_id: p
                    .get("vehicleId")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                standby_station_id: p
                    .get("standbyStationId")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                from: p
                    .get("from")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                to: p
                    .get("to")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                breathing_apparatus: p
                    .get("breathingApparatus")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                loss_of_earnings: p
                    .get("lossOfEarnings")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                during_working_hours: p
                    .get("duringWorkingHours")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                rate_missing,
            }
        })
        .collect();

    // Enrich labels from person names.
    let person_ids: Vec<String> = assignments
        .iter()
        .filter_map(|a| a.person_id.clone())
        .collect();
    let mut person_names: HashMap<String, String> = HashMap::new();
    let mut persons_facts: HashMap<String, PersonFacts> = HashMap::new();
    if !person_ids.is_empty() {
        let day = incident_alarmed
            .with_timezone(&chrono_tz::Europe::Berlin)
            .format("%Y-%m-%d")
            .to_string();
        let rows = sqlx::query(
            r#"select p.id::text as id, p.first_name, p.last_name, p.status, p.birth_date::text as birth_date,
                      coalesce(array_agg(m.department_id::text) filter (where m.id is not null
                        and m."from"::text <= $2 and (m."to" is null or m."to"::text >= $2)), '{}') as depts
               from masterdata.person p
               left join masterdata.membership m on m.person_id = p.id
               where p.id::text = any($1)
               group by p.id"#,
        )
        .bind(&person_ids)
        .bind(&day)
        .fetch_all(&auth.db.pool)
        .await?;
        for r in rows {
            let id: String = r.get("id");
            let first: String = r.get("first_name");
            let last: String = r.get("last_name");
            person_names.insert(id.clone(), format!("{last}, {first}"));
            let depts: Vec<String> = r.get("depts");
            persons_facts.insert(
                id.clone(),
                PersonFacts {
                    status: r.get("status"),
                    department_ids: depts,
                    birth_date: r.get("birth_date"),
                },
            );
        }
    }
    let assignments: Vec<Assignment> = assignments
        .into_iter()
        .map(|mut a| {
            if let Some(pid) = &a.person_id {
                if let Some(name) = person_names.get(pid) {
                    a.label = name.clone();
                }
            }
            a
        })
        .collect();

    let vehicle_times: Vec<VehicleTimes> = vehicles
        .iter()
        .map(|v| VehicleTimes {
            vehicle_id: v
                .get("vehicleId")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            alarmed_at: v
                .get("alarmedAt")
                .and_then(|x| x.as_str())
                .map(str::to_string),
            departed_at: v
                .get("departedAt")
                .and_then(|x| x.as_str())
                .map(str::to_string),
            returned_at: v
                .get("returnedAt")
                .and_then(|x| x.as_str())
                .map(str::to_string),
        })
        .collect();

    let vehicle_ids: Vec<String> = vehicle_times.iter().map(|v| v.vehicle_id.clone()).collect();
    let mut vehicles_map: HashMap<String, (i32, String)> = HashMap::new();
    if !vehicle_ids.is_empty() {
        let rows = sqlx::query(
            r#"select id::text as id, seats, designation from masterdata.vehicle where id::text = any($1)"#,
        )
        .bind(&vehicle_ids)
        .fetch_all(&auth.db.pool)
        .await?;
        for r in rows {
            vehicles_map.insert(
                r.get("id"),
                (r.get::<i32, _>("seats"), r.get("designation")),
            );
        }
    }

    let membership_settings: Option<Value> = sqlx::query_scalar(
        r#"select value from core.setting where section = 'masterdata.membership'"#,
    )
    .fetch_optional(&auth.db.pool)
    .await?;
    // `minimumAgeIncidents` of the membership settings (default 18 like Nest `MembershipSettings`).
    let minimum_age = Some(
        membership_settings
            .as_ref()
            .and_then(|v| v.get("minimumAgeIncidents"))
            .and_then(|v| v.as_i64())
            .map(|n| n as i32)
            .unwrap_or(18),
    );

    // Qualifications valid on the day of the incident (needed for breathing apparatus wearers).
    let mut qualifications: HashMap<String, Vec<String>> = HashMap::new();
    if !person_ids.is_empty() {
        let day = incident_alarmed
            .with_timezone(&chrono_tz::Europe::Berlin)
            .format("%Y-%m-%d")
            .to_string();
        let rows = sqlx::query(
            r#"select person_id::text as person_id, qualification from masterdata.person_qualification
               where person_id::text = any($1) and acquired_on::text <= $2
                 and (valid_until is null or valid_until::text >= $2)"#,
        )
        .bind(&person_ids)
        .bind(&day)
        .fetch_all(&auth.db.pool)
        .await?;
        for r in rows {
            qualifications
                .entry(r.get::<String, _>("person_id"))
                .or_default()
                .push(r.get::<String, _>("qualification"));
        }
    }

    // Assignments of the same persons in the other reports of the incident and in other incidents around the time.
    let (same_incident, other_incidents) = other_assignments(
        &auth,
        id,
        incident_id,
        alarmed_at,
        returned_at,
        &person_ids,
    )
    .await?;

    // Nest `ReportsService.findings`: `RESPIRATORY_PROTECTION_FITNESS.colors(wearers, alarmDate)`.
    let wearers: Vec<String> = assignments
        .iter()
        .filter(|a| a.breathing_apparatus)
        .filter_map(|a| a.person_id.clone())
        .collect();
    let alarm_date = compensation::local_date(&report_alarmed);
    let breathing_fitness =
        forga_core::fitness_lookup::colors(&auth.db.pool, &wearers, &alarm_date).await;

    let rule_input = RuleInput {
        primary,
        incident_has_primary: primary || sibling_primary,
        times: Times {
            alarmed_at: report_alarmed.clone(),
            departed_at: iso(report.get("departed_at")),
            arrived_at: iso(report.get("arrived_at")),
            ended_at: iso(report.get("ended_at")),
            returned_at: report_returned.clone(),
        },
        end_confirmed: report.get("end_confirmed"),
        incident_alarmed_at: Some(iso_req(incident_alarmed)),
        situation: report.get("situation"),
        actions: report.get("actions"),
        department_id: department_id.clone(),
        unit: unit
            .as_deref()
            .map(|key| units::get_unit(Some(key)).map(|u| u.vehicle_required).unwrap_or(false)),
        keyword_main_type: kw_meta.map(|(mt, _, _, _)| mt.clone()),
        keyword_requires_vehicle: kw_meta.map(|_| {
            // requires_vehicle from keyword map — reload
            true
        }),
        imported: report.get::<Option<String>, _>("managed_by").is_some(),
        personnel: assignments,
        same_incident,
        other_incidents,
        vehicle_times,
        vehicles: vehicles_map,
        qualifications,
        persons: persons_facts,
        minimum_age,
        breathing_fitness,
    };

    // Fix keyword requires_vehicle from DB
    let requires_vehicle: bool = sqlx::query_scalar(
        r#"select requires_vehicle from incidents.alarm_keyword where key = $1"#,
    )
    .bind(&alarm_keyword)
    .fetch_optional(&auth.db.pool)
    .await?
    .unwrap_or(true);
    let mut rule_input = rule_input;
    rule_input.keyword_requires_vehicle = kw_meta.map(|_| requires_vehicle);

    let raw_findings = evaluate_rules(&rule_input, &settings);
    let acknowledgements: Value = match acknowledgements_override {
        Some(value) => value,
        None => report.get("acknowledgements"),
    };
    let reasons: HashMap<String, Option<String>> = acknowledgements
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|a| {
            let rule = a.get("rule")?.as_str()?;
            let subject = a.get("subject").and_then(|v| v.as_str()).unwrap_or("");
            let reason = a
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            Some((format!("{rule}|{subject}"), reason))
        })
        .collect();
    let findings: Vec<Value> = raw_findings
        .into_iter()
        .map(|mut f| {
            let rule = f.get("rule").and_then(|v| v.as_str()).unwrap_or("");
            let subject = f
                .get("subject")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let level = f.get("level").and_then(|v| v.as_str()).unwrap_or("error");
            let reason = if level == "warning" {
                reasons.get(&format!("{rule}|{subject}")).cloned().flatten()
            } else {
                None
            };
            if let Some(obj) = f.as_object_mut() {
                obj.insert("acknowledged".into(), json!(reason.is_some()));
                obj.insert("reason".into(), json!(reason));
            }
            f
        })
        .collect();

    Ok(json!({
        "id": report.get::<Uuid, _>("id").to_string(),
        "incidentId": report.get::<Uuid, _>("incident_id").to_string(),
        "departmentId": report.get::<Option<String>, _>("department_id"),
        "unit": report.get::<Option<String>, _>("unit"),
        "number": report.get::<String, _>("number"),
        "primary": report.get::<bool, _>("primary"),
        "status": report.get::<String, _>("status"),
        "locked": report.get::<bool, _>("locked"),
        "lockedBy": report.get::<Option<String>, _>("locked_by"),
        "lockedAt": iso(report.get("locked_at")),
        "returnComment": report.get::<Option<String>, _>("return_comment"),
        "authorPersonId": report.get::<Option<String>, _>("author_person_id"),
        "managedBy": report.get::<Option<String>, _>("managed_by"),
        "endConfirmed": report.get::<bool, _>("end_confirmed"),
        "times": {
            "alarmedAt": report_alarmed,
            "departedAt": iso(report.get("departed_at")),
            "arrivedAt": iso(report.get("arrived_at")),
            "endedAt": iso(report.get("ended_at")),
            "returnedAt": report_returned,
        },
        "situation": report.get::<String, _>("situation"),
        "actions": report.get::<String, _>("actions"),
        "cause": report.get::<String, _>("cause"),
        "incidentCommander": report.get::<String, _>("incident_commander"),
        "weather": report.get::<Value, _>("weather"),
        "equipment": report.get::<String, _>("equipment"),
        "personnel": personnel,
        "vehicles": vehicles,
        "involvedParties": involved,
        "otherAgencies": agencies,
        "findings": findings,
        "compensationTotal": (compensation_total * 100.0).round() / 100.0,
        "injuries": {
            "hidden": false,
            "injured": injured_count,
            "killed": killed_count,
            "stepUpAvailable": false,
        },
        "version": report.get::<i32, _>("version"),
        "latestBookingAt": iso(latest_booking),
    }))
}

/// Personnel of the other reports of the incident (by department or unit) and of reports of other incidents within two
/// days of this report, with the times they are on duty (own times, else those of their vehicle, else of the report).
#[allow(clippy::type_complexity)]
async fn other_assignments(
    auth: &AuthState,
    report_id: Uuid,
    incident_id: Uuid,
    alarmed_at: DateTime<Utc>,
    returned_at: DateTime<Utc>,
    person_ids: &[String],
) -> ApiResult<(
    Vec<(String, Vec<(Option<String>, String, String)>)>,
    Vec<(String, String, String, String)>,
)> {
    let sibling_rows = sqlx::query(
        r#"select r.id as report_id, r.unit, d.name as department_name, p.id as personnel_id, p.person_id, p."from", p."to",
                  r.alarmed_at, r.returned_at, v.alarmed_at as v_alarmed, v.returned_at as v_returned
           from incidents.report r
           left join masterdata.department d on d.id::text = r.department_id
           left join incidents.report_personnel p on p.report_id = r.id
           left join incidents.report_vehicle v
             on v.report_id = r.id and v.vehicle_id = p.vehicle_id and p.standby_station_id is null
           where r.incident_id = $1 and r.id <> $2
           order by r.number, p.id"#,
    )
    .bind(incident_id)
    .bind(report_id)
    .fetch_all(&auth.db.pool)
    .await?;
    let mut same: Vec<(Uuid, String, Vec<(Option<String>, String, String)>)> = Vec::new();
    for r in sibling_rows {
        let sibling: Uuid = r.get("report_id");
        if !same.iter().any(|(id, _, _)| *id == sibling) {
            let name = r
                .get::<Option<String>, _>("department_name")
                .unwrap_or_else(|| format!("unit:{}", r.get::<Option<String>, _>("unit").unwrap_or_default()));
            same.push((sibling, name, Vec::new()));
        }
        // Reports without personnel still appear (left join), but have nobody to compare.
        let Some(entry) = same.iter_mut().find(|(id, _, _)| *id == sibling) else { continue };
        if r.get::<Option<Uuid>, _>("personnel_id").is_none() {
            continue;
        }
        let (from, to) = effective_times(
            iso(r.get("from")),
            iso(r.get("to")),
            &iso_req(r.get("alarmed_at")),
            &iso_req(r.get("returned_at")),
            Some((iso(r.get("v_alarmed")), iso(r.get("v_returned")))),
        );
        entry.2.push((r.get("person_id"), from, to));
    }
    let same = same.into_iter().map(|(_, name, list)| (name, list)).collect();

    let mut others = Vec::new();
    if !person_ids.is_empty() {
        let window = chrono::Duration::days(2);
        let rows = sqlx::query(
            r#"select i.dispatch_number, p.person_id, p."from", p."to", r.alarmed_at, r.returned_at,
                      v.alarmed_at as v_alarmed, v.returned_at as v_returned
               from incidents.report_personnel p
               join incidents.report r on r.id = p.report_id
               join incidents.incident i on i.id = r.incident_id
               left join incidents.report_vehicle v
                 on v.report_id = r.id and v.vehicle_id = p.vehicle_id and p.standby_station_id is null
               where p.person_id = any($1) and r.incident_id <> $2
                 and r.alarmed_at <= $3 and r.returned_at >= $4"#,
        )
        .bind(person_ids)
        .bind(incident_id)
        .bind(returned_at + window)
        .bind(alarmed_at - window)
        .fetch_all(&auth.db.pool)
        .await?;
        for r in rows {
            let (from, to) = effective_times(
                iso(r.get("from")),
                iso(r.get("to")),
                &iso_req(r.get("alarmed_at")),
                &iso_req(r.get("returned_at")),
                Some((iso(r.get("v_alarmed")), iso(r.get("v_returned")))),
            );
            others.push((
                r.get::<String, _>("dispatch_number"),
                r.get::<String, _>("person_id"),
                from,
                to,
            ));
        }
    }
    Ok((same, others))
}
