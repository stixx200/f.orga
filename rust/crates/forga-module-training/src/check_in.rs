//! Nest QR check-in, participation HTTP, and calendar feed.

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::access::{can_in, forbidden};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor, HistoryParent};
use forga_core::validate::parse_body;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use uuid::Uuid;

const READ: &str = "training.read";
const ATTENDANCE: &str = "training.attendance";
const SETTINGS: &str = "training.settings.manage";
const CORE_SETTINGS: &str = "core.settings.manage";
const SESSION: &str = "training.session";
const ATTENDANCE_ENTITY: &str = "training.attendance";
const ATTENDANCE_RENAMES: &[(&str, &str)] = &[("sessionId", "session")];

const CHECK_IN_ROTATION_SECONDS: i64 = 60;
const CHECK_IN_TICKET_MINUTES: i64 = 10;

fn attendance_parent(session_id: Uuid) -> Option<HistoryParent> {
    Some(HistoryParent::new(SESSION, session_id))
}

type HmacSha256 = Hmac<Sha256>;

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/training/sessions/{id}/check-in", get(check_in_code))
        .route("/api/training/check-in/start", get(start_check_in))
        .route("/api/training/check-in", post(check_in))
        .route("/api/training/participation", get(participation))
        .route("/api/training/feed-links", get(feed_links))
        .route("/api/training/feed/{token}", get(feed))
        .with_state(auth)
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn check_in_period(now: DateTime<Utc>) -> i64 {
    now.timestamp() / CHECK_IN_ROTATION_SECONDS
}

fn hmac_b64url(secret: &str, message: &str, len: usize) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(message.as_bytes());
    let bytes = mac.finalize().into_bytes();
    URL_SAFE_NO_PAD.encode(bytes)[..len.min(43)].to_string()
}

fn check_in_signature(secret: &str, session_id: &str, period: i64) -> String {
    hmac_b64url(secret, &format!("{session_id}:{period}"), 22)
}

fn ticket_signature(secret: &str, session_id: &str, expires: i64) -> String {
    hmac_b64url(secret, &format!("{session_id}:ticket:{expires}"), 22)
}

fn department_feed_token(feed_token: &str, department_id: &str) -> String {
    hmac_b64url(feed_token, &format!("department:{department_id}"), 32)
}

fn same_token(a: &str, b: &str) -> bool {
    let ha = Sha256::digest(a.as_bytes());
    let hb = Sha256::digest(b.as_bytes());
    // Constant-time-ish compare of fixed digests.
    ha.as_slice() == hb.as_slice()
}

