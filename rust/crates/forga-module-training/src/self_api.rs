//! Nest `TrainingSelfController` — "My area" sessions and excuses.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Datelike, Duration, Utc};
use forga_core::auth::AuthState;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor, HistoryParent};
use forga_core::validate::{berlin_day_start, parse_body};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

const SELF: &str = "training.self";
const SESSION: &str = "training.session";
const ATTENDANCE_ENTITY: &str = "training.attendance";
const ATTENDANCE_RENAMES: &[(&str, &str)] = &[("sessionId", "session")];
const WEEKS_AHEAD: i64 = 8;
const PAST_DAYS: i64 = 90;

fn attendance_parent(session_id: Uuid) -> Option<HistoryParent> {
    Some(HistoryParent::new(SESSION, session_id))
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/training/me", get(get_me))
        .route(
            "/api/training/me/sessions/{id}/excuse",
            put(excuse).delete(withdraw),
        )
        .with_state(auth)
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn bad(code: &str) -> ForgaError {
    ForgaError::bad_request(code)
}

fn conflict(code: &str) -> ForgaError {
    ForgaError::conflict(code)
}

async fn own_person(pool: &PgPool, person_id: &str) -> ApiResult<(String, Vec<String>)> {
    let row = sqlx::query(
        r#"select p.id::text as id,
                  coalesce((select array_agg(distinct m.department_id::text)
                     from masterdata.membership m
                     where m.person_id = p.id and m."from" <= current_date
                       and (m."to" is null or m."to" >= current_date)), '{}') as department_ids
           from masterdata.person p
           where p.id::text = $1"#,
    )
    .bind(person_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "training.noPerson"))?;
    Ok((row.get("id"), row.get("department_ids")))
}

fn my_session(row: &sqlx::postgres::PgRow, person_id: &str, attendance: &[(String, String, Option<String>, String)]) -> Value {
    let own = attendance
        .iter()
        .find(|(pid, _, _, _)| pid == person_id)
        .map(|(_, status, reason, note)| {
            json!({
                "status": status,
                "excuseReason": reason,
                "note": note,
            })
        });
    json!({
        "id": row.get::<Uuid, _>("id").to_string(),
        "type": row.get::<String, _>("type"),
        "title": row.get::<String, _>("title"),
        "startsAt": iso(row.get("starts_at")),
        "endsAt": iso(row.get("ends_at")),
        "stationId": row.get::<Option<String>, _>("station_id"),
        "departmentIds": row.get::<Vec<String>, _>("department_ids"),
        "status": row.get::<String, _>("status"),
        "own": own,
    })
}

async fn load_attendance(pool: &PgPool, session_ids: &[Uuid]) -> ApiResult<std::collections::HashMap<Uuid, Vec<(String, String, Option<String>, String)>>> {
    let mut map = std::collections::HashMap::new();
    if session_ids.is_empty() {
        return Ok(map);
    }
    let rows = sqlx::query(
        r#"select session_id, person_id, status, excuse_reason, note
           from training.attendance where session_id = any($1)"#,
    )
    .bind(session_ids)
    .fetch_all(pool)
    .await?;
    for r in rows {
        map.entry(r.get("session_id")).or_insert_with(Vec::new).push((
            r.get("person_id"),
            r.get("status"),
            r.get("excuse_reason"),
            r.get("note"),
        ));
    }
    Ok(map)
}

