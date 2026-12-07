//! Kiosk business logic (Nest `KioskService` + terminal booking / check-in / licence self-check).

use std::cmp::Ordering;

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use forga_core::auth::AuthState;
use forga_core::crypto::server_key;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::history::{self, HistoryActor, HistoryParent};
use forga_core::rate_limits::{self, RateLimitRule};
use forga_core::validate::{berlin_date, berlin_today, parse_body};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::Sha256;
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use super::terminal_auth::Terminal;

type HmacSha256 = Hmac<Sha256>;

const WRITES: RateLimitRule = RateLimitRule {
    limit: 120,
    window_ms: 10 * 60_000,
    block_ms: None,
};
const SEARCHES: RateLimitRule = RateLimitRule {
    limit: 30,
    window_ms: 60_000,
    block_ms: None,
};
const UNKNOWN_CODES: RateLimitRule = RateLimitRule {
    limit: 10,
    window_ms: 10 * 60_000,
    block_ms: Some(10 * 60_000),
};
const ONCE_AN_HOUR: RateLimitRule = RateLimitRule {
    limit: 1,
    window_ms: 60 * 60_000,
    block_ms: None,
};
const FUTURE_TOLERANCE_MS: i64 = 5 * 60_000;
const MATCH_WINDOW_MS: i64 = 2 * 3_600_000;
const ATTENDANCE_TOLERANCE_MINUTES: i64 = 15;
const BOOKED_VIA_TERMINAL: &str = "info-terminal";
const CHECKED_IN_VIA_TERMINAL: &str = "info-terminal";
const MAX_REVISIONS: i64 = 50;
/// Nest historized children of `ReportEntity` (HistorySubscriber via terminal booking flush).
const REPORT_ENTITY: &str = "incidents.report";
const PERSONNEL_ENTITY: &str = "incidents.report_personnel";
const VEHICLE_ENTITY: &str = "incidents.report_vehicle";
const CHILD_RENAMES: &[(&str, &str)] = &[("reportId", "report")];
/// Nest `DriverLicenseCheck` ManyToOne renames for history (`driver-licenses.service.ts` flush).
const CHECK_RENAMES: &[(&str, &str)] = &[("personId", "person"), ("checkedById", "checkedBy")];
const SELF_DECLARATION_DE: &str =
    "Mein Führerschein ist gültig. Gegen mich besteht kein Fahrverbot und keine Entziehung der Fahrerlaubnis.";
const SELF_DECLARATION_EN: &str =
    "My driving licence is valid. I am not banned from driving and my licence has not been withdrawn.";

/// Nest `localeCompare(…, 'de')` approximation: case-insensitive, umlauts with their base letter.
fn de_collate(a: &str, b: &str) -> Ordering {
    let key = |value: &str| -> String {
        value
            .chars()
            .flat_map(|c| match c {
                'ä' | 'Ä' => vec!['a'],
                'ö' | 'Ö' => vec!['o'],
                'ü' | 'Ü' => vec!['u'],
                'ß' => vec!['s', 's'],
                other => other.to_lowercase().collect(),
            })
            .collect()
    };
    key(a).cmp(&key(b)).then_with(|| b.cmp(a))
}

fn coded(status: axum::http::StatusCode, code: &str) -> ForgaError {
    ForgaError::new(status, code)
}

fn too_many() -> ForgaError {
    coded(axum::http::StatusCode::TOO_MANY_REQUESTS, "info-terminal.tooManyRequests")
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn iso_opt(at: Option<DateTime<Utc>>) -> Value {
    match at {
        Some(t) => json!(iso(t)),
        None => Value::Null,
    }
}

pub fn street_without_number(street: &str) -> String {
    let re = regex::Regex::new(r"(?i)\s+\d+\s*[a-zA-Z]?(\s*[-–/]\s*\d+\s*[a-zA-Z]?)?\s*$").ok();
    match re {
        Some(re) => re.replace(street, "").trim().to_string(),
        None => street.trim().to_string(),
    }
}

fn normalize(s: Option<&str>) -> String {
    s.unwrap_or("")
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

async fn module_active(pool: &PgPool, module: &str) -> bool {
    sqlx::query_scalar::<_, bool>("select active from core.module where id = $1")
        .bind(module)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or(true)
}

struct ModuleSettings {
    idle_seconds: i64,
    max_alarm_age_hours: i64,
    after_end_minutes: i64,
    open_end_hours: i64,
}

async fn module_settings(pool: &PgPool) -> ApiResult<ModuleSettings> {
    let value: Value = sqlx::query_scalar("select value from core.setting where section = 'info-terminal.general'")
        .fetch_optional(pool)
        .await?
        .unwrap_or_else(|| json!({}));
    Ok(ModuleSettings {
        idle_seconds: value.get("idleSeconds").and_then(Value::as_i64).unwrap_or(60),
        max_alarm_age_hours: value.get("maxAlarmAgeHours").and_then(Value::as_i64).unwrap_or(6),
        after_end_minutes: value.get("afterEndMinutes").and_then(Value::as_i64).unwrap_or(60),
        open_end_hours: value.get("openEndHours").and_then(Value::as_i64).unwrap_or(6),
    })
}

struct Dept {
    id: String,
    name: String,
    short_name: String,
    dept_type: String,
}

async fn load_departments(pool: &PgPool, ids: &[String]) -> ApiResult<Vec<Dept>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let rows = sqlx::query(
        r#"select id::text as id, name, short_name, type from masterdata.department where id::text = any($1)"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let by_id: std::collections::HashMap<String, Dept> = rows
        .into_iter()
        .map(|r| {
            let id: String = r.get("id");
            (
                id.clone(),
                Dept {
                    id,
                    name: r.get("name"),
                    short_name: r.get("short_name"),
                    dept_type: r.get("type"),
                },
            )
        })
        .collect();
    Ok(ids.iter().filter_map(|id| by_id.get(id).cloned()).collect())
}

impl Clone for Dept {
    fn clone(&self) -> Self {
        Self {
            id: self.id.clone(),
            name: self.name.clone(),
            short_name: self.short_name.clone(),
            dept_type: self.dept_type.clone(),
        }
    }
}

fn departments_for(terminal: &Terminal, all: &[Dept], training: bool) -> Vec<Dept> {
    terminal
        .department_ids
        .iter()
        .enumerate()
        .filter_map(|(index, id)| {
            let d = all.iter().find(|d| d.id == *id)?;
            if index == 0 || training || d.dept_type == "operational" {
                Some(d.clone())
            } else {
                None
            }
        })
        .collect()
}

async fn require_department(pool: &PgPool, terminal: &Terminal, department_id: Option<&str>, training: bool) -> ApiResult<Dept> {
    let all = load_departments(pool, &terminal.department_ids).await?;
    let depts = departments_for(terminal, &all, training);
    depts
        .into_iter()
        .find(|d| Some(d.id.as_str()) == department_id)
        .ok_or_else(|| coded(axum::http::StatusCode::FORBIDDEN, "info-terminal.departmentNotAllowed"))
}

fn operational(dept: &Dept) -> ApiResult<()> {
    if dept.dept_type != "operational" {
        return Err(coded(axum::http::StatusCode::FORBIDDEN, "info-terminal.notOperational"));
    }
    Ok(())
}

async fn training_enabled(auth: &AuthState, terminal: &Terminal) -> bool {
    terminal.allow_training && module_active(&auth.db.pool, "training").await
}

async fn station(pool: &PgPool, terminal: &Terminal) -> ApiResult<(String, String, String)> {
    let row = sqlx::query("select id::text as id, name, city from masterdata.station where id::text = $1")
        .bind(&terminal.station_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| coded(axum::http::StatusCode::FORBIDDEN, "info-terminal.revoked"))?;
    Ok((row.get("id"), row.get("name"), row.get("city")))
}

async fn actor_name(pool: &PgPool, terminal: &Terminal) -> ApiResult<String> {
    let (_, name, _) = station(pool, terminal).await?;
    Ok(format!("Infoterminal {name} · {}", terminal.name))
}

async fn write_hit(auth: &AuthState, terminal: &Terminal) -> ApiResult<()> {
    if !rate_limits::hit(&auth.db, "info-terminal.write", &terminal.id.to_string(), &WRITES).await? {
        return Err(too_many());
    }
    Ok(())
}

async fn self_check_enabled(pool: &PgPool) -> bool {
    let value: Value = sqlx::query_scalar("select value from core.setting where section = 'masterdata.driverLicense'")
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
    value.get("mode").and_then(Value::as_str) == Some("periodic")
        && value.get("selfCheck").and_then(Value::as_bool).unwrap_or(false)
}

pub async fn terminal_dto(auth: &AuthState, terminal: &Terminal) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let settings = module_settings(pool).await?;
    let (station_id, station_name, city) = station(pool, terminal).await?;
    let training = training_enabled(auth, terminal).await;
    let all = load_departments(pool, &terminal.department_ids).await?;
    let depts = departments_for(terminal, &all, training);
    let brigade: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'brigade'")
        .fetch_optional(pool)
        .await?;
    let brigade_name = brigade
        .as_ref()
        .and_then(|b| b.get("name").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let driver_license_check = self_check_enabled(pool).await;
    Ok(json!({
        "brigadeName": brigade_name,
        "station": { "id": station_id, "name": station_name, "city": city },
        "name": terminal.name,
        "departments": depts.iter().map(|d| json!({
            "id": d.id, "name": d.name, "shortName": d.short_name, "operational": d.dept_type == "operational"
        })).collect::<Vec<_>>(),
        "allowNewIncident": terminal.allow_new_incident,
        "training": training,
        "driverLicenseCheck": driver_license_check,
        "language": terminal.language,
        "idleSeconds": settings.idle_seconds,
        "maxAlarmAgeHours": settings.max_alarm_age_hours,
        "afterEndMinutes": settings.after_end_minutes,
        "openEndHours": settings.open_end_hours,
        "now": iso(Utc::now()),
    }))
}

fn booking_window(alarmed_at: DateTime<Utc>, returned_at: DateTime<Utc>, end_confirmed: bool, settings: &ModuleSettings) -> (DateTime<Utc>, DateTime<Utc>) {
    let closes = if end_confirmed {
        returned_at + Duration::minutes(settings.after_end_minutes)
    } else {
        alarmed_at + Duration::hours(settings.open_end_hours)
    };
    (alarmed_at, closes)
}

fn window_open(opens: DateTime<Utc>, closes: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now >= opens && now <= closes
}

async fn external_leading(pool: &PgPool) -> bool {
    let value: Value = sqlx::query_scalar("select value from core.setting where section = 'incidents.general'")
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
    value.get("externalLeading").and_then(Value::as_str) == Some("mp-feuer")
}

pub async fn overview(auth: &AuthState, terminal: &Terminal, department_id: Option<&str>) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let dept = require_department(pool, terminal, department_id, true).await?;
    let settings = module_settings(pool).await?;
    let now = Utc::now();
    let mut incidents = Vec::new();
    if dept.dept_type == "operational" {
        let leading = external_leading(pool).await;
        let rows = sqlx::query(
            r#"select r.id, r.alarmed_at, r.returned_at, r.end_confirmed, r.status, r.locked, r.managed_by,
                      i.alarm_keyword, i.location,
                      (select count(*)::int from incidents.report_personnel p where p.report_id = r.id) as booked
               from incidents.report r
               join incidents.incident i on i.id = r.incident_id
               where r.department_id::text = $1 and r.unit is null and r.alarmed_at <= $2
                 and (
                   (r.end_confirmed and r.returned_at >= $3)
                   or (not r.end_confirmed and r.alarmed_at >= $4)
                 )
               order by r.alarmed_at desc"#,
        )
        .bind(&dept.id)
        .bind(now)
        .bind(now - Duration::minutes(settings.after_end_minutes))
        .bind(now - Duration::hours(settings.open_end_hours))
        .fetch_all(pool)
        .await?;
        for r in rows {
            let alarmed: DateTime<Utc> = r.get("alarmed_at");
            let returned: DateTime<Utc> = r.get("returned_at");
            let end_confirmed: bool = r.get("end_confirmed");
            let (opens, closes) = booking_window(alarmed, returned, end_confirmed, &settings);
            if !window_open(opens, closes, now) {
                continue;
            }
            let managed: Option<String> = r.get("managed_by");
            let led = leading && managed.as_deref() == Some("mp-feuer");
            let status: String = r.get("status");
            let locked: bool = r.get("locked");
            let location: Value = r.get("location");
            let street = [location.get("street").and_then(Value::as_str).unwrap_or(""), location.get("houseNumber").and_then(Value::as_str).unwrap_or("")]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            incidents.push(json!({
                "reportId": r.get::<Uuid, _>("id").to_string(),
                "alarmKeyword": r.get::<String, _>("alarm_keyword"),
                "alarmedAt": iso(alarmed),
                "street": street_without_number(&street),
                "city": location.get("city").and_then(Value::as_str).unwrap_or(""),
                "endedAt": if end_confirmed { json!(iso(returned)) } else { Value::Null },
                "closesAt": iso(closes),
                "bookable": status == "draft" && !locked && !led,
                "booked": r.get::<i32, _>("booked"),
            }));
        }
    }

    let mut result = json!({
        "incidents": incidents,
        "sessions": [],
        "upcoming": [],
        "next": Value::Null,
        "now": iso(now),
    });
    if !training_enabled(auth, terminal).await {
        return Ok(result);
    }
    let (_, station_name, _) = station(pool, terminal).await?;
    let before = training_before_minutes(pool).await?;
    let tomorrow = {
        let day = berlin_date(now);
        let naive = chrono::NaiveDate::parse_from_str(&day, "%Y-%m-%d").unwrap_or_else(|_| chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
        let next = naive.succ_opt().unwrap_or(naive);
        next.and_hms_opt(0, 0, 0)
            .and_then(|t| t.and_local_timezone(chrono_tz::Europe::Berlin).single())
            .map(|t| t.to_utc())
            .unwrap_or(now + Duration::days(1))
    };
    let sessions = terminal_sessions(pool, terminal, &dept, &settings, before, now, now + Duration::days(14)).await?;
    let mut open = Vec::new();
    let mut upcoming = Vec::new();
    let mut next = None;
    for s in sessions {
        let opens = DateTime::parse_from_rfc3339(s.get("opensAt").and_then(Value::as_str).unwrap_or(""))
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or(now);
        let closes = DateTime::parse_from_rfc3339(s.get("closesAt").and_then(Value::as_str).unwrap_or(""))
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or(now);
        let mut item = s;
        if let Some(obj) = item.as_object_mut() {
            let sid = obj.get("stationId").and_then(Value::as_str);
            obj.insert(
                "stationName".into(),
                if sid == Some(terminal.station_id.as_str()) {
                    json!(station_name)
                } else {
                    Value::Null
                },
            );
            obj.remove("stationId");
            obj.remove("departmentIds");
        }
        if opens <= now && closes >= now {
            open.push(item);
        } else if opens > now && opens < tomorrow {
            upcoming.push(item);
        } else if opens >= tomorrow && next.is_none() {
            next = Some(item);
        }
    }
    if let Some(obj) = result.as_object_mut() {
        obj.insert("sessions".into(), json!(open));
        obj.insert("upcoming".into(), json!(upcoming));
        obj.insert("next".into(), next.unwrap_or(Value::Null));
    }
    Ok(result)
}

async fn training_before_minutes(pool: &PgPool) -> ApiResult<i64> {
    let value: Value = sqlx::query_scalar("select value from core.setting where section = 'training.general'")
        .fetch_optional(pool)
        .await?
        .unwrap_or_else(|| json!({}));
    Ok(value.get("checkInBeforeMinutes").and_then(Value::as_i64).unwrap_or(30))
}

async fn terminal_sessions(
    pool: &PgPool,
    terminal: &Terminal,
    dept: &Dept,
    settings: &ModuleSettings,
    before: i64,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> ApiResult<Vec<Value>> {
    let rows = sqlx::query(
        r#"select s.id, s.title, s.starts_at, s.ends_at, s.station_id, s.department_ids,
                  (select count(*)::int from training.attendance a where a.session_id = s.id and a.status = 'present') as present
           from training.session s
           where $1 = any(s.department_ids)
             and s.status <> 'closed'
             and (s.station_id is null or s.station_id = $2)
             and s.ends_at >= $3
             and s.starts_at <= $4
           order by s.starts_at asc
           limit 50"#,
    )
    .bind(&dept.id)
    .bind(&terminal.station_id)
    .bind(from - Duration::minutes(settings.after_end_minutes))
    .bind(to + Duration::minutes(before))
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default);
    Ok(rows
        .into_iter()
        .map(|r| {
            let starts: DateTime<Utc> = r.get("starts_at");
            let ends: DateTime<Utc> = r.get("ends_at");
            json!({
                "sessionId": r.get::<Uuid, _>("id").to_string(),
                "title": r.get::<String, _>("title"),
                "startsAt": iso(starts),
                "endsAt": iso(ends),
                "stationId": r.get::<Option<String>, _>("station_id"),
                "departmentIds": r.get::<Vec<String>, _>("department_ids"),
                "opensAt": iso(starts - Duration::minutes(before)),
                "closesAt": iso(ends + Duration::minutes(settings.after_end_minutes)),
                "present": r.get::<i32, _>("present"),
            })
        })
        .collect())
}

fn tile_statuses(dept_type: &str) -> &'static [&'static str] {
    match dept_type {
        "youth" | "children" => &["youth"],
        "veterans" => &["veterans"],
        _ => &["probation", "active"],
    }
}

pub async fn members(auth: &AuthState, terminal: &Terminal, department_id: Option<&str>) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let dept = require_department(pool, terminal, department_id, true).await?;
    let today = berlin_today();
    let statuses = tile_statuses(&dept.dept_type);
    let not_restricted = forga_core::privacy::not_restricted_sql(pool, "p.id::text").await;
    let rows = sqlx::query(&format!(
        r#"select p.id::text as id, p.first_name, p.last_name, p.status
           from masterdata.person p
           join masterdata.membership m on m.person_id = p.id
           where m.department_id::text = $1
             and m."from"::text <= $2 and (m."to" is null or m."to"::text >= $2)
             and p.status = any($3)
             and p.anonymized_at is null
             {not_restricted}
           order by p.last_name, p.first_name"#,
    ))
    .bind(&dept.id)
    .bind(&today)
    .bind(statuses)
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default);
    Ok(json!(rows
        .into_iter()
        .map(|r| json!({
            "id": r.get::<String, _>("id"),
            "firstName": r.get::<String, _>("first_name"),
            "lastName": r.get::<String, _>("last_name"),
            "departments": [],
        }))
        .collect::<Vec<_>>()))
}

