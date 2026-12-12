//! Training HTTP routes (Phase 4 – catalog and session reads, writes in `write`).

mod audit_references;
mod check_in;
mod digest;
pub mod events;
mod export;
pub mod import_sessions;
mod lists;
mod person_data;
mod search;
mod self_api;
mod write;

/// Registers training deadlines with the weekly digest (Nest `TrainingData`).
pub fn register_digest() {
    digest::register_digest();
}

/// Registers training `describePerson` / erasure handlers.
pub fn register_person_data() {
    person_data::register_person_data();
}

/// Registers training sessions with the global search (Nest `SearchRegistry`).
pub fn register_search() {
    search::register_search();
}

/// Nest `ExportRegistry.register('training', …)`.
pub fn register_export() {
    export::register_export();
}

/// Registers training ListRegistry templates.
pub fn register_lists() {
    lists::register_lists();
}

/// Registers training audit reference resolvers.
pub fn register_audit_references() {
    audit_references::register_audit_references();
}

/// Nest training history access.
pub fn register_history() {
    use forga_core::access::can_in;
    use forga_core::history_api::{self, HistoryAccess};
    use uuid::Uuid;

    const READ: &str = "training.read";
    const ATTENDANCE: &str = "training.attendance";

    history_api::register_permission("training.session_type", "training.settings.manage");
    history_api::register("training.session", |auth, user, id| async move {
        // Nest: `sessions.can(READ)` then mask attendance note unless `can(ATTENDANCE)`.
        let Ok(uuid) = Uuid::parse_str(&id) else {
            return Ok(HistoryAccess {
                allowed: false,
                hidden_fields: vec![],
            });
        };
        let depts: Option<Vec<String>> =
            sqlx::query_scalar("select department_ids from training.session where id = $1")
                .bind(uuid)
                .fetch_optional(&auth.db.pool)
                .await?;
        let Some(depts) = depts else {
            return Ok(HistoryAccess {
                allowed: false,
                hidden_fields: vec![],
            });
        };
        let allowed = depts.iter().any(|d| can_in(&user, READ, d));
        if !allowed {
            return Ok(HistoryAccess {
                allowed: false,
                hidden_fields: vec![],
            });
        }
        let attendance = depts.iter().any(|d| can_in(&user, ATTENDANCE, d));
        Ok(HistoryAccess {
            allowed: true,
            hidden_fields: if attendance {
                vec![]
            } else {
                vec!["training.attendance.note".into()]
            },
        })
    });
}

/// Nest attachment access for training sessions (`can(READ)` / `can(PLAN)||can(ATTENDANCE)`).
pub fn register_attachments() {
    use forga_core::access::can_in;

    const READ: &str = "training.read";
    const PLAN: &str = "training.plan";
    const ATTENDANCE: &str = "training.attendance";

    forga_core::attachments::register(
        "training.session",
        |auth, user, id| {
            Box::pin(async move {
                let Ok(uuid) = Uuid::parse_str(&id) else {
                    return false;
                };
                let depts: Option<Vec<String>> =
                    sqlx::query_scalar("select department_ids from training.session where id = $1")
                        .bind(uuid)
                        .fetch_optional(&auth.db.pool)
                        .await
                        .ok()
                        .flatten();
                depts.is_some_and(|d| d.iter().any(|dept| can_in(&user, READ, dept)))
            })
        },
        |auth, user, id| {
            Box::pin(async move {
                let Ok(uuid) = Uuid::parse_str(&id) else {
                    return false;
                };
                let depts: Option<Vec<String>> =
                    sqlx::query_scalar("select department_ids from training.session where id = $1")
                        .bind(uuid)
                        .fetch_optional(&auth.db.pool)
                        .await
                        .ok()
                        .flatten();
                depts.is_some_and(|d| {
                    d.iter()
                        .any(|dept| can_in(&user, PLAN, dept) || can_in(&user, ATTENDANCE, dept))
                })
            })
        },
        None,
        false,
    );
}

use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, NaiveDate, Utc};
use forga_core::access::{can_in, grant, Grant};
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use forga_core::guard::{require_permission, require_user};
use forga_core::validate::berlin_day_start;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

const READ: &str = "training.read";
const ATTENDANCE: &str = "training.attendance";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/training/types", get(types))
        .route("/api/training/sessions", get(sessions))
        .with_state(auth.clone())
        .merge(write::routes(auth.clone()))
        .merge(check_in::routes(auth.clone()))
        .merge(self_api::routes(auth))
}