async fn get_me(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, SELF).await?;
    let person_id = user
        .person_id
        .as_deref()
        .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "training.noPerson"))?;
    let (person_id, department_ids) = own_person(&auth.db.pool, person_id).await?;
    let now = Utc::now();
    let upcoming_until = now + Duration::weeks(WEEKS_AHEAD);
    let past_from = now - Duration::days(PAST_DAYS);
    let year = now.with_timezone(&chrono_tz::Europe::Berlin).year();
    let year_start = berlin_day_start(&format!("{year}-01-01"))?;

    let counting: Vec<String> = sqlx::query_scalar(
        "select key from training.session_type where counts_for_participation = true",
    )
    .fetch_all(&auth.db.pool)
    .await?;

    let upcoming = sqlx::query(
        r#"select id, type, title, starts_at, ends_at, station_id, department_ids, status
           from training.session
           where department_ids && $1
             and ends_at >= $2 and starts_at < $3
           order by starts_at asc"#,
    )
    .bind(&department_ids)
    .bind(now)
    .bind(upcoming_until)
    .fetch_all(&auth.db.pool)
    .await?;

    let past = sqlx::query(
        r#"select id, type, title, starts_at, ends_at, station_id, department_ids, status
           from training.session
           where department_ids && $1
             and ends_at < $2 and ends_at >= $3
           order by starts_at desc"#,
    )
    .bind(&department_ids)
    .bind(now)
    .bind(past_from)
    .fetch_all(&auth.db.pool)
    .await?;

    let year = sqlx::query(
        r#"select id, type, title, starts_at, ends_at, station_id, department_ids, status
           from training.session
           where department_ids && $1
             and type = any($2)
             and status = 'closed'
             and starts_at >= $3"#,
    )
    .bind(&department_ids)
    .bind(&counting)
    .bind(year_start)
    .fetch_all(&auth.db.pool)
    .await?;

    let mut ids: Vec<Uuid> = upcoming.iter().map(|r| r.get("id")).collect();
    ids.extend(past.iter().map(|r| r.get::<Uuid, _>("id")));
    ids.extend(year.iter().map(|r| r.get::<Uuid, _>("id")));
    let attendance = load_attendance(&auth.db.pool, &ids).await?;

    let map_sessions = |rows: Vec<sqlx::postgres::PgRow>| -> Vec<Value> {
        rows.into_iter()
            .map(|r| {
                let id: Uuid = r.get("id");
                let empty = Vec::new();
                my_session(&r, &person_id, attendance.get(&id).unwrap_or(&empty))
            })
            .collect()
    };

    let mut present = 0i64;
    let mut excused = 0i64;
    for r in &year {
        let id: Uuid = r.get("id");
        if let Some((_, status, _, _)) = attendance
            .get(&id)
            .and_then(|a| a.iter().find(|(pid, _, _, _)| pid == &person_id))
        {
            if status == "present" {
                present += 1;
            } else if status == "excused" {
                excused += 1;
            }
        }
    }

    Ok(Json(json!({
        "upcoming": map_sessions(upcoming),
        "past": map_sessions(past),
        "year": {
            "sessions": year.len(),
            "present": present,
            "excused": excused,
        }
    })))
}

#[derive(Deserialize)]
struct ExcuseBody {
    reason: Option<String>,
    note: Option<String>,
}

async fn own_session(pool: &PgPool, id: &str, department_ids: &[String]) -> ApiResult<(Uuid, DateTime<Utc>, String)> {
    let uuid = Uuid::parse_str(id).map_err(|_| ForgaError::not_found())?;
    let row = sqlx::query(
        r#"select id, ends_at, status, department_ids
           from training.session where id = $1"#,
    )
    .bind(uuid)
    .fetch_optional(pool)
    .await?
    .ok_or_else(ForgaError::not_found)?;
    let depts: Vec<String> = row.get("department_ids");
    if !depts.iter().any(|d| department_ids.contains(d)) {
        return Err(ForgaError::not_found());
    }
    let status: String = row.get("status");
    if status == "closed" {
        return Err(conflict("training.closed"));
    }
    let ends_at: DateTime<Utc> = row.get("ends_at");
    if ends_at < Utc::now() {
        return Err(bad("training.excusePast"));
    }
    Ok((row.get("id"), ends_at, status))
}