fn random_secret() -> String {
    let mut buf = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

async fn training_settings(pool: &PgPool) -> ApiResult<Value> {
    let value: Option<Value> =
        sqlx::query_scalar("select value from core.setting where section = 'training.general'")
            .fetch_optional(pool)
            .await?;
    Ok(value.unwrap_or_else(|| {
        json!({
            "checkInBeforeMinutes": 30,
            "feedToken": null,
        })
    }))
}

async fn check_in_window(pool: &PgPool, starts_at: DateTime<Utc>, ends_at: DateTime<Utc>) -> ApiResult<(DateTime<Utc>, DateTime<Utc>)> {
    let settings = training_settings(pool).await?;
    let minutes = settings
        .get("checkInBeforeMinutes")
        .and_then(Value::as_i64)
        .unwrap_or(30);
    Ok((starts_at - Duration::minutes(minutes), ends_at))
}

fn can_any(user: &AuthedUser, permission: &str, department_ids: &[String]) -> bool {
    department_ids.iter().any(|d| can_in(user, permission, d))
}

async fn load_session_for_attendance(pool: &PgPool, user: &AuthedUser, id: &str) -> ApiResult<(Uuid, String, DateTime<Utc>, DateTime<Utc>, Vec<String>, Option<String>, Vec<String>, String)> {
    let uuid = Uuid::parse_str(id).map_err(|_| ForgaError::not_found())?;
    let row = sqlx::query(
        r#"select id, title, starts_at, ends_at, department_ids, responsible_person_id, instructor_ids,
                  status, check_in_secret
           from training.session where id = $1"#,
    )
    .bind(uuid)
    .fetch_optional(pool)
    .await?
    .ok_or_else(ForgaError::not_found)?;
    let depts: Vec<String> = row.get("department_ids");
    if !can_any(user, READ, &depts) {
        return Err(ForgaError::not_found());
    }
    Ok((
        row.get("id"),
        row.get("title"),
        row.get("starts_at"),
        row.get("ends_at"),
        depts,
        row.get("responsible_person_id"),
        row.get("instructor_ids"),
        row.get::<Option<String>, _>("check_in_secret").unwrap_or_default(),
    ))
}

/// Nest `SessionsService.checkInCode`: first QR request assigns `checkInSecret` and flushes (version bump).
/// History intentionally omits the secret (Nest would leak it via HistorySubscriber).
async fn ensure_secret(pool: &PgPool, session_id: Uuid, secret: &str) -> ApiResult<String> {
    if !secret.is_empty() {
        return Ok(secret.to_string());
    }
    let generated = random_secret();
    sqlx::query("update training.session set check_in_secret = $2, version = version + 1 where id = $1")
        .bind(session_id)
        .bind(&generated)
        .execute(pool)
        .await?;
    Ok(generated)
}

async fn check_in_code(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, ATTENDANCE).await?;
    let (session_id, _, starts_at, ends_at, depts, _, _, secret) =
        load_session_for_attendance(&auth.db.pool, &user, &id).await?;
    if !can_any(&user, ATTENDANCE, &depts) {
        return Err(forbidden(ATTENDANCE));
    }
    let secret = ensure_secret(&auth.db.pool, session_id, &secret).await?;
    let (from, until) = check_in_window(&auth.db.pool, starts_at, ends_at).await?;
    let now = Utc::now();
    let period = check_in_period(now);
    let checked_in: i64 = sqlx::query_scalar(
        "select count(*) from training.attendance where session_id = $1 and checked_in_at is not null",
    )
    .bind(session_id)
    .fetch_one(&auth.db.pool)
    .await?;
    Ok(Json(json!({
        "code": format!("{}.{}", session_id, check_in_signature(&secret, &session_id.to_string(), period)),
        "validFrom": iso(from),
        "validUntil": iso(until),
        "rotatesAt": iso(DateTime::from_timestamp((period + 1) * CHECK_IN_ROTATION_SECONDS, 0).unwrap_or(now)),
        "checkedIn": checked_in,
    })))
}

async fn scanned(pool: &PgPool, code: &str, now: DateTime<Utc>) -> ApiResult<(Uuid, String, DateTime<Utc>, DateTime<Utc>, Vec<String>, Option<String>, Vec<String>, String, String)> {
    let mut parts = code.split('.');
    let session_id = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();
    let uuid = if session_id.len() == 36 {
        Uuid::parse_str(&session_id.to_lowercase()).ok()
    } else {
        None
    };
    let Some(uuid) = uuid else {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "training.unknownCode"));
    };
    let row = sqlx::query(
        r#"select id, title, starts_at, ends_at, department_ids, responsible_person_id, instructor_ids,
                  status, check_in_secret
           from training.session where id = $1"#,
    )
    .bind(uuid)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "training.unknownCode"))?;
    let secret: Option<String> = row.get("check_in_secret");
    let signature = rest.last().copied();
    if secret.as_deref().unwrap_or("").is_empty() || signature.is_none() || rest.len() > 2 {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "training.unknownCode"));
    }
    let secret = secret.unwrap();
    let signature = signature.unwrap();
    let sid = uuid.to_string();
    if rest.len() == 2 {
        let expires_s = rest[0];
        if !expires_s.chars().all(|c| c.is_ascii_digit()) {
            return Err(ForgaError::new(StatusCode::NOT_FOUND, "training.unknownCode"));
        }
        let expires: i64 = expires_s.parse().unwrap_or(0);
        if ticket_signature(&secret, &sid, expires) != signature {
            return Err(ForgaError::new(StatusCode::NOT_FOUND, "training.unknownCode"));
        }
        if now.timestamp() > expires {
            return Err(ForgaError::bad_request("training.codeExpired"));
        }
    } else {
        let period = check_in_period(now);
        let ok = [period, period - 1]
            .into_iter()
            .any(|p| check_in_signature(&secret, &sid, p) == signature);
        if !ok {
            return Err(ForgaError::bad_request("training.codeExpired"));
        }
    }
    Ok((
        row.get("id"),
        row.get("title"),
        row.get("starts_at"),
        row.get("ends_at"),
        row.get("department_ids"),
        row.get("responsible_person_id"),
        row.get("instructor_ids"),
        row.get("status"),
        secret,
    ))
}