fn iso(ts: Option<DateTime<Utc>>) -> Value {
    match ts {
        Some(t) => json!(t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        None => Value::Null,
    }
}

/// Nest `GET /api/training/types` — session only (global AuthGuard, no extra permission).
async fn types(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let _user = require_user(&auth, &jar, &headers).await?;
    let rows = sqlx::query(
        r#"select id, key, name, category, counts_for_participation, compensation, record,
                  active, sort_order, version
           from training.session_type
           order by sort_order asc, key asc"#,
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
                "category": r.get::<String, _>("category"),
                "countsForParticipation": r.get::<bool, _>("counts_for_participation"),
                "compensation": r.get::<String, _>("compensation"),
                "record": r.get::<Option<String>, _>("record"),
                "active": r.get::<bool, _>("active"),
                "sortOrder": r.get::<i32, _>("sort_order"),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

#[derive(Debug, Deserialize, Default)]
struct SessionsQuery {
    from: Option<String>,
    to: Option<String>,
    #[serde(rename = "departmentId")]
    department_id: Option<String>,
    #[serde(rename = "type")]
    session_type: Option<String>,
    category: Option<String>,
}

/// Nest `GET /api/training/sessions` — `visible(training.read)` + query filters; list overlaps stay empty.
async fn sessions(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<SessionsQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;

    let visible = match grant(&user, READ) {
        Some(Grant::Brigade) => None,
        Some(Grant::Departments(ids)) if !ids.is_empty() => Some(ids),
        _ => return Ok(Json(json!([]))),
    };

    let mut sql = String::from(
        r#"select id, type, title, starts_at, ends_at, station_id, department_ids,
                  responsible_person_id, instructor_ids, topic, goals, procedure, material,
                  status, closed_at, closed_by, version
           from training.session
           where 1=1"#,
    );
    let mut i = 1u32;
    let mut depts_bind: Option<Vec<String>> = None;
    let mut from_bind: Option<DateTime<Utc>> = None;
    let mut to_bind: Option<DateTime<Utc>> = None;
    let mut dept_filter: Option<Vec<String>> = None;
    let mut type_bind: Option<String> = None;
    let mut category_keys: Option<Vec<String>> = None;

    if let Some(depts) = visible {
        sql.push_str(&format!(" and department_ids && ${i}"));
        i += 1;
        depts_bind = Some(depts);
    }
    if let Some(from) = query.from.as_deref().filter(|d| d.len() == 10) {
        if let Ok(start) = berlin_day_start(from) {
            sql.push_str(&format!(" and starts_at >= ${i}"));
            i += 1;
            from_bind = Some(start);
        }
    }
    if let Some(to) = query.to.as_deref().filter(|d| d.len() == 10) {
        // Nest `berlinDayAfter(to)` = start of the next calendar day in Berlin.
        if let Ok(day) = NaiveDate::parse_from_str(to, "%Y-%m-%d") {
            if let Some(next_day) = day.succ_opt() {
                if let Ok(end) = berlin_day_start(&next_day.format("%Y-%m-%d").to_string()) {
                    sql.push_str(&format!(" and starts_at < ${i}"));
                    i += 1;
                    to_bind = Some(end);
                }
            }
        }
    }
    if let Some(dept) = query.department_id.as_deref().filter(|s| !s.is_empty()) {
        sql.push_str(&format!(" and department_ids && ${i}"));
        i += 1;
        dept_filter = Some(vec![dept.to_string()]);
    }
    if let Some(kind) = query.session_type.as_deref().filter(|s| !s.is_empty()) {
        sql.push_str(&format!(" and type = ${i}"));
        i += 1;
        type_bind = Some(kind.to_string());
    }
    if let Some(category) = query.category.as_deref().filter(|s| !s.is_empty()) {
        if !["training", "special-service", "other"].contains(&category) {
            return Err(forga_core::validate::invalid("category", "Invalid option: expected one of \"training\"|\"special-service\"|\"other\""));
        }
        let keys: Vec<String> = sqlx::query_scalar(
            r#"select key from training.session_type where category = $1"#,
        )
        .bind(category)
        .fetch_all(&auth.db.pool)
        .await?;
        sql.push_str(&format!(" and type = any(${i})"));
        i += 1;
        category_keys = Some(keys);
    }
    let _ = i;
    sql.push_str(" order by starts_at asc, id asc limit 1000");

    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
    if let Some(depts) = &depts_bind {
        q = q.bind(depts);
    }
    if let Some(from) = from_bind {
        q = q.bind(from);
    }
    if let Some(to) = to_bind {
        q = q.bind(to);
    }
    if let Some(dept) = &dept_filter {
        q = q.bind(dept);
    }
    if let Some(kind) = &type_bind {
        q = q.bind(kind);
    }
    if let Some(keys) = &category_keys {
        q = q.bind(keys);
    }
    let session_rows = q.fetch_all(&auth.db.pool).await?;

    let ids: Vec<Uuid> = session_rows.iter().map(|r| r.get("id")).collect();
    let mut attendance_by: HashMap<Uuid, Vec<(Value, String)>> = HashMap::new();
    if !ids.is_empty() {
        let att = sqlx::query(
            r#"select session_id, person_id, status, "from", "to", role, breathing_apparatus,
                      kilojoules, passed, injured, checked_in_at, checked_in_via, confirmed,
                      excuse_reason, note
               from training.attendance
               where session_id = any($1)
               order by id"#,
        )
        .bind(&ids)
        .fetch_all(&auth.db.pool)
        .await?;
        for r in att {
            let session_id: Uuid = r.get("session_id");
            let from: Option<DateTime<Utc>> = r.get("from");
            let to: Option<DateTime<Utc>> = r.get("to");
            let checked_in_at: Option<DateTime<Utc>> = r.get("checked_in_at");
            let note: String = r.get("note");
            attendance_by.entry(session_id).or_default().push((
                json!({
                    "personId": r.get::<String, _>("person_id"),
                    "status": r.get::<String, _>("status"),
                    "from": iso(from),
                    "to": iso(to),
                    "role": r.get::<Option<String>, _>("role"),
                    "breathingApparatus": r.get::<bool, _>("breathing_apparatus"),
                    "kilojoules": r.get::<Option<i32>, _>("kilojoules"),
                    "passed": r.get::<Option<bool>, _>("passed"),
                    "injured": r.get::<bool, _>("injured"),
                    "checkedInAt": iso(checked_in_at),
                    "checkedInVia": r.get::<Option<String>, _>("checked_in_via"),
                    "confirmed": r.get::<bool, _>("confirmed"),
                    "excuseReason": r.get::<Option<String>, _>("excuse_reason"),
                    "note": note.clone(),
                }),
                note,
            ));
        }
    }

    let items: Vec<Value> = session_rows
        .into_iter()
        .map(|r| {
            let id: Uuid = r.get("id");
            let starts_at: DateTime<Utc> = r.get("starts_at");
            let ends_at: DateTime<Utc> = r.get("ends_at");
            let closed_at: Option<DateTime<Utc>> = r.get("closed_at");
            let department_ids: Vec<String> = r.get("department_ids");
            // Nest `toDtoFor`: excuse note only for those who record attendance in a session department.
            let see_notes = department_ids.iter().any(|d| can_in(&user, ATTENDANCE, d));
            let attendance: Vec<Value> = attendance_by
                .remove(&id)
                .unwrap_or_default()
                .into_iter()
                .map(|(mut row, note)| {
                    if let Some(obj) = row.as_object_mut() {
                        obj.insert(
                            "note".into(),
                            json!(if see_notes { note } else { String::new() }),
                        );
                    }
                    row
                })
                .collect();
            json!({
                "id": id.to_string(),
                "type": r.get::<String, _>("type"),
                "title": r.get::<String, _>("title"),
                "startsAt": starts_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "endsAt": ends_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "stationId": r.get::<Option<String>, _>("station_id"),
                "departmentIds": department_ids,
                "responsiblePersonId": r.get::<Option<String>, _>("responsible_person_id"),
                "instructorIds": r.get::<Vec<String>, _>("instructor_ids"),
                "topic": r.get::<String, _>("topic"),
                "goals": r.get::<String, _>("goals"),
                "procedure": r.get::<String, _>("procedure"),
                "material": r.get::<String, _>("material"),
                "status": r.get::<String, _>("status"),
                "closedAt": iso(closed_at),
                "closedBy": r.get::<Option<String>, _>("closed_by"),
                "attendance": attendance,
                // Nest `list()` passes `[]` overlaps (unlike detail / create / update).
                "overlaps": [],
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}