async fn excuse(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, SELF).await?;
    let person_id = user
        .person_id
        .as_deref()
        .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "training.noPerson"))?;
    let (person_id, department_ids) = own_person(&auth.db.pool, person_id).await?;
    let input: ExcuseBody = parse_body(body)?;
    // Nest `ExcuseInput`: the reason is a required choice, the note at most 500 characters.
    let reason = match input.reason.filter(|s| !s.is_empty()) {
        None => return Err(forga_core::validate::invalid("reason", "Invalid option: expected one of \"work\"|\"private\"|\"sick\"|\"vacation\"|\"other\"")),
        Some(r) if !["work", "private", "sick", "vacation", "other"].contains(&r.as_str()) => {
            return Err(forga_core::validate::invalid("reason", "Invalid option: expected one of \"work\"|\"private\"|\"sick\"|\"vacation\"|\"other\""))
        }
        Some(r) => Some(r),
    };
    let note = input.note.unwrap_or_default().trim().to_string();
    if note.chars().count() > 500 {
        return Err(forga_core::validate::invalid("note", "Too big: expected string to have <=500 characters"));
    }

    let (session_id, _, _) = own_session(&auth.db.pool, &id, &department_ids).await?;
    let existing = sqlx::query(
        "select id, status from training.attendance where session_id = $1 and person_id = $2",
    )
    .bind(session_id)
    .bind(&person_id)
    .fetch_optional(&auth.db.pool)
    .await?;
    if existing.as_ref().is_some_and(|r| r.get::<String, _>("status") == "present") {
        return Err(conflict("training.alreadyPresent"));
    }

    // Nest `TrainingSelfController.excuse`: flush AttendanceEntity → HistorySubscriber.
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    if let Some(row) = existing {
        let attendance_id: Uuid = row.get("id");
        let before = history::load_fields(&mut *tx, ATTENDANCE_ENTITY, attendance_id, ATTENDANCE_RENAMES, &[])
            .await?
            .unwrap_or_default();
        sqlx::query(
            r#"update training.attendance
               set status = 'excused', excuse_reason = $2, note = $3
               where id = $1"#,
        )
        .bind(attendance_id)
        .bind(&reason)
        .bind(&note)
        .execute(&mut *tx)
        .await?;
        let _ = history::record_updated(
            &mut *tx,
            &actor,
            ATTENDANCE_ENTITY,
            attendance_id,
            attendance_parent(session_id),
            &before,
            ATTENDANCE_RENAMES,
        )
        .await?;
    } else {
        let attendance_id = Uuid::now_v7();
        sqlx::query(
            r#"insert into training.attendance
               (id, session_id, person_id, status, excuse_reason, note, checked_in_at, breathing_apparatus, injured, confirmed)
               values ($1, $2, $3, 'excused', $4, $5, null, false, false, false)"#,
        )
        .bind(attendance_id)
        .bind(session_id)
        .bind(&person_id)
        .bind(&reason)
        .bind(&note)
        .execute(&mut *tx)
        .await?;
        // Nest create leaves checkedInVia undefined.
        history::record_created_skipping(
            &mut *tx,
            &actor,
            ATTENDANCE_ENTITY,
            attendance_id,
            attendance_parent(session_id),
            ATTENDANCE_RENAMES,
            &["checkedInVia"],
        )
        .await?;
    }
    tx.commit().await?;

    let row = sqlx::query(
        r#"select id, type, title, starts_at, ends_at, station_id, department_ids, status
           from training.session where id = $1"#,
    )
    .bind(session_id)
    .fetch_one(&auth.db.pool)
    .await?;
    let attendance = load_attendance(&auth.db.pool, &[session_id]).await?;
    let empty = Vec::new();
    Ok((
        StatusCode::OK,
        Json(my_session(
            &row,
            &person_id,
            attendance.get(&session_id).unwrap_or(&empty),
        )),
    ))
}

async fn withdraw(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, SELF).await?;
    let person_id = user
        .person_id
        .as_deref()
        .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "training.noPerson"))?;
    let (person_id, department_ids) = own_person(&auth.db.pool, person_id).await?;
    let (session_id, _, _) = own_session(&auth.db.pool, &id, &department_ids).await?;
    // Nest `TrainingSelfController.withdraw`: remove excused attendance → HistorySubscriber deleted.
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    if let Some(attendance_id) = sqlx::query_scalar::<_, Uuid>(
        r#"select id from training.attendance
           where session_id = $1 and person_id = $2 and status = 'excused'"#,
    )
    .bind(session_id)
    .bind(&person_id)
    .fetch_optional(&mut *tx)
    .await?
    {
        history::record_deleted(
            &mut *tx,
            &actor,
            ATTENDANCE_ENTITY,
            attendance_id,
            attendance_parent(session_id),
        )
        .await?;
        sqlx::query("delete from training.attendance where id = $1")
            .bind(attendance_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    let row = sqlx::query(
        r#"select id, type, title, starts_at, ends_at, station_id, department_ids, status
           from training.session where id = $1"#,
    )
    .bind(session_id)
    .fetch_one(&auth.db.pool)
    .await?;
    let attendance = load_attendance(&auth.db.pool, &[session_id]).await?;
    let empty = Vec::new();
    Ok((
        StatusCode::OK,
        Json(my_session(
            &row,
            &person_id,
            attendance.get(&session_id).unwrap_or(&empty),
        )),
    ))
}