#[derive(Deserialize)]
struct StartQuery {
    code: Option<String>,
}

async fn start_check_in(
    State(auth): State<AuthState>,
    Query(q): Query<StartQuery>,
) -> axum::response::Response {
    let value = q.code.unwrap_or_default();
    let value: String = value.chars().take(200).collect();
    let ticket = if value.is_empty() {
        None
    } else {
        match scanned(&auth.db.pool, &value, Utc::now()).await {
            Ok((session_id, _, _, _, _, _, _, _, secret)) if value.split('.').count() == 2 => {
                let expires = Utc::now().timestamp() + CHECK_IN_TICKET_MINUTES * 60;
                Some(format!(
                    "{}.{}.{}",
                    session_id,
                    expires,
                    ticket_signature(&secret, &session_id.to_string(), expires)
                ))
            }
            _ => None,
        }
    };
    let redirect_code = ticket.unwrap_or(value);
    let location = format!(
        "/training/check-in?code={}",
        urlencoding_lite(&redirect_code)
    );
    (StatusCode::FOUND, [(header::LOCATION, location)]).into_response()
}

fn urlencoding_lite(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[derive(Deserialize)]
struct CheckInBody {
    code: String,
}

async fn check_in(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    let body: CheckInBody = parse_body(body)?;
    if body.code.len() < 8 {
        return Err(ForgaError::bad_request("validation.failed").with_params(json!({})));
    }
    let person_id = user
        .person_id
        .as_deref()
        .ok_or_else(|| ForgaError::bad_request("training.noPerson"))?;
    let now = Utc::now();
    let (session_id, title, starts_at, ends_at, depts, responsible, instructors, status, _) =
        scanned(&auth.db.pool, &body.code, now).await?;
    if status == "closed" {
        return Err(ForgaError::conflict("training.closed"));
    }
    let (from, until) = check_in_window(&auth.db.pool, starts_at, ends_at).await?;
    if now < from || now > until {
        return Err(ForgaError::bad_request("training.checkInClosed"));
    }

    let dept_ids: Vec<String> = sqlx::query_scalar(
        r#"select m.department_id::text from masterdata.membership m
           where m.person_id::text = $1 and m."from" <= current_date
             and (m."to" is null or m."to" >= current_date)"#,
    )
    .bind(person_id)
    .fetch_all(&auth.db.pool)
    .await?;

    let invited = dept_ids.iter().any(|d| depts.contains(d))
        || responsible.as_deref() == Some(person_id)
        || instructors.iter().any(|i| i == person_id)
        || sqlx::query_scalar::<_, bool>(
            "select exists(select 1 from training.attendance where session_id = $1 and person_id = $2)",
        )
        .bind(session_id)
        .bind(person_id)
        .fetch_one(&auth.db.pool)
        .await?;
    if !invited {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "training.notInvited"));
    }

    // Nest `SessionsService.checkIn`: flush AttendanceEntity/SessionEntity → HistorySubscriber.
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let session_before = history::load_fields(&mut *tx, SESSION, session_id, &[], &["checkInSecret"])
        .await?
        .unwrap_or_default();
    let existing = sqlx::query(
        "select id, status, checked_in_at from training.attendance where session_id = $1 and person_id = $2",
    )
    .bind(session_id)
    .bind(person_id)
    .fetch_optional(&mut *tx)
    .await?;

    if let Some(row) = existing {
        let attendance_id: Uuid = row.get("id");
        let att_status: String = row.get("status");
        let checked_in_at: Option<DateTime<Utc>> = row.get("checked_in_at");
        let before = history::load_fields(&mut *tx, ATTENDANCE_ENTITY, attendance_id, ATTENDANCE_RENAMES, &[])
            .await?
            .unwrap_or_default();
        // Nest: keep confirmed when already present; otherwise mark unconfirmed QR check-in.
        let confirmed_sql = if att_status == "present" {
            "confirmed"
        } else {
            "false"
        };
        if checked_in_at.is_some() {
            let sql = format!(
                "update training.attendance set status = 'present', confirmed = {confirmed_sql} \
                 where id = $1"
            );
            sqlx::query(&sql).bind(attendance_id).execute(&mut *tx).await?;
        } else {
            let sql = format!(
                "update training.attendance set status = 'present', checked_in_at = $2, \
                 checked_in_via = 'qr', confirmed = {confirmed_sql} \
                 where id = $1"
            );
            sqlx::query(&sql)
                .bind(attendance_id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
        }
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
               (id, session_id, person_id, status, checked_in_at, checked_in_via, confirmed, breathing_apparatus, injured, note)
               values ($1, $2, $3, 'present', $4, 'qr', false, false, false, '')"#,
        )
        .bind(attendance_id)
        .bind(session_id)
        .bind(person_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        // Nest create sets checkedInVia; excuseReason stays undefined.
        history::record_created_skipping(
            &mut *tx,
            &actor,
            ATTENDANCE_ENTITY,
            attendance_id,
            attendance_parent(session_id),
            ATTENDANCE_RENAMES,
            &["excuseReason"],
        )
        .await?;
    }

    if status == "planned" {
        sqlx::query("update training.session set status = 'held' where id = $1 and status = 'planned'")
            .bind(session_id)
            .execute(&mut *tx)
            .await?;
        if history::record_updated(
            &mut *tx,
            &actor,
            SESSION,
            session_id,
            None,
            &session_before,
            &[],
        )
        .await?
        {
            history::bump_version(&mut *tx, SESSION, session_id).await?;
        }
    }
    tx.commit().await?;

    Ok((
        StatusCode::OK,
        Json(json!({ "sessionId": session_id.to_string(), "title": title })),
    ))
}