pub async fn search(auth: &AuthState, terminal: &Terminal, department_id: Option<&str>, query: &str) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let _ = require_department(pool, terminal, department_id, true).await?;
    if !rate_limits::hit(&auth.db, "info-terminal.search", &terminal.id.to_string(), &SEARCHES).await? {
        return Err(too_many());
    }
    let q = query.trim();
    if q.chars().count() < 3 {
        return Ok(json!([]));
    }
    let pattern = format!("%{}%", q.to_lowercase());
    let not_restricted = forga_core::privacy::not_restricted_sql(pool, "p.id::text").await;
    let rows = sqlx::query(&format!(
        r#"select p.id::text as id, p.first_name, p.last_name,
                  coalesce((select array_agg(d.short_name order by d.short_name)
                            from masterdata.membership m
                            join masterdata.department d on d.id = m.department_id
                            where m.person_id = p.id and m."from" <= current_date
                              and (m."to" is null or m."to" >= current_date)), '{{}}') as departments
           from masterdata.person p
           where p.status <> 'left' and p.anonymized_at is null
             {not_restricted}
             and (lower(p.first_name) like $1 or lower(p.last_name) like $1
                  or lower(p.first_name || ' ' || p.last_name) like $1
                  or exists (
                    select 1 from masterdata.membership m
                    join masterdata.department d on d.id = m.department_id
                    where m.person_id = p.id and lower(d.short_name) like $1
                  ))
           order by p.last_name, p.first_name
           limit 10"#,
    ))
    .bind(&pattern)
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default);
    Ok(json!(rows
        .into_iter()
        .map(|r| json!({
            "id": r.get::<String, _>("id"),
            "firstName": r.get::<String, _>("first_name"),
            "lastName": r.get::<String, _>("last_name"),
            "departments": r.get::<Vec<String>, _>("departments"),
        }))
        .collect::<Vec<_>>()))
}

fn normalize_rfid(value: &str) -> String {
    value
        .chars()
        .filter(|c| !matches!(c, ' ' | ':' | '-'))
        .flat_map(|c| c.to_uppercase())
        .collect()
}

fn token_hash(code: &str, secret: Option<&str>) -> Option<String> {
    let key = server_key(secret)?;
    let mut extract = HmacSha256::new_from_slice(&[0u8; 32]).ok()?;
    extract.update(&key);
    let prk = extract.finalize().into_bytes();
    let info = b"forga.masterdata.driver-license-token";
    let mut expand = HmacSha256::new_from_slice(&prk).ok()?;
    expand.update(info);
    expand.update(&[1u8]);
    let okm = expand.finalize().into_bytes();
    let mut mac = HmacSha256::new_from_slice(&okm[..32]).ok()?;
    mac.update(normalize_rfid(code).as_bytes());
    Some(hex::encode(mac.finalize().into_bytes()))
}