#[derive(Deserialize)]
struct ParticipationQuery {
    from: Option<String>,
    to: Option<String>,
    #[serde(rename = "departmentId")]
    department_id: Option<String>,
}

fn berlin_date(dt: DateTime<Utc>) -> String {
    dt.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

fn hours(from: DateTime<Utc>, to: DateTime<Utc>) -> f64 {
    ((to - from).num_milliseconds() as f64 / 3_600_000.0 * 10.0).round() / 10.0
}

async fn participation(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<ParticipationQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let year = Utc::now().with_timezone(&Berlin).format("%Y").to_string();
    let from = q.from.unwrap_or_else(|| format!("{year}-01-01"));
    let to = q.to.unwrap_or_else(|| format!("{year}-12-31"));

    let sessions = sqlx::query(
        r#"select s.id, s.starts_at, s.ends_at, s.department_ids, s.status, s.type,
                  coalesce(t.counts_for_participation, true) as counts
           from training.session s
           left join training.session_type t on t.key = s.type
           where s.starts_at::date >= $1::date and s.starts_at::date <= $2::date
             and ($3::text is null or $3 = any(s.department_ids))
           order by s.starts_at"#,
    )
    .bind(&from)
    .bind(&to)
    .bind(q.department_id.as_deref())
    .fetch_all(&auth.db.pool)
    .await?;

    let counted: Vec<_> = sessions
        .into_iter()
        .filter(|r| {
            let status: String = r.get("status");
            let counts: bool = r.get("counts");
            status != "planned" && counts && can_any(&user, READ, &r.get::<Vec<String>, _>("department_ids"))
        })
        .collect();

    let session_ids: Vec<Uuid> = counted.iter().map(|r| r.get("id")).collect();
    let not_restricted = forga_core::privacy::not_restricted_sql(&auth.db.pool, "p.id::text").await;
    let members_sql = format!(
        r#"select p.id::text as id, m."from"::text as "from", m."to"::text as "to",
                  m.department_id::text as department_id, m."primary" as is_primary
           from masterdata.person p
           join masterdata.membership m on m.person_id = p.id
           where p.anonymized_at is null
             {not_restricted}
           order by p.id, m."from""#
    );
    let members_rows = sqlx::query(&members_sql).fetch_all(&auth.db.pool).await?;
    let mut members: HashMap<String, Vec<(String, Option<String>, String, bool)>> = HashMap::new();
    for r in members_rows {
        members.entry(r.get("id")).or_default().push((
            r.get("from"),
            r.get("to"),
            r.get("department_id"),
            r.get("is_primary"),
        ));
    }

    let mut attendance_by: HashMap<Uuid, Vec<(String, String, Option<DateTime<Utc>>, Option<DateTime<Utc>>)>> =
        HashMap::new();
    if !session_ids.is_empty() {
        let attendance = sqlx::query(
            r#"select session_id, person_id, status, a."from", a."to"
               from training.attendance a where session_id = any($1)"#,
        )
        .bind(&session_ids)
        .fetch_all(&auth.db.pool)
        .await?;
        for a in attendance {
            attendance_by.entry(a.get("session_id")).or_default().push((
                a.get("person_id"),
                a.get("status"),
                a.get("from"),
                a.get("to"),
            ));
        }
    }

    #[derive(Default)]
    struct Totals {
        sessions: i64,
        present: i64,
        excused: i64,
        hours: f64,
    }
    let mut by_person: HashMap<String, Totals> = HashMap::new();
    for session in &counted {
        let sid: Uuid = session.get("id");
        let starts: DateTime<Utc> = session.get("starts_at");
        let ends: DateTime<Utc> = session.get("ends_at");
        let depts: Vec<String> = session.get("department_ids");
        let date = berlin_date(starts);
        let departments: Vec<&str> = if let Some(filter) = q.department_id.as_deref() {
            vec![filter]
        } else {
            depts.iter().map(String::as_str).collect()
        };
        let mut concerned: HashSet<String> = members
            .iter()
            .filter(|(_, periods)| {
                periods.iter().any(|(from_d, to_d, dept, _)| {
                    departments.contains(&dept.as_str())
                        && from_d.as_str() <= date.as_str()
                        && to_d.as_deref().is_none_or(|t| t >= date.as_str())
                })
            })
            .map(|(id, _)| id.clone())
            .collect();
        let attendance = attendance_by.get(&sid).cloned().unwrap_or_default();
        for (pid, _, _, _) in &attendance {
            concerned.insert(pid.clone());
        }
        for person_id in &concerned {
            by_person.entry(person_id.clone()).or_default().sessions += 1;
        }
        for (pid, status, from_t, to_t) in attendance {
            let entry = by_person.entry(pid).or_default();
            if status == "present" {
                entry.present += 1;
                entry.hours += hours(from_t.unwrap_or(starts), to_t.unwrap_or(ends));
            } else if status == "excused" {
                entry.excused += 1;
            }
        }
    }

    let mut out: Vec<Value> = by_person
        .into_iter()
        .map(|(person_id, t)| {
            let primary = members.get(&person_id).and_then(|periods| {
                periods
                    .iter()
                    .filter(|(_, _, _, primary)| *primary)
                    .filter(|(from_d, _, _, _)| from_d.as_str() <= to.as_str())
                    .max_by(|a, b| a.0.cmp(&b.0))
                    .map(|(_, _, dept, _)| dept.clone())
            });
            let rate = if t.sessions > 0 {
                ((t.present as f64 / t.sessions as f64) * 100.0).round() as i64
            } else {
                0
            };
            json!({
                "personId": person_id,
                "departmentId": primary,
                "sessions": t.sessions,
                "present": t.present,
                "excused": t.excused,
                "rate": rate,
                "hours": (t.hours * 10.0).round() / 10.0,
            })
        })
        .collect();
    out.sort_by(|a, b| {
        a.get("personId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("personId").and_then(Value::as_str).unwrap_or(""))
    });
    Ok(Json(json!(out)))
}

async fn feed_links(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let manager = forga_core::auth::AuthState::can(&user, SETTINGS)
        || forga_core::auth::AuthState::can(&user, CORE_SETTINGS);
    if !manager {
        let mut error = ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden");
        error.body.permissions = Some(vec![SETTINGS.into(), CORE_SETTINGS.into()]);
        return Err(error);
    }
    let settings = training_settings(&auth.db.pool).await?;
    let feed_token = settings.get("feedToken").and_then(Value::as_str).filter(|s| !s.is_empty());
    let Some(token) = feed_token else {
        return Ok(Json(json!({ "all": null, "departments": [] })));
    };
    let depts = sqlx::query(
        r#"select id::text as id, name from masterdata.department order by name"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let departments: Vec<Value> = depts
        .into_iter()
        .map(|r| {
            let id: String = r.get("id");
            let dept_token = department_feed_token(token, &id);
            json!({
                "departmentId": id,
                "name": r.get::<String, _>("name"),
                "path": format!("/api/training/feed/{dept_token}.ics?departmentId={id}"),
            })
        })
        .collect();
    Ok(Json(json!({
        "all": format!("/api/training/feed/{token}.ics"),
        "departments": departments,
    })))
}

#[derive(Deserialize)]
struct FeedQuery {
    #[serde(rename = "departmentId")]
    department_id: Option<String>,
}

fn ics_time(dt: DateTime<Utc>) -> String {
    dt.format("%Y%m%dT%H%M%SZ").to_string()
}

fn ics_text(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace(',', "\\,")
        .replace(';', "\\;")
        .replace('\n', "\\n")
}

async fn feed(
    State(auth): State<AuthState>,
    Path(token): Path<String>,
    Query(q): Query<FeedQuery>,
) -> ApiResult<impl IntoResponse> {
    let settings = training_settings(&auth.db.pool).await?;
    let feed_token = settings
        .get("feedToken")
        .and_then(Value::as_str)
        .unwrap_or("");
    let given = token.strip_suffix(".ics").unwrap_or("");
    let brigade = !feed_token.is_empty() && same_token(given, feed_token);
    let department = !feed_token.is_empty()
        && q.department_id.as_ref().is_some_and(|d| same_token(given, &department_feed_token(feed_token, d)));
    if !brigade && !department {
        return Err(ForgaError::not_found());
    }
    let since = Utc::now() - Duration::days(90);
    let sessions = sqlx::query(
        r#"select id, title, topic, starts_at, ends_at, department_ids
           from training.session
           where starts_at >= $1
             and ($2::text is null or $2 = any(department_ids))
           order by starts_at asc
           limit 2000"#,
    )
    .bind(since)
    .bind(q.department_id.as_deref())
    .fetch_all(&auth.db.pool)
    .await?;

    let names: HashMap<String, String> = sqlx::query(
        r#"select id::text as id, name from masterdata.department"#,
    )
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .map(|r| (r.get("id"), r.get("name")))
    .collect();

    let mut body = String::from(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//f.orga//training//DE\r\nX-WR-CALNAME:f.orga Dienstplan\r\n",
    );
    let now = Utc::now();
    for s in sessions {
        let id: Uuid = s.get("id");
        let title: String = s.get("title");
        let topic: String = s.get("topic");
        let starts: DateTime<Utc> = s.get("starts_at");
        let ends: DateTime<Utc> = s.get("ends_at");
        let depts: Vec<String> = s.get("department_ids");
        let dept_names = depts
            .iter()
            .map(|d| names.get(d).cloned().unwrap_or_default())
            .filter(|n| !n.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        let description = [topic, dept_names]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        body.push_str("BEGIN:VEVENT\r\n");
        body.push_str(&format!("UID:{id}@forga\r\n"));
        body.push_str(&format!("DTSTAMP:{}\r\n", ics_time(now)));
        body.push_str(&format!("DTSTART:{}\r\n", ics_time(starts)));
        body.push_str(&format!("DTEND:{}\r\n", ics_time(ends)));
        body.push_str(&format!("SUMMARY:{}\r\n", ics_text(&title)));
        body.push_str(&format!("DESCRIPTION:{}\r\n", ics_text(&description)));
        body.push_str("END:VEVENT\r\n");
    }
    body.push_str("END:VCALENDAR\r\n");

    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/calendar; charset=utf-8")],
        body,
    ))
}