pub async fn identify(auth: &AuthState, terminal: &Terminal, department_id: Option<&str>, code: &str) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let _ = require_department(pool, terminal, department_id, true).await?;
    if !rate_limits::hit(&auth.db, "info-terminal.identify", &terminal.id.to_string(), &SEARCHES).await? {
        return Err(too_many());
    }
    let hash = token_hash(code, auth.config.secret_key.as_deref())
        .ok_or_else(|| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.codeNotRegistered"))?;
    let person_id: Option<Uuid> = sqlx::query_scalar(
        r#"select person_id from masterdata.person_device_token where code_hash = $1 and revoked_at is null
           union all
           select person_id from masterdata.driver_license_token where code_hash = $1 and revoked_at is null
           limit 1"#,
    )
    .bind(&hash)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let Some(person_id) = person_id else {
        return Err(coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.codeNotRegistered"));
    };
    let not_restricted = forga_core::privacy::not_restricted_sql(pool, "p.id::text").await;
    let row = sqlx::query(&format!(
        r#"select p.id::text as id, p.first_name, p.last_name, p.status,
                  coalesce((select array_agg(d.short_name order by d.short_name)
                            from masterdata.membership m
                            join masterdata.department d on d.id = m.department_id
                            where m.person_id = p.id and m."from" <= current_date
                              and (m."to" is null or m."to" >= current_date)), '{{}}') as departments
           from masterdata.person p
           where p.id = $1 and p.status <> 'left' and p.anonymized_at is null
             {not_restricted}"#,
    ))
    .bind(person_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.codeNotRegistered"))?;
    Ok(json!({
        "id": row.get::<String, _>("id"),
        "firstName": row.get::<String, _>("first_name"),
        "lastName": row.get::<String, _>("last_name"),
        "departments": row.get::<Vec<String>, _>("departments"),
    }))
}

// ----- reports / booking -----

pub async fn report(auth: &AuthState, terminal: &Terminal, department_id: Option<&str>, report_id: &str) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let dept = require_department(pool, terminal, department_id, true).await?;
    operational(&dept)?;
    let settings = module_settings(pool).await?;
    let detail = load_open_report(pool, terminal, report_id, &dept.id, &settings, Utc::now()).await?;
    Ok(detail)
}

async fn load_open_report(
    pool: &PgPool,
    terminal: &Terminal,
    report_id: &str,
    department_id: &str,
    settings: &ModuleSettings,
    now: DateTime<Utc>,
) -> ApiResult<Value> {
    let id = Uuid::parse_str(report_id).ok().filter(|_| report_id.len() == 36).ok_or_else(|| {
        coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.reportNotFound")
    })?;
    let row = sqlx::query(
        r#"select r.id, r.incident_id, r.department_id::text as department_id, r.unit, r.status, r.locked, r.managed_by,
                  r.alarmed_at, r.returned_at, r.end_confirmed,
                  i.alarm_keyword, i.location
           from incidents.report r
           join incidents.incident i on i.id = r.incident_id
           where r.id = $1"#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.reportNotFound"))?;
    if row.get::<Option<String>, _>("unit").is_some() || row.get::<Option<String>, _>("department_id").as_deref() != Some(department_id) {
        return Err(coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.reportNotFound"));
    }
    let alarmed: DateTime<Utc> = row.get("alarmed_at");
    let returned: DateTime<Utc> = row.get("returned_at");
    let end_confirmed: bool = row.get("end_confirmed");
    let (opens, closes) = booking_window(alarmed, returned, end_confirmed, settings);
    if !window_open(opens, closes, now) {
        return Err(ForgaError::conflict("info-terminal.windowClosed"));
    }
    let leading = external_leading(pool).await;
    let managed: Option<String> = row.get("managed_by");
    let led = leading && managed.as_deref() == Some("mp-feuer");
    let status: String = row.get("status");
    let locked: bool = row.get("locked");
    let location: Value = row.get("location");
    let street = [location.get("street").and_then(Value::as_str).unwrap_or(""), location.get("houseNumber").and_then(Value::as_str).unwrap_or("")]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let incident_id: Uuid = row.get("incident_id");

    let not_restricted_person = forga_core::privacy::not_restricted_sql(pool, "p.person_id").await;
    let entries_rows = sqlx::query(&format!(
        r#"select p.person_id, p.vehicle_id, p.standby_station_id, p.function, p.breathing_apparatus,
                  p."from", p."to", p.loss_of_earnings, p.during_working_hours, p.booked_via,
                  p.terminal_editable, p.booked_at, per.first_name, per.last_name
           from incidents.report_personnel p
           left join masterdata.person per on per.id::text = p.person_id
           where p.report_id = $1 and p.person_id is not null
             {not_restricted_person}"#,
    ))
    .bind(id)
    .fetch_all(pool)
    .await?;

    let siblings = sqlx::query(&format!(
        r#"select r.department_id::text as department_id, r.unit, p.person_id
           from incidents.report r
           join incidents.report_personnel p on p.report_id = r.id
           where r.incident_id = $1 and r.id <> $2 and p.person_id is not null
             {not_restricted_person}"#,
    ))
    .bind(incident_id)
    .bind(id)
    .fetch_all(pool)
    .await?;

    let dept_names: Vec<(String, String, String)> = sqlx::query("select id::text as id, name, short_name from masterdata.department")
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|r| (r.get("id"), r.get("name"), r.get("short_name")))
        .collect();
    let name_of = |id: &str| dept_names.iter().find(|(i, _, _)| i == id).map(|(_, n, _)| n.clone());
    let short_of = |id: &str| dept_names.iter().find(|(i, _, _)| i == id).map(|(_, _, s)| s.clone());

    let mut elsewhere = serde_json::Map::new();
    for s in &siblings {
        let pid: String = s.get("person_id");
        let dept: Option<String> = s.get("department_id");
        let unit: Option<String> = s.get("unit");
        let label = if let Some(d) = dept.as_deref().and_then(|d| name_of(d)) {
            json!({ "de": d, "en": d })
        } else {
            let u = unit.unwrap_or_default();
            json!({ "de": u, "en": u })
        };
        elsewhere.insert(pid, label);
    }

    let entries: Vec<Value> = entries_rows
        .iter()
        .map(|e| {
            let booked_via: Option<String> = e.get("booked_via");
            let editable = booked_via.as_deref() == Some(BOOKED_VIA_TERMINAL) && e.get::<bool, _>("terminal_editable");
            json!({
                "personId": e.get::<String, _>("person_id"),
                "firstName": e.get::<Option<String>, _>("first_name").unwrap_or_default(),
                "lastName": e.get::<Option<String>, _>("last_name").unwrap_or_default(),
                "vehicleId": e.get::<Option<String>, _>("vehicle_id"),
                "standby": e.get::<Option<String>, _>("standby_station_id").is_some(),
                "function": e.get::<Option<String>, _>("function"),
                "breathingApparatus": e.get::<bool, _>("breathing_apparatus"),
                "from": iso_opt(e.get("from")),
                "to": iso_opt(e.get("to")),
                "lossOfEarnings": e.get::<bool, _>("loss_of_earnings"),
                "duringWorkingHours": e.get::<bool, _>("during_working_hours"),
                "editable": editable,
                "bookedAt": iso_opt(e.get("booked_at")),
            })
        })
        .collect();

    let listed: Vec<String> = entries_rows.iter().filter_map(|e| e.get::<Option<String>, _>("vehicle_id")).collect();
    let vehicles = sqlx::query(
        r#"select id::text as id, designation, radio_call_sign, seats, station_id::text as station_id,
                  department_id::text as department_id, status
           from masterdata.vehicle
           where status = 'in-service' or id::text = any($1)"#,
    )
    .bind(&listed)
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default);
    let mut vehicle_dtos: Vec<Value> = vehicles
        .into_iter()
        .map(|v| {
            let designation: String = v.get("designation");
            let call: String = v.get("radio_call_sign");
            let mut label = [designation.as_str(), call.as_str()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
            if let Some(short) = v.get::<Option<String>, _>("department_id").as_deref().and_then(|d| short_of(d)) {
                label = format!("{label} ({short})");
            }
            let station_id: Option<String> = v.get("station_id");
            json!({
                "id": v.get::<String, _>("id"),
                "label": label,
                "seats": v.get::<i32, _>("seats"),
                "atStation": station_id.as_deref() == Some(terminal.station_id.as_str()),
            })
        })
        .collect();
    vehicle_dtos.sort_by(|a, b| {
        let a_at = a.get("atStation").and_then(Value::as_bool).unwrap_or(false);
        let b_at = b.get("atStation").and_then(Value::as_bool).unwrap_or(false);
        // Nest: `localeCompare('de')` on the label after atStation preference.
        b_at.cmp(&a_at).then_with(|| {
            de_collate(
                a.get("label").and_then(Value::as_str).unwrap_or(""),
                b.get("label").and_then(Value::as_str).unwrap_or(""),
            )
        })
    });

    let functions = sqlx::query(
        r#"select key, name from masterdata.catalog_entry where kind = 'function' and active = true order by key"#,
    )
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default);

    Ok(json!({
        "reportId": id.to_string(),
        "alarmKeyword": row.get::<String, _>("alarm_keyword"),
        "alarmedAt": iso(alarmed),
        "street": street_without_number(&street),
        "city": location.get("city").and_then(Value::as_str).unwrap_or(""),
        "endedAt": if end_confirmed { json!(iso(returned)) } else { Value::Null },
        "closesAt": iso(closes),
        "bookable": status == "draft" && !locked && !led,
        "booked": entries.len(),
        "entries": entries,
        "elsewhere": elsewhere,
        "vehicles": vehicle_dtos,
        "functions": functions.into_iter().map(|f| json!({ "key": f.get::<String, _>("key"), "name": f.get::<Value, _>("name") })).collect::<Vec<_>>(),
        "returnedAt": iso(returned),
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BookBody {
    department_id: String,
    person_id: Option<String>,
    vehicle_id: Option<String>,
    #[serde(default)]
    standby: bool,
    function: Option<String>,
    #[serde(default)]
    breathing_apparatus: bool,
    #[serde(default)]
    loss_of_earnings: bool,
    #[serde(default)]
    during_working_hours: bool,
    from: Option<String>,
    to: Option<String>,
}

pub async fn book(auth: &AuthState, terminal: &Terminal, report_id: &str, person_id: &str, body: Value) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let mut input: BookBody = parse_body(body)?;
    input.person_id = Some(person_id.to_string());
    let dept = require_department(pool, terminal, Some(&input.department_id), true).await?;
    operational(&dept)?;
    write_hit(auth, terminal).await?;
    let settings = module_settings(pool).await?;
    let now = Utc::now();

    let person = sqlx::query("select id::text as id, status from masterdata.person where id::text = $1 and anonymized_at is null")
        .bind(person_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| ForgaError::bad_request("incidents.unknownPerson"))?;
    if person.get::<String, _>("status") == "left"
        || forga_core::privacy::is_restricted(pool, person_id).await.unwrap_or(false)
    {
        return Err(ForgaError::bad_request("incidents.unknownPerson"));
    }
    let has_vehicle = input.vehicle_id.as_ref().map(|v| !v.is_empty()).unwrap_or(false);
    if input.standby == has_vehicle {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    if let Some(vid) = input.vehicle_id.as_deref().filter(|v| !v.is_empty()) {
        let ok: bool = sqlx::query_scalar("select exists(select 1 from masterdata.vehicle where id::text = $1 and status = 'in-service')")
            .bind(vid)
            .fetch_one(pool)
            .await?;
        if !ok {
            return Err(ForgaError::bad_request("incidents.unknownVehicle"));
        }
    }
    if let Some(func) = input.function.as_deref().filter(|f| !f.is_empty()) {
        let ok: bool = sqlx::query_scalar("select exists(select 1 from masterdata.catalog_entry where kind = 'function' and key = $1 and active)")
            .bind(func)
            .fetch_one(pool)
            .await?;
        if !ok {
            return Err(ForgaError::bad_request("info-terminal.unknownFunction"));
        }
    }
    if let (Some(from), Some(to)) = (input.from.as_deref(), input.to.as_deref()) {
        if DateTime::parse_from_rfc3339(to).ok().map(|t| t.with_timezone(&Utc))
            <= DateTime::parse_from_rfc3339(from).ok().map(|t| t.with_timezone(&Utc))
        {
            return Err(ForgaError::bad_request("info-terminal.endBeforeStart"));
        }
    }

    let mut tx = pool.begin().await?;
    let report = sqlx::query(
        r#"select id, incident_id, department_id::text as department_id, unit, status, locked, locked_by, managed_by,
                  alarmed_at, returned_at, end_confirmed
           from incidents.report where id = $1 for update"#,
    )
    .bind(Uuid::parse_str(report_id).map_err(|_| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.reportNotFound"))?)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.reportNotFound"))?;
    if report.get::<Option<String>, _>("unit").is_some() || report.get::<Option<String>, _>("department_id").as_deref() != Some(dept.id.as_str()) {
        return Err(coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.reportNotFound"));
    }
    let alarmed: DateTime<Utc> = report.get("alarmed_at");
    let returned: DateTime<Utc> = report.get("returned_at");
    let end_confirmed: bool = report.get("end_confirmed");
    let (opens, closes) = booking_window(alarmed, returned, end_confirmed, &settings);
    if !window_open(opens, closes, now) {
        return Err(ForgaError::conflict("info-terminal.windowClosed"));
    }
    assert_draft(&report, external_leading(pool).await)?;

    let incident_id: Uuid = report.get("incident_id");
    let other = sqlx::query(
        r#"select r.department_id::text as department_id, r.unit
           from incidents.report_personnel p
           join incidents.report r on r.id = p.report_id
           where p.person_id = $1 and r.incident_id = $2 and r.id <> $3
           limit 1"#,
    )
    .bind(person_id)
    .bind(incident_id)
    .bind(report.get::<Uuid, _>("id"))
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(other) = other {
        let name = if let Some(d) = other.get::<Option<String>, _>("department_id") {
            sqlx::query_scalar::<_, String>("select name from masterdata.department where id::text = $1")
                .bind(&d)
                .fetch_optional(&mut *tx)
                .await?
                .unwrap_or(d)
        } else {
            other.get::<Option<String>, _>("unit").unwrap_or_default()
        };
        return Err(ForgaError::conflict("info-terminal.personInOtherReport").with_params(json!({ "department": name })));
    }

    let existing = sqlx::query(
        r#"select id, booked_via, terminal_editable from incidents.report_personnel where report_id = $1 and person_id = $2"#,
    )
    .bind(report.get::<Uuid, _>("id"))
    .bind(person_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(ref e) = existing {
        let via: Option<String> = e.get("booked_via");
        if !(via.as_deref() == Some(BOOKED_VIA_TERMINAL) && e.get::<bool, _>("terminal_editable")) {
            return Err(ForgaError::conflict("info-terminal.entryLocked"));
        }
    }

    let vehicle = if input.standby { None } else { input.vehicle_id.clone().filter(|v| !v.is_empty()) };
    let standby_station = if input.standby { Some(terminal.station_id.clone()) } else { None };
    let breathing = vehicle.is_some() && input.breathing_apparatus;
    let report_uuid: Uuid = report.get("id");

    // Nest `own` + `effectiveTimes` / `vehicleTimes`: store own times only with a vehicle and only when they differ
    // from the inherited vehicle/report times (null in DB = inherited).
    let vehicle_times: Option<(Option<DateTime<Utc>>, Option<DateTime<Utc>>)> = if let Some(vid) = vehicle.as_deref() {
        sqlx::query(
            r#"select alarmed_at, returned_at from incidents.report_vehicle
               where report_id = $1 and vehicle_id = $2"#,
        )
        .bind(report_uuid)
        .bind(vid)
        .fetch_optional(&mut *tx)
        .await?
        .map(|r| (r.get("alarmed_at"), r.get("returned_at")))
    } else {
        None
    };
    let inherited_from = vehicle_times
        .as_ref()
        .and_then(|(a, _)| *a)
        .unwrap_or(alarmed);
    let inherited_to = vehicle_times
        .as_ref()
        .and_then(|(_, r)| *r)
        .unwrap_or(returned);
    let own = |value: Option<DateTime<Utc>>, fallback: DateTime<Utc>| -> Option<DateTime<Utc>> {
        if vehicle.is_none() {
            return None;
        }
        value.filter(|v| v.timestamp_millis() != fallback.timestamp_millis())
    };
    let from = own(parse_opt_dt(input.from.as_deref()), inherited_from);
    let to = own(parse_opt_dt(input.to.as_deref()), inherited_to);

    let before = before_first_revision(&mut tx, report_uuid).await?;
    // Nest `TerminalBookingService.book`: flush ReportPersonnelEntity (+ addCrewVehicles) → HistorySubscriber.
    let history_actor = HistoryActor::user(&terminal.user_id);
    let personnel_parent = Some(HistoryParent::new(REPORT_ENTITY, report_uuid));
    match existing {
        Some(e) => {
            let personnel_id = e.get::<Uuid, _>("id");
            let fields_before =
                history::load_fields(&mut *tx, PERSONNEL_ENTITY, personnel_id, CHILD_RENAMES, &[])
                    .await?
                    .unwrap_or_default();
            sqlx::query(
                r#"update incidents.report_personnel set
                     vehicle_id = $2, standby_station_id = $3, function = $4, breathing_apparatus = $5,
                     "from" = $6, "to" = $7, loss_of_earnings = $8, during_working_hours = $9,
                     booked_via = $10, booked_at = date_trunc('milliseconds', now()), terminal_id = $11, terminal_editable = true,
                     breathing_minutes = case when $5 then breathing_minutes else null end,
                     chemical_suit = case when $5 then chemical_suit else false end,
                     breathing_device = case when $5 then breathing_device else null end
                   where id = $1"#,
            )
            .bind(personnel_id)
            .bind(&vehicle)
            .bind(&standby_station)
            .bind(&input.function)
            .bind(breathing)
            .bind(from)
            .bind(to)
            .bind(input.loss_of_earnings)
            .bind(input.during_working_hours)
            .bind(BOOKED_VIA_TERMINAL)
            .bind(terminal.id.to_string())
            .execute(&mut *tx)
            .await?;
            history::record_updated(
                &mut *tx,
                &history_actor,
                PERSONNEL_ENTITY,
                personnel_id,
                personnel_parent.clone(),
                &fields_before,
                CHILD_RENAMES,
            )
            .await?;
        }
        None => {
            let personnel_id = Uuid::now_v7();
            sqlx::query(
                r#"insert into incidents.report_personnel
                   (id, report_id, person_id, vehicle_id, standby_station_id, function, breathing_apparatus,
                    "from", "to", loss_of_earnings, during_working_hours, allowances, injured, killed,
                    booked_via, booked_at, terminal_id, terminal_editable, chemical_suit)
                   values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, '[]'::jsonb, false, false,
                           $12, date_trunc('milliseconds', now()), $13, true, false)"#,
            )
            .bind(personnel_id)
            .bind(report_uuid)
            .bind(person_id)
            .bind(&vehicle)
            .bind(&standby_station)
            .bind(&input.function)
            .bind(breathing)
            .bind(from)
            .bind(to)
            .bind(input.loss_of_earnings)
            .bind(input.during_working_hours)
            .bind(BOOKED_VIA_TERMINAL)
            .bind(terminal.id.to_string())
            .execute(&mut *tx)
            .await?;
            history::record_created(
                &mut *tx,
                &history_actor,
                PERSONNEL_ENTITY,
                personnel_id,
                personnel_parent.clone(),
                CHILD_RENAMES,
            )
            .await?;
        }
    }

    if let Some(vid) = vehicle.as_deref() {
        let exists: bool = sqlx::query_scalar(
            "select exists(select 1 from incidents.report_vehicle where report_id = $1 and vehicle_id = $2)",
        )
        .bind(report_uuid)
        .bind(vid)
        .fetch_one(&mut *tx)
        .await?;
        if !exists {
            // Nest `addCrewVehicles` → create ReportVehicleEntity → HistorySubscriber.
            let vehicle_row_id = Uuid::now_v7();
            sqlx::query(
                r#"insert into incidents.report_vehicle (id, report_id, vehicle_id, alarmed_at, departed_at, returned_at, kilometres)
                   values ($1, $2, $3, null, null, null, null)"#,
            )
            .bind(vehicle_row_id)
            .bind(report_uuid)
            .bind(vid)
            .execute(&mut *tx)
            .await?;
            history::record_created_skipping(
                &mut *tx,
                &history_actor,
                VEHICLE_ENTITY,
                vehicle_row_id,
                personnel_parent,
                &[],
                &[],
            )
            .await?;
        }
    }

    let actor = actor_name(pool, terminal).await?;
    record_terminal_revision(&mut tx, report_uuid, &terminal.user_id, &actor, before).await?;
    if report.get::<Option<String>, _>("managed_by").is_some() {
        sqlx::query("update incidents.report set managed_by = null where id = $1")
            .bind(report_uuid)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    let detail = load_open_report(pool, terminal, report_id, &dept.id, &settings, now).await?;
    detail
        .get("entries")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().find(|e| e.get("personId").and_then(Value::as_str) == Some(person_id)))
        .cloned()
        .ok_or_else(|| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.entryNotFound"))
}

fn parse_opt_dt(s: Option<&str>) -> Option<DateTime<Utc>> {
    s.and_then(|s| DateTime::parse_from_rfc3339(s).ok().map(|t| t.with_timezone(&Utc)))
}

fn assert_draft(report: &sqlx::postgres::PgRow, leading: bool) -> ApiResult<()> {
    let managed: Option<String> = report.get("managed_by");
    if leading && managed.as_deref() == Some("mp-feuer") {
        return Err(ForgaError::conflict("incidents.ledByMpFeuer"));
    }
    let status: String = report.get("status");
    if status.starts_with("released") {
        return Err(coded(axum::http::StatusCode::FORBIDDEN, "incidents.reportReleased"));
    }
    if report.get::<bool, _>("locked") {
        // Nest `TerminalBookingService.assertDraft`: `lockedBy` from the report (UI shows who locked it).
        let locked_by: Option<String> = report.get("locked_by");
        return Err(coded(axum::http::StatusCode::FORBIDDEN, "incidents.reportLocked")
            .with_params(json!({ "lockedBy": locked_by.unwrap_or_default() })));
    }
    if status != "draft" {
        return Err(coded(axum::http::StatusCode::FORBIDDEN, "incidents.notDraft").with_params(json!({ "status": status })));
    }
    Ok(())
}

/// Nest `beforeFirstRevision`: full `reportToInput` when the report has no version yet.
async fn before_first_revision(conn: &mut sqlx::PgConnection, report_id: Uuid) -> ApiResult<Option<Value>> {
    let count: i64 = sqlx::query_scalar("select count(*) from incidents.report_revision where report_id = $1")
        .bind(report_id)
        .fetch_one(&mut *conn)
        .await?;
    if count > 0 {
        return Ok(None);
    }
    Ok(Some(forga_module_incidents::report_to_input(conn, report_id).await?))
}

/// Nest terminal `revision`: every booking is a full `reportToInput` snapshot (plus optional pre-first).
async fn record_terminal_revision(
    conn: &mut sqlx::PgConnection,
    report_id: Uuid,
    user_id: &str,
    user_name: &str,
    before: Option<Value>,
) -> ApiResult<()> {
    let now = Utc::now();
    if let Some(before) = before {
        sqlx::query(
            r#"insert into incidents.report_revision (id, report_id, content, user_id, user_name, saved_at)
               values ($1, $2, $3, null, '', $4)"#,
        )
        .bind(Uuid::now_v7())
        .bind(report_id)
        .bind(&before)
        .bind(now - Duration::milliseconds(1))
        .execute(&mut *conn)
        .await?;
    }
    let after = forga_module_incidents::report_to_input(conn, report_id).await?;
    sqlx::query(
        r#"insert into incidents.report_revision (id, report_id, content, user_id, user_name, saved_at)
           values ($1, $2, $3, $4, $5, $6)"#,
    )
    .bind(Uuid::now_v7())
    .bind(report_id)
    .bind(&after)
    .bind(user_id)
    .bind(user_name)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    let old: Vec<Uuid> = sqlx::query_scalar(
        r#"select id from incidents.report_revision where report_id = $1 order by saved_at desc offset $2"#,
    )
    .bind(report_id)
    .bind(MAX_REVISIONS)
    .fetch_all(&mut *conn)
    .await?;
    if !old.is_empty() {
        sqlx::query("delete from incidents.report_revision where id = any($1)")
            .bind(&old)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

pub async fn cancel(auth: &AuthState, terminal: &Terminal, department_id: Option<&str>, report_id: &str, person_id: &str) -> ApiResult<()> {
    let pool = &auth.db.pool;
    let dept = require_department(pool, terminal, department_id, true).await?;
    operational(&dept)?;
    write_hit(auth, terminal).await?;
    let settings = module_settings(pool).await?;
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    let report = sqlx::query(
        r#"select id, department_id::text as department_id, unit, status, locked, locked_by, managed_by,
                  alarmed_at, returned_at, end_confirmed
           from incidents.report where id = $1 for update"#,
    )
    .bind(Uuid::parse_str(report_id).map_err(|_| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.reportNotFound"))?)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.reportNotFound"))?;
    if report.get::<Option<String>, _>("unit").is_some() || report.get::<Option<String>, _>("department_id").as_deref() != Some(dept.id.as_str()) {
        return Err(coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.reportNotFound"));
    }
    let alarmed: DateTime<Utc> = report.get("alarmed_at");
    let returned: DateTime<Utc> = report.get("returned_at");
    let (opens, closes) = booking_window(alarmed, returned, report.get("end_confirmed"), &settings);
    if !window_open(opens, closes, now) {
        return Err(ForgaError::conflict("info-terminal.windowClosed"));
    }
    assert_draft(&report, external_leading(pool).await)?;
    let existing = sqlx::query(
        r#"select id, booked_via, terminal_editable from incidents.report_personnel where report_id = $1 and person_id = $2"#,
    )
    .bind(report.get::<Uuid, _>("id"))
    .bind(person_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.entryNotFound"))?;
    let via: Option<String> = existing.get("booked_via");
    if !(via.as_deref() == Some(BOOKED_VIA_TERMINAL) && existing.get::<bool, _>("terminal_editable")) {
        return Err(ForgaError::conflict("info-terminal.entryLocked"));
    }
    let report_uuid: Uuid = report.get("id");
    let before = before_first_revision(&mut tx, report_uuid).await?;
    let personnel_id = existing.get::<Uuid, _>("id");
    // Nest `TerminalBookingService.cancel`: remove ReportPersonnelEntity → HistorySubscriber deleted.
    history::record_deleted(
        &mut *tx,
        &HistoryActor::user(&terminal.user_id),
        PERSONNEL_ENTITY,
        personnel_id,
        Some(HistoryParent::new(REPORT_ENTITY, report_uuid)),
    )
    .await?;
    sqlx::query("delete from incidents.report_personnel where id = $1")
        .bind(personnel_id)
        .execute(&mut *tx)
        .await?;
    let actor = actor_name(pool, terminal).await?;
    record_terminal_revision(&mut tx, report_uuid, &terminal.user_id, &actor, before).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn keywords(auth: &AuthState, terminal: &Terminal) -> ApiResult<Value> {
    if !terminal.allow_new_incident {
        return Err(coded(axum::http::StatusCode::FORBIDDEN, "info-terminal.newIncidentNotAllowed"));
    }
    let rows = sqlx::query("select key, name from incidents.alarm_keyword where active = true order by key")
        .fetch_all(&auth.db.pool)
        .await?;
    Ok(json!(rows
        .into_iter()
        .map(|r| json!({ "key": r.get::<String, _>("key"), "name": r.get::<Value, _>("name") }))
        .collect::<Vec<_>>()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IncidentBody {
    department_id: String,
    alarm_keyword: String,
    alarmed_at: String,
    dispatch_number: Option<String>,
    #[serde(default)]
    street: String,
    #[serde(default)]
    city: String,
    join_incident_id: Option<String>,
}

async fn assert_new_incident(auth: &AuthState, terminal: &Terminal, input: &IncidentBody) -> ApiResult<Dept> {
    if !terminal.allow_new_incident {
        return Err(coded(axum::http::StatusCode::FORBIDDEN, "info-terminal.newIncidentNotAllowed"));
    }
    let dept = require_department(&auth.db.pool, terminal, Some(&input.department_id), true).await?;
    operational(&dept)?;
    let settings = module_settings(&auth.db.pool).await?;
    let alarm = DateTime::parse_from_rfc3339(&input.alarmed_at)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| ForgaError::bad_request("validation.failed"))?;
    let now = Utc::now();
    if alarm > now + Duration::milliseconds(FUTURE_TOLERANCE_MS) {
        return Err(ForgaError::bad_request("info-terminal.alarmInFuture"));
    }
    if alarm < now - Duration::hours(settings.max_alarm_age_hours) {
        return Err(ForgaError::bad_request("info-terminal.alarmTooOld").with_params(json!({ "hours": settings.max_alarm_age_hours })));
    }
    Ok(dept)
}

pub async fn matches(auth: &AuthState, terminal: &Terminal, body: Value) -> ApiResult<Value> {
    let input: IncidentBody = parse_body(body)?;
    let dept = assert_new_incident(auth, terminal, &input).await?;
    let pool = &auth.db.pool;
    let alarmed = DateTime::parse_from_rfc3339(&input.alarmed_at)
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());
    let number = normalize(input.dispatch_number.as_deref());
    let street = normalize(Some(input.street.trim()));
    let city = normalize(Some(input.city.trim()));
    let nearby = sqlx::query(
        r#"select i.id, i.alarm_keyword, i.alarmed_at, i.location, i.dispatch_number
           from incidents.incident i
           where i.alarmed_at between $1 and $2
           order by i.alarmed_at desc
           limit 200"#,
    )
    .bind(alarmed - Duration::milliseconds(MATCH_WINDOW_MS))
    .bind(alarmed + Duration::milliseconds(MATCH_WINDOW_MS))
    .fetch_all(pool)
    .await?;
    let mut found: std::collections::BTreeMap<Uuid, sqlx::postgres::PgRow> = std::collections::BTreeMap::new();
    if !number.is_empty() {
        let same = sqlx::query(
            r#"select i.id, i.alarm_keyword, i.alarmed_at, i.location, i.dispatch_number
               from incidents.incident i"#,
        )
        .fetch_all(pool)
        .await?;
        for r in same {
            if normalize(Some(&r.get::<String, _>("dispatch_number"))) == number {
                found.insert(r.get("id"), r);
            }
        }
    }
    for r in nearby {
        let loc: Value = r.get("location");
        let other_street = normalize(loc.get("street").and_then(Value::as_str));
        let other_city = normalize(loc.get("city").and_then(Value::as_str));
        let same_place = if !street.is_empty() && !other_street.is_empty() {
            street == other_street && (city.is_empty() || other_city.is_empty() || city == other_city)
        } else {
            !city.is_empty() && city == other_city
        };
        if r.get::<String, _>("alarm_keyword") == input.alarm_keyword || same_place {
            found.insert(r.get("id"), r);
        }
    }
    let mut items: Vec<_> = found.into_values().collect();
    items.sort_by(|a, b| {
        b.get::<DateTime<Utc>, _>("alarmed_at")
            .cmp(&a.get::<DateTime<Utc>, _>("alarmed_at"))
    });
    items.truncate(10);
    let mut out = Vec::new();
    for r in items {
        let id: Uuid = r.get("id");
        let depts: Vec<String> = sqlx::query_scalar(
            "select department_id::text from incidents.report where incident_id = $1 and department_id is not null",
        )
        .bind(id)
        .fetch_all(pool)
        .await?;
        let shorts: Vec<String> = sqlx::query_scalar(
            "select short_name from masterdata.department where id::text = any($1) order by short_name",
        )
        .bind(&depts)
        .fetch_all(pool)
        .await?;
        let loc: Value = r.get("location");
        let street_full = [loc.get("street").and_then(Value::as_str).unwrap_or(""), loc.get("houseNumber").and_then(Value::as_str).unwrap_or("")]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        out.push(json!({
            "incidentId": id.to_string(),
            "alarmKeyword": r.get::<String, _>("alarm_keyword"),
            "alarmedAt": iso(r.get("alarmed_at")),
            "street": street_without_number(&street_full),
            "city": loc.get("city").and_then(Value::as_str).unwrap_or(""),
            "departments": shorts,
            "ownReport": depts.iter().any(|d| d == &dept.id),
        }));
    }
    Ok(json!(out))
}

pub async fn create_incident(auth: &AuthState, terminal: &Terminal, body: Value) -> ApiResult<Value> {
    let input: IncidentBody = parse_body(body)?;
    let dept = assert_new_incident(auth, terminal, &input).await?;
    write_hit(auth, terminal).await?;
    let pool = &auth.db.pool;
    let alarmed = DateTime::parse_from_rfc3339(&input.alarmed_at)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| ForgaError::bad_request("validation.failed"))?;
    let actor = HistoryActor::user(&terminal.user_id);

    if let Some(join) = input.join_incident_id.as_deref().filter(|s| !s.is_empty()) {
        let incident_id = Uuid::parse_str(join).map_err(|_| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.incidentNotFound"))?;
        let exists: bool = sqlx::query_scalar("select exists(select 1 from incidents.incident where id = $1)")
            .bind(incident_id)
            .fetch_one(pool)
            .await?;
        if !exists {
            return Err(coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.incidentNotFound"));
        }
        if let Some(existing) = sqlx::query(
            r#"select id, managed_by from incidents.report where incident_id = $1 and department_id::text = $2"#,
        )
        .bind(incident_id)
        .bind(&dept.id)
        .fetch_optional(pool)
        .await?
        {
            let managed: Option<String> = existing.get("managed_by");
            if external_leading(pool).await && managed.as_deref() == Some("mp-feuer") {
                return Err(ForgaError::conflict("incidents.ledByMpFeuer"));
            }
            return Ok(json!({ "reportId": existing.get::<Uuid, _>("id").to_string() }));
        }
        let mut tx = pool.begin().await?;
        let report_id = create_department_report(&mut tx, &actor, incident_id, alarmed, &dept.id).await?;
        tx.commit().await?;
        let _ = sqlx::query(
            r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
               values ($1, now(), $2, null, 'info-terminal.incident-created', $3)"#,
        )
        .bind(Uuid::now_v7())
        .bind(&terminal.user_id)
        .bind(json!({ "terminalId": terminal.id.to_string(), "incidentId": incident_id.to_string(), "reportId": report_id.to_string(), "departmentId": dept.id, "joined": true }))
        .execute(pool)
        .await;
        return Ok(json!({ "reportId": report_id.to_string() }));
    }

    let keyword_ok: bool = sqlx::query_scalar("select exists(select 1 from incidents.alarm_keyword where key = $1 and active)")
        .bind(&input.alarm_keyword)
        .fetch_one(pool)
        .await?;
    if !keyword_ok {
        return Err(ForgaError::bad_request("incidents.unknownKeyword"));
    }
    let dispatch = input
        .dispatch_number
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut tx = pool.begin().await?;
    let dispatch_number = match &dispatch {
        Some(n) => {
            let taken: bool = sqlx::query_scalar("select exists(select 1 from incidents.incident where dispatch_number = $1)")
                .bind(n)
                .fetch_one(&mut *tx)
                .await?;
            if taken {
                return Err(ForgaError::conflict("incidents.dispatchNumberTaken"));
            }
            n.clone()
        }
        None => {
            let year = berlin_date(alarmed)[..4].to_string();
            let prefix = format!("INT-{year}-");
            let used: Vec<String> = sqlx::query_scalar("select dispatch_number from incidents.incident where dispatch_number like $1")
                .bind(format!("{prefix}%"))
                .fetch_all(&mut *tx)
                .await?;
            let highest = used
                .iter()
                .filter_map(|n| n.strip_prefix(&prefix)?.parse::<u32>().ok())
                .max()
                .unwrap_or(0);
            format!("{prefix}{:04}", highest + 1)
        }
    };
    let incident_id = Uuid::now_v7();
    // Nest `IncidentInput` / `Location`: addition + coordinates, not floor/remark.
    let location = json!({
        "street": input.street.trim(),
        "houseNumber": "",
        "postalCode": "",
        "city": input.city.trim(),
        "district": "",
        "object": "",
        "addition": "",
        "latitude": null,
        "longitude": null,
    });
    sqlx::query(
        r#"insert into incidents.incident
           (id, dispatch_number, internal_number, alarm_keyword, alarm_message, alarmed_at, location, created_via,
            chargeable, chargeable_reason, notes, retention_special, version)
           values ($1, $2, $3, $4, '', $5, $6, 'terminal', false, '', '', false, 1)"#,
    )
    .bind(incident_id)
    .bind(&dispatch_number)
    .bind(dispatch.is_none())
    .bind(&input.alarm_keyword)
    .bind(alarmed)
    .bind(&location)
    .execute(&mut *tx)
    .await?;
    forga_core::history::record_created_skipping(
        &mut *tx,
        &actor,
        "incidents.incident",
        incident_id,
        None,
        &[],
        &[],
    )
    .await?;
    // Nest `createIncident` + `createReport` then one flush — keep incident and department report atomic.
    let report_id = create_department_report(&mut tx, &actor, incident_id, alarmed, &dept.id).await?;
    tx.commit().await?;
    forga_module_incidents::events::publish_created(auth, incident_id, "terminal", &[], None).await;
    let _ = sqlx::query(
        r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
           values ($1, now(), $2, null, 'info-terminal.incident-created', $3)"#,
    )
    .bind(Uuid::now_v7())
    .bind(&terminal.user_id)
    .bind(json!({ "terminalId": terminal.id.to_string(), "incidentId": incident_id.to_string(), "reportId": report_id.to_string(), "departmentId": dept.id, "joined": false }))
    .execute(pool)
    .await;
    Ok(json!({ "reportId": report_id.to_string() }))
}

/// Nest `ReportsService.createReport` for a department: first department report is primary; while a unit report is
/// still primary it takes over (`setPrimary(…, true)`), including when joining an existing EvD/unit incident.
/// Runs inside the caller's transaction (Nest: one flush with the incident on create).
async fn create_department_report(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    incident_id: Uuid,
    alarmed: DateTime<Utc>,
    department_id: &str,
) -> ApiResult<Uuid> {
    let year = berlin_date(alarmed)[..4].to_string();
    let prefix = format!("{year}-");
    let numbers: Vec<String> = sqlx::query_scalar("select number from incidents.report where department_id::text = $1 and number like $2")
        .bind(department_id)
        .bind(format!("{prefix}%"))
        .fetch_all(&mut *conn)
        .await?;
    let highest = numbers
        .iter()
        .filter_map(|n| n.strip_prefix(&prefix)?.parse::<u32>().ok())
        .max()
        .unwrap_or(0);
    let number = format!("{prefix}{:03}", highest + 1);
    let primary = sqlx::query(r#"select id, unit from incidents.report where incident_id = $1 and "primary""#)
        .bind(incident_id)
        .fetch_optional(&mut *conn)
        .await?;
    let primary_is_unit = primary
        .as_ref()
        .is_some_and(|r| r.get::<Option<String>, _>("unit").is_some());
    let makes_primary = primary.is_none();
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into incidents.report
           (id, incident_id, department_id, unit, number, "primary", status, locked, author_person_id, alarmed_at,
            returned_at, end_confirmed, weather, acknowledgements, version)
           values ($1, $2, $3, null, $4, $5, 'draft', false, null, $6, $7, false,
                   '{"influence": false, "conditions": []}'::jsonb, '[]'::jsonb, 1)"#,
    )
    .bind(id)
    .bind(incident_id)
    .bind(Uuid::parse_str(department_id).ok())
    .bind(&number)
    .bind(makes_primary)
    .bind(alarmed)
    .bind(alarmed + Duration::hours(1))
    .execute(&mut *conn)
    .await?;
    forga_core::history::record_created_skipping(&mut *conn, actor, "incidents.report", id, None, &[], &[]).await?;
    if primary_is_unit {
        // Unique index: demote the unit primary first, then promote the department report (Nest force=true).
        if let Some(current) = &primary {
            let current_id: Uuid = current.get("id");
            let before = forga_core::history::load_fields(&mut *conn, "incidents.report", current_id, &[], &[])
                .await?
                .unwrap_or_default();
            sqlx::query(r#"update incidents.report set "primary" = false where id = $1"#)
                .bind(current_id)
                .execute(&mut *conn)
                .await?;
            if forga_core::history::record_updated(&mut *conn, actor, "incidents.report", current_id, None, &before, &[]).await? {
                forga_core::history::bump_version(&mut *conn, "incidents.report", current_id).await?;
            }
        }
        let before = forga_core::history::load_fields(&mut *conn, "incidents.report", id, &[], &[])
            .await?
            .unwrap_or_default();
        sqlx::query(r#"update incidents.report set "primary" = true where id = $1"#)
            .bind(id)
            .execute(&mut *conn)
            .await?;
        if forga_core::history::record_updated(&mut *conn, actor, "incidents.report", id, None, &before, &[]).await? {
            forga_core::history::bump_version(&mut *conn, "incidents.report", id).await?;
        }
    }
    Ok(id)
}

// ----- training -----

pub async fn session_detail(auth: &AuthState, terminal: &Terminal, department_id: Option<&str>, session_id: &str) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let dept = require_department(pool, terminal, department_id, true).await?;
    if !training_enabled(auth, terminal).await {
        return Err(coded(axum::http::StatusCode::FORBIDDEN, "info-terminal.trainingNotAllowed"));
    }
    let settings = module_settings(pool).await?;
    let before = training_before_minutes(pool).await?;
    let now = Utc::now();
    let (summary, attendance) = open_session(pool, terminal, &dept, &settings, before, session_id, now).await?;
    let (_, station_name, _) = station(pool, terminal).await?;
    let mut dto = summary;
    if let Some(obj) = dto.as_object_mut() {
        let sid = obj.get("stationId").and_then(Value::as_str);
        obj.insert(
            "stationName".into(),
            if sid == Some(terminal.station_id.as_str()) {
                json!(station_name)
            } else {
                Value::Null
            },
        );
        obj.remove("stationId");
        obj.remove("departmentIds");
        obj.insert("attendance".into(), json!(attendance));
        obj.insert("breathingApparatus".into(), json!(dept.dept_type == "operational"));
    }
    Ok(dto)
}

async fn open_session(
    pool: &PgPool,
    terminal: &Terminal,
    dept: &Dept,
    settings: &ModuleSettings,
    before: i64,
    session_id: &str,
    now: DateTime<Utc>,
) -> ApiResult<(Value, Vec<Value>)> {
    let id = Uuid::parse_str(session_id).ok().filter(|_| session_id.len() == 36).ok_or_else(|| {
        coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.sessionNotFound")
    })?;
    let row = sqlx::query(
        r#"select id, title, starts_at, ends_at, station_id, department_ids, status from training.session where id = $1"#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.sessionNotFound"))?;
    let department_ids: Vec<String> = row.get("department_ids");
    let station_id: Option<String> = row.get("station_id");
    if !department_ids.contains(&dept.id) || station_id.as_ref().is_some_and(|s| s != &terminal.station_id) {
        return Err(coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.sessionNotFound"));
    }
    if row.get::<String, _>("status") == "closed" {
        return Err(ForgaError::conflict("training.closed"));
    }
    let starts: DateTime<Utc> = row.get("starts_at");
    let ends: DateTime<Utc> = row.get("ends_at");
    let opens = starts - Duration::minutes(before);
    let closes = ends + Duration::minutes(settings.after_end_minutes);
    if now < opens || now > closes {
        return Err(ForgaError::conflict("info-terminal.windowClosed"));
    }
    let present: i32 = sqlx::query_scalar(
        "select count(*)::int from training.attendance where session_id = $1 and status = 'present'",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    let summary = json!({
        "sessionId": id.to_string(),
        "title": row.get::<String, _>("title"),
        "startsAt": iso(starts),
        "endsAt": iso(ends),
        "stationId": station_id,
        "departmentIds": department_ids,
        "opensAt": iso(opens),
        "closesAt": iso(closes),
        "present": present,
    });
    let not_restricted = forga_core::privacy::not_restricted_sql(pool, "a.person_id").await;
    let att = sqlx::query(&format!(
        r#"select a.person_id, a.role, a.breathing_apparatus, a."from", a."to", a.checked_in_via, a.confirmed,
                  p.first_name, p.last_name
           from training.attendance a
           join masterdata.person p on p.id::text = a.person_id
           where a.session_id = $1 and a.status = 'present'
             {not_restricted}
           order by p.last_name, p.first_name"#,
    ))
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default);
    let attendance = att
        .into_iter()
        .map(|a| {
            let via: Option<String> = a.get("checked_in_via");
            let editable = via.as_deref() == Some(CHECKED_IN_VIA_TERMINAL) && !a.get::<bool, _>("confirmed");
            json!({
                "personId": a.get::<String, _>("person_id"),
                "firstName": a.get::<String, _>("first_name"),
                "lastName": a.get::<String, _>("last_name"),
                "role": a.get::<Option<String>, _>("role"),
                "breathingApparatus": a.get::<bool, _>("breathing_apparatus"),
                "from": iso_opt(a.get("from")),
                "to": iso_opt(a.get("to")),
                "editable": editable,
            })
        })
        .collect();
    Ok((summary, attendance))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckInBody {
    department_id: String,
    person_id: Option<String>,
    #[serde(default)]
    breathing_apparatus: bool,
    role: Option<String>,
    from: Option<String>,
    to: Option<String>,
}

pub async fn check_in(auth: &AuthState, terminal: &Terminal, session_id: &str, person_id: &str, body: Value) -> ApiResult<()> {
    let mut input: CheckInBody = parse_body(body)?;
    input.person_id = Some(person_id.to_string());
    let pool = &auth.db.pool;
    let dept = require_department(pool, terminal, Some(&input.department_id), true).await?;
    if !training_enabled(auth, terminal).await {
        return Err(coded(axum::http::StatusCode::FORBIDDEN, "info-terminal.trainingNotAllowed"));
    }
    write_hit(auth, terminal).await?;
    let settings = module_settings(pool).await?;
    let before = training_before_minutes(pool).await?;
    let now = Utc::now();

    let person = sqlx::query("select status from masterdata.person where id::text = $1 and anonymized_at is null")
        .bind(person_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| ForgaError::bad_request("training.unknownPerson").with_params(json!({ "personId": person_id })))?;
    if person.get::<String, _>("status") == "left"
        || forga_core::privacy::is_restricted(pool, person_id).await.unwrap_or(false)
    {
        return Err(ForgaError::bad_request("training.unknownPerson").with_params(json!({ "personId": person_id })));
    }

    let mut tx = pool.begin().await?;
    let row = sqlx::query(
        r#"select id, starts_at, ends_at, station_id, department_ids, status from training.session where id = $1 for update"#,
    )
    .bind(Uuid::parse_str(session_id).map_err(|_| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.sessionNotFound"))?)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.sessionNotFound"))?;
    let department_ids: Vec<String> = row.get("department_ids");
    let station_id: Option<String> = row.get("station_id");
    if !department_ids.contains(&dept.id) || station_id.as_ref().is_some_and(|s| s != &terminal.station_id) {
        return Err(coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.sessionNotFound"));
    }
    if row.get::<String, _>("status") == "closed" {
        return Err(ForgaError::conflict("training.closed"));
    }
    let starts: DateTime<Utc> = row.get("starts_at");
    let ends: DateTime<Utc> = row.get("ends_at");
    let opens = starts - Duration::minutes(before);
    let closes = ends + Duration::minutes(settings.after_end_minutes);
    if now < opens || now > closes {
        return Err(ForgaError::conflict("info-terminal.windowClosed"));
    }
    let from = parse_opt_dt(input.from.as_deref()).unwrap_or(starts);
    let to = parse_opt_dt(input.to.as_deref()).unwrap_or(ends);
    if to <= from {
        return Err(ForgaError::bad_request("info-terminal.endBeforeStart"));
    }
    let tolerance = Duration::minutes(ATTENDANCE_TOLERANCE_MINUTES);
    if from < starts - tolerance || to > ends + tolerance {
        return Err(ForgaError::bad_request("training.attendanceOutsideSession").with_params(json!({ "personId": person_id })));
    }
    let session_id = row.get::<Uuid, _>("id");
    let actor = HistoryActor::user(&terminal.user_id);
    let session_before = forga_core::history::load_fields(&mut *tx, "training.session", session_id, &[], &["checkInSecret"])
        .await?
        .unwrap_or_default();
    let existing = sqlx::query(
        r#"select id, status, checked_in_via, confirmed, note from training.attendance where session_id = $1 and person_id = $2"#,
    )
    .bind(session_id)
    .bind(person_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(ref e) = existing {
        if e.get::<String, _>("status") == "present" {
            let via: Option<String> = e.get("checked_in_via");
            if !(via.as_deref() == Some(CHECKED_IN_VIA_TERMINAL) && !e.get::<bool, _>("confirmed")) {
                return Err(ForgaError::conflict("info-terminal.entryLocked"));
            }
        }
    }
    let breathing = dept.dept_type == "operational" && input.breathing_apparatus;
    let role = input.role.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let store_from = if input.from.is_some() { Some(from) } else { None };
    let store_to = if input.to.is_some() { Some(to) } else { None };
    let attendance_parent = Some(forga_core::history::HistoryParent::new("training.session", session_id));
    const ATTENDANCE_RENAMES: &[(&str, &str)] = &[("sessionId", "session")];
    match existing {
        Some(e) => {
            let attendance_id: Uuid = e.get("id");
            let before = forga_core::history::load_fields(
                &mut *tx,
                "training.attendance",
                attendance_id,
                ATTENDANCE_RENAMES,
                &[],
            )
            .await?
            .unwrap_or_default();
            sqlx::query(
                r#"update training.attendance set status = 'present', role = $2, breathing_apparatus = $3,
                     "from" = $4, "to" = $5, checked_in_at = $6, checked_in_via = $7, confirmed = false
                   where id = $1"#,
            )
            .bind(attendance_id)
            .bind(role)
            .bind(breathing)
            .bind(store_from)
            .bind(store_to)
            .bind(now)
            .bind(CHECKED_IN_VIA_TERMINAL)
            .execute(&mut *tx)
            .await?;
            let _ = forga_core::history::record_updated(
                &mut *tx,
                &actor,
                "training.attendance",
                attendance_id,
                attendance_parent.clone(),
                &before,
                ATTENDANCE_RENAMES,
            )
            .await?;
        }
        None => {
            let attendance_id = Uuid::now_v7();
            sqlx::query(
                r#"insert into training.attendance
                   (id, session_id, person_id, status, "from", "to", role, breathing_apparatus, injured,
                    checked_in_at, checked_in_via, confirmed)
                   values ($1, $2, $3, 'present', $4, $5, $6, $7, false, $8, $9, false)"#,
            )
            .bind(attendance_id)
            .bind(session_id)
            .bind(person_id)
            .bind(store_from)
            .bind(store_to)
            .bind(role)
            .bind(breathing)
            .bind(now)
            .bind(CHECKED_IN_VIA_TERMINAL)
            .execute(&mut *tx)
            .await?;
            forga_core::history::record_created_skipping(
                &mut *tx,
                &actor,
                "training.attendance",
                attendance_id,
                attendance_parent,
                ATTENDANCE_RENAMES,
                &["excuseReason"],
            )
            .await?;
        }
    }
    if row.get::<String, _>("status") == "planned" {
        sqlx::query("update training.session set status = 'held' where id = $1")
            .bind(session_id)
            .execute(&mut *tx)
            .await?;
        if forga_core::history::record_updated(
            &mut *tx,
            &actor,
            "training.session",
            session_id,
            None,
            &session_before,
            &[],
        )
        .await?
        {
            forga_core::history::bump_version(&mut *tx, "training.session", session_id).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

pub async fn cancel_check_in(
    auth: &AuthState,
    terminal: &Terminal,
    department_id: Option<&str>,
    session_id: &str,
    person_id: &str,
) -> ApiResult<()> {
    let pool = &auth.db.pool;
    let dept = require_department(pool, terminal, department_id, true).await?;
    if !training_enabled(auth, terminal).await {
        return Err(coded(axum::http::StatusCode::FORBIDDEN, "info-terminal.trainingNotAllowed"));
    }
    write_hit(auth, terminal).await?;
    let settings = module_settings(pool).await?;
    let before = training_before_minutes(pool).await?;
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    let row = sqlx::query(
        r#"select id, starts_at, ends_at, station_id, department_ids, status from training.session where id = $1 for update"#,
    )
    .bind(Uuid::parse_str(session_id).map_err(|_| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.sessionNotFound"))?)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.sessionNotFound"))?;
    let department_ids: Vec<String> = row.get("department_ids");
    let station_id: Option<String> = row.get("station_id");
    if !department_ids.contains(&dept.id) || station_id.as_ref().is_some_and(|s| s != &terminal.station_id) {
        return Err(coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.sessionNotFound"));
    }
    if row.get::<String, _>("status") == "closed" {
        return Err(ForgaError::conflict("training.closed"));
    }
    let starts: DateTime<Utc> = row.get("starts_at");
    let ends: DateTime<Utc> = row.get("ends_at");
    let opens = starts - Duration::minutes(before);
    let closes = ends + Duration::minutes(settings.after_end_minutes);
    if now < opens || now > closes {
        return Err(ForgaError::conflict("info-terminal.windowClosed"));
    }
    let session_id = row.get::<Uuid, _>("id");
    let actor = HistoryActor::user(&terminal.user_id);
    let session_before = forga_core::history::load_fields(&mut *tx, "training.session", session_id, &[], &["checkInSecret"])
        .await?
        .unwrap_or_default();
    let att = sqlx::query(
        r#"select id, checked_in_via, confirmed, note from training.attendance where session_id = $1 and person_id = $2"#,
    )
    .bind(session_id)
    .bind(person_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.entryNotFound"))?;
    let via: Option<String> = att.get("checked_in_via");
    if !(via.as_deref() == Some(CHECKED_IN_VIA_TERMINAL) && !att.get::<bool, _>("confirmed")) {
        return Err(ForgaError::conflict("info-terminal.entryLocked"));
    }
    let attendance_id: Uuid = att.get("id");
    let attendance_parent = Some(forga_core::history::HistoryParent::new("training.session", session_id));
    const ATTENDANCE_RENAMES: &[(&str, &str)] = &[("sessionId", "session")];
    let note: Option<String> = att.get("note");
    if note.as_deref().map(|s| !s.is_empty()).unwrap_or(false) {
        let before = forga_core::history::load_fields(
            &mut *tx,
            "training.attendance",
            attendance_id,
            ATTENDANCE_RENAMES,
            &[],
        )
        .await?
        .unwrap_or_default();
        sqlx::query(
            r#"update training.attendance set status = 'excused', checked_in_at = null, checked_in_via = null,
                 confirmed = true, role = null, breathing_apparatus = false, "from" = null, "to" = null
               where id = $1"#,
        )
        .bind(attendance_id)
        .execute(&mut *tx)
        .await?;
        let _ = forga_core::history::record_updated(
            &mut *tx,
            &actor,
            "training.attendance",
            attendance_id,
            attendance_parent,
            &before,
            ATTENDANCE_RENAMES,
        )
        .await?;
    } else {
        forga_core::history::record_deleted(
            &mut *tx,
            &actor,
            "training.attendance",
            attendance_id,
            attendance_parent,
        )
        .await?;
        sqlx::query("delete from training.attendance where id = $1")
            .bind(attendance_id)
            .execute(&mut *tx)
            .await?;
    }
    let any_present: bool = sqlx::query_scalar(
        "select exists(select 1 from training.attendance where session_id = $1 and status = 'present')",
    )
    .bind(session_id)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("update training.session set status = $2 where id = $1")
        .bind(session_id)
        .bind(if any_present { "held" } else { "planned" })
        .execute(&mut *tx)
        .await?;
    if forga_core::history::record_updated(
        &mut *tx,
        &actor,
        "training.session",
        session_id,
        None,
        &session_before,
        &[],
    )
    .await?
    {
        forga_core::history::bump_version(&mut *tx, "training.session", session_id).await?;
    }
    tx.commit().await?;
    Ok(())
}

// ----- driver licence -----

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LicenseBody {
    code: String,
    #[serde(default)]
    confirm: bool,
    language: Option<String>,
}

pub async fn driver_license(auth: &AuthState, terminal: &Terminal, body: Value) -> ApiResult<Value> {
    let input: LicenseBody = parse_body(body)?;
    let code = input.code.trim();
    if code.is_empty() || code.len() > 200 {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    let pool = &auth.db.pool;
    if !self_check_enabled(pool).await && !input.confirm {
        // Nest still looks up when module provides the service; enabled() gates driverLicenseCheck flag.
        // Lookup works; confirm is refused later.
    }
    if rate_limits::blocked(&auth.db, "info-terminal.license-code", &terminal.id.to_string()).await? {
        return Err(too_many());
    }
    let hash = token_hash(code, auth.config.secret_key.as_deref());
    let Some(hash) = hash else {
        return Err(coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.licenseNotRegistered"));
    };
    let token = sqlx::query(
        r#"select t.person_id, t.kind, p.first_name, p.last_name, p.driver_license, p.status
           from masterdata.driver_license_token t
           join masterdata.person p on p.id = t.person_id
           where t.code_hash = $1 and t.revoked_at is null"#,
    )
    .bind(&hash)
    .fetch_optional(pool)
    .await?;
    let Some(token) = token else {
        if !rate_limits::hit(&auth.db, "info-terminal.license-code", &terminal.id.to_string(), &UNKNOWN_CODES).await? {
            return Err(too_many());
        }
        if rate_limits::hit(
            &auth.db,
            "info-terminal.license-code-logged",
            &terminal.id.to_string(),
            &ONCE_AN_HOUR,
        )
        .await?
        {
            let _ = sqlx::query(
                r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
                   values ($1, now(), $2, null, 'info-terminal.unknown-license-code', $3)"#,
            )
            .bind(Uuid::now_v7())
            .bind(&terminal.user_id)
            .bind(json!({ "terminalId": terminal.id.to_string() }))
            .execute(pool)
            .await;
        }
        return Err(coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.licenseNotRegistered"));
    };
    let person_id: Uuid = token.get("person_id");
    if forga_core::privacy::is_restricted(pool, &person_id.to_string())
        .await
        .unwrap_or(false)
    {
        return Err(coded(axum::http::StatusCode::NOT_FOUND, "info-terminal.licenseNotRegistered"));
    }

    let license: Value = token.get("driver_license");
    let classes = license
        .get("classes")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let last = sqlx::query(
        r#"select checked_on::text as checked_on, method from masterdata.driver_license_check
           where person_id = $1 and cancelled_at is null
           order by checked_on desc, recorded_at desc limit 1"#,
    )
    .bind(person_id)
    .fetch_optional(pool)
    .await?;
    let last_check = last.map(|r| {
        json!({
            "checkedOn": r.get::<String, _>("checked_on"),
            "method": r.get::<String, _>("method"),
        })
    });

    let settings_val: Value = sqlx::query_scalar("select value from core.setting where section = 'masterdata.driverLicense'")
        .fetch_optional(pool)
        .await?
        .unwrap_or_else(|| json!({}));
    let self_checks = self_check_enabled(pool).await;
    let in_person_every = settings_val.get("inPersonEveryMonths").and_then(Value::as_i64).unwrap_or(12) as i32;
    let today = berlin_today();
    let last_in_person: Option<String> = sqlx::query_scalar(
        r#"select checked_on::text from masterdata.driver_license_check
           where person_id = $1 and cancelled_at is null and method = 'in-person'
           order by checked_on desc limit 1"#,
    )
    .bind(person_id)
    .fetch_optional(pool)
    .await?;
    let in_person_due_on = if self_checks {
        last_in_person.as_deref().and_then(|d| add_months_str(d, in_person_every))
    } else {
        None
    };
    let original_due = last_in_person.is_none()
        || in_person_due_on.as_deref().is_some_and(|d| d <= today.as_str())
        || sqlx::query_scalar::<_, bool>(
            "select exists(select 1 from masterdata.driver_license_request where person_id = $1 and completed_by_check_id is null and withdrawn_at is null)",
        )
        .bind(person_id)
        .fetch_optional(pool)
        .await?
        .unwrap_or(false);
    let state = if !self_checks {
        "off"
    } else if original_due {
        "in-person"
    } else {
        "allowed"
    };

    let view = json!({
        "firstName": token.get::<String, _>("first_name"),
        "lastName": token.get::<String, _>("last_name"),
        "classes": classes,
        "lastCheck": last_check,
        "state": state,
        "inPersonDueOn": in_person_due_on,
        "next": forga_core::license_lookup::dues(pool, &person_id.to_string()).await.into_iter().next().unwrap_or(Value::Null),
        "confirmed": Value::Null,
    });

    if !input.confirm {
        return Ok(view);
    }
    if !self_checks {
        return Err(coded(axum::http::StatusCode::FORBIDDEN, "info-terminal.licenseCheckOff"));
    }
    if state != "allowed" {
        return Err(ForgaError::conflict("info-terminal.licenseInPerson"));
    }
    write_hit(auth, terminal).await?;
    let language = input.language.as_deref().unwrap_or(terminal.language.as_str());
    let declaration = if language == "en" {
        SELF_DECLARATION_EN
    } else {
        SELF_DECLARATION_DE
    };
    let device = actor_name(pool, terminal).await?;
    let method = match token.get::<String, _>("kind").as_str() {
        "barcode" => "barcode",
        _ => "transponder",
    };
    // Nest `recordSelfCheck`: empty `classes` (never changes person classes), HistorySubscriber on
    // DriverLicenseCheck + Person after `refreshLastCheck` (masterdata `driver-licenses.service.ts`).
    let check_id = Uuid::now_v7();
    let checked_on = today.clone();
    let checked_at = Utc::now();
    let actor = HistoryActor::user(&terminal.user_id);
    let person_parent = HistoryParent::new("masterdata.person", person_id);
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"insert into masterdata.driver_license_check
           (id, person_id, checked_on, method, checked_by_id, original_presented, classes, self_declaration,
            device, terminal_id, request_id, note, recorded_at, cancelled_at, cancelled_by, cancel_reason)
           values ($1, $2, $3::date, $4, null, false, $5, $6, $7, $8, null, '', $9, null, null, null)"#,
    )
    .bind(check_id)
    .bind(person_id)
    .bind(&checked_on)
    .bind(method)
    .bind(json!([]))
    .bind(declaration)
    .bind(&device)
    .bind(terminal.id.to_string())
    .bind(checked_at)
    .execute(&mut *tx)
    .await?;
    history::record_created(
        &mut *tx,
        &actor,
        "masterdata.driver_license_check",
        check_id,
        Some(person_parent.clone()),
        CHECK_RENAMES,
    )
    .await?;
    let mut refreshed = license.clone();
    if refreshed.is_null() {
        refreshed = json!({});
    }
    refreshed = refresh_person_last_check(&mut *tx, person_id, refreshed).await?;
    let person_before = history::load_fields(&mut *tx, "masterdata.person", person_id, &[], &[])
        .await?
        .unwrap_or_default();
    sqlx::query(r#"update masterdata.person set driver_license = $2 where id = $1"#)
        .bind(person_id)
        .bind(&refreshed)
        .execute(&mut *tx)
        .await?;
    if history::record_updated(&mut *tx, &actor, "masterdata.person", person_id, None, &person_before, &[]).await?
    {
        history::bump_version(&mut *tx, "masterdata.person", person_id).await?;
    }
    tx.commit().await?;
    let mut out = view;
    if let Some(obj) = out.as_object_mut() {
        obj.insert(
            "lastCheck".into(),
            json!({ "checkedOn": checked_on, "method": method }),
        );
        obj.insert(
            "confirmed".into(),
            json!({
                "checkedAt": iso(checked_at),
                "nextDueOn": forga_core::license_lookup::dues(pool, &person_id.to_string())
                    .await
                    .first()
                    .and_then(|d| d.get("dueOn").cloned())
                    .unwrap_or(Value::Null),
            }),
        );
    }
    Ok(out)
}

/// Nest `DriverLicensesService.refreshLastCheck` (self-check path; module boundary → local copy).
async fn refresh_person_last_check(
    conn: &mut sqlx::PgConnection,
    person_id: Uuid,
    mut license: Value,
) -> ApiResult<Value> {
    let last = sqlx::query(
        r#"select checked_on::text as checked_on, method from masterdata.driver_license_check
           where person_id = $1 and cancelled_at is null
           order by checked_on desc, recorded_at desc limit 1"#,
    )
    .bind(person_id)
    .fetch_optional(&mut *conn)
    .await?;
    let legacy = license.get("legacyCheckedOn").and_then(Value::as_str).map(str::to_string);
    let last_on = last.as_ref().map(|r| r.get::<String, _>("checked_on"));
    let (checked_on, method) = match (&legacy, &last_on) {
        (Some(l), Some(c)) if l.as_str() > c.as_str() => (Some(l.clone()), Some("legacy".to_string())),
        (Some(l), None) => (Some(l.clone()), Some("legacy".to_string())),
        (_, Some(_)) => (last_on.clone(), last.map(|r| r.get::<String, _>("method"))),
        _ => (None, None),
    };
    if let Some(obj) = license.as_object_mut() {
        obj.insert("lastCheckedOn".into(), json!(checked_on));
        obj.insert("lastCheckMethod".into(), json!(method));
    }
    Ok(license)
}

fn add_months_str(date: &str, months: i32) -> Option<String> {
    let d = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let mut y = d.year();
    let mut m = d.month() as i32 + months;
    while m > 12 {
        m -= 12;
        y += 1;
    }
    while m < 1 {
        m += 12;
        y -= 1;
    }
    let day = d.day().min(days_in_month(y, m as u32));
    chrono::NaiveDate::from_ymd_opt(y, m as u32, day).map(|d| d.format("%Y-%m-%d").to_string())
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    chrono::NaiveDate::from_ymd_opt(ny, nm, 1)
        .map(|n| (n - chrono::Duration::days(1)).day())
        .unwrap_or(28)
}

use chrono::Datelike;
