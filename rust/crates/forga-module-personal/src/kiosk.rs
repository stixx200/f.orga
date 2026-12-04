//! Personal kiosk (`/api/personal/kiosk/*`): Nest `KioskController` / `AccessAuth` / `LinksService.view`.
//!
//! Public for the global session guard; the cookie `forga_personal` authenticates instead. Wrong keys are limited
//! per address (10 in 10 minutes). Processing restrictions (Art. 18) close the kiosk.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use forga_core::auth::AuthState;
use forga_core::config::Config;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::require_csrf;
use forga_core::password::hash_secret;
use forga_core::rate_limits::{self, RateLimitRule};
use forga_core::validate::parse_body;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

const PERSONAL_COOKIE: &str = "forga_personal";
const KIOSK_API_PATH: &str = "/api/personal/kiosk";
const COOKIE_MAX_AGE_SECS: i64 = 400 * 24 * 3_600;
const SEEN_INTERVAL: Duration = Duration::seconds(60);
const FAILURES: RateLimitRule = RateLimitRule {
    limit: 10,
    window_ms: 10 * 60_000,
    block_ms: Some(10 * 60_000),
};
const ONCE_AN_HOUR: RateLimitRule = RateLimitRule {
    limit: 1,
    window_ms: 60 * 60_000,
    block_ms: None,
};

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/personal/kiosk/session", post(open_session))
        .route("/api/personal/kiosk/logout", post(logout))
        .route("/api/personal/kiosk/file", get(file))
        .with_state(auth)
}

fn coded(status: StatusCode, code: &str) -> ForgaError {
    ForgaError::new(status, code)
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

fn client_ip(headers: &HeaderMap, config: &Config) -> String {
    if config.trust_proxy.is_some() {
        headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    } else {
        String::new()
    }
}

fn kiosk_cookie(config: &Config, key: &str) -> Cookie<'static> {
    Cookie::build((PERSONAL_COOKIE, key.to_string()))
        .http_only(true)
        .same_site(SameSite::Strict)
        .path(KIOSK_API_PATH)
        .secure(config.secure_cookies)
        .max_age(cookie::time::Duration::seconds(COOKIE_MAX_AGE_SECS))
        .build()
}

fn clear_kiosk_cookie(config: &Config) -> Cookie<'static> {
    Cookie::build((PERSONAL_COOKIE, String::new()))
        .http_only(true)
        .same_site(SameSite::Strict)
        .path(KIOSK_API_PATH)
        .secure(config.secure_cookies)
        .max_age(cookie::time::Duration::seconds(0))
        .build()
}

struct AccessLink {
    id: Uuid,
    person_id: String,
    last_seen_at: Option<DateTime<Utc>>,
    revoked_at: Option<DateTime<Utc>>,
}

async fn find_by_key(pool: &PgPool, key: &str) -> ApiResult<Option<AccessLink>> {
    let hash = hash_secret(key);
    let row = sqlx::query(
        "select id, person_id, last_seen_at, revoked_at, key_hash from personal.access_link where key_hash = $1",
    )
    .bind(&hash)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|r| {
        let stored: String = r.get("key_hash");
        if stored != hash {
            return None;
        }
        Some(AccessLink {
            id: r.get("id"),
            person_id: r.get("person_id"),
            last_seen_at: r.get("last_seen_at"),
            revoked_at: r.get("revoked_at"),
        })
    }))
}

async fn refuse_restricted(pool: &PgPool, person_id: &str) -> ApiResult<()> {
    if forga_core::privacy::is_restricted(pool, person_id).await.unwrap_or(false) {
        return Err(coded(StatusCode::FORBIDDEN, "privacy.processingRestricted"));
    }
    Ok(())
}

async fn authenticate(auth: &AuthState, key: Option<&str>, ip: &str) -> ApiResult<AccessLink> {
    if rate_limits::blocked(&auth.db, "personal.key", ip).await? {
        return Err(coded(StatusCode::TOO_MANY_REQUESTS, "personal.tooManyAttempts"));
    }
    let link = match key {
        Some(k) if !k.is_empty() => find_by_key(&auth.db.pool, k).await?,
        _ => None,
    };
    let Some(link) = link else {
        if key.map(|k| !k.is_empty()).unwrap_or(false) {
            let _ = rate_limits::hit(&auth.db, "personal.key", ip, &FAILURES).await?;
            if rate_limits::hit(&auth.db, "personal.key-logged", ip, &ONCE_AN_HOUR).await? {
                let _ = sqlx::query(
                    r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
                       values ($1, now(), null, null, 'personal.invalid-key', $2)"#,
                )
                .bind(Uuid::now_v7())
                .bind(json!({ "ip": ip }))
                .execute(&auth.db.pool)
                .await;
            }
        }
        return Err(coded(StatusCode::UNAUTHORIZED, "personal.invalidKey"));
    };
    if link.revoked_at.is_some() {
        return Err(coded(StatusCode::FORBIDDEN, "personal.revoked"));
    }
    refuse_restricted(&auth.db.pool, &link.person_id).await?;
    Ok(link)
}

async fn touch(pool: &PgPool, link: &AccessLink) -> ApiResult<()> {
    let now = Utc::now();
    if link.last_seen_at.is_some_and(|t| now - t < SEEN_INTERVAL) {
        return Ok(());
    }
    sqlx::query("update personal.access_link set last_seen_at = $2 where id = $1")
        .bind(link.id)
        .bind(now)
        .execute(pool)
        .await?;
    Ok(())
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

#[derive(Deserialize)]
struct SessionBody {
    key: String,
}

/// `POST /api/personal/kiosk/session` – exchanges the key from the link for the access cookie.
async fn open_session(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Response> {
    require_csrf(&headers)?;
    let input: SessionBody = parse_body(body)?;
    if input.key.is_empty() || input.key.len() > 200 {
        return Err(ForgaError::bad_request("validation.failed"));
    }
    let ip = client_ip(&headers, &auth.config);
    let _ = authenticate(&auth, Some(&input.key), &ip).await?;
    let jar = jar.add(kiosk_cookie(&auth.config, &input.key));
    Ok((jar, Json(json!({ "ok": true }))).into_response())
}

/// `POST /api/personal/kiosk/logout` – clears the access cookie.
async fn logout(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Response> {
    require_csrf(&headers)?;
    let jar = jar.add(clear_kiosk_cookie(&auth.config));
    Ok((jar, Json(json!({ "ok": true }))).into_response())
}

/// `GET /api/personal/kiosk/file` – aggregated personal view behind a valid cookie.
async fn file(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let ip = client_ip(&headers, &auth.config);
    let key = jar.get(PERSONAL_COOKIE).map(|c| c.value().to_string());
    let link = authenticate(&auth, key.as_deref(), &ip).await?;
    let mut jar = jar;
    if let Some(key) = key.as_deref() {
        let renew = link.last_seen_at.map(|t| Utc::now() - t >= SEEN_INTERVAL).unwrap_or(true);
        touch(&auth.db.pool, &link).await?;
        if renew {
            jar = jar.add(kiosk_cookie(&auth.config, key));
        }
    }
    let view = personal_view(&auth.db.pool, &link.person_id).await?;
    Ok((jar, Json(view)).into_response())
}

async fn personal_view(pool: &PgPool, person_id: &str) -> ApiResult<Value> {
    refuse_restricted(pool, person_id).await?;
    let id = Uuid::parse_str(person_id).map_err(|_| coded(StatusCode::NOT_FOUND, "personal.gone"))?;
    let person = sqlx::query(
        r#"select id::text as id, first_name, last_name, status, street, postal_code, city,
                  phone_private, phone_mobile, phone_work, email, joined_on::text as joined_on, anonymized_at,
                  driver_license
           from masterdata.person where id = $1"#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| coded(StatusCode::NOT_FOUND, "personal.gone"))?;
    if person.get::<Option<DateTime<Utc>>, _>("anonymized_at").is_some() {
        return Err(coded(StatusCode::NOT_FOUND, "personal.gone"));
    }

    let today = forga_core::validate::berlin_today();
    let memberships = sqlx::query(
        r#"select m.department_id::text as department_id, d.name, m.primary
           from masterdata.membership m
           join masterdata.department d on d.id = m.department_id
           where m.person_id = $1 and m."from"::text <= $2 and (m."to" is null or m."to"::text >= $2)
           order by m.primary desc, d.name"#,
    )
    .bind(id)
    .bind(&today)
    .fetch_all(pool)
    .await?;
    let membership_ids: Vec<String> = memberships.iter().map(|r| r.get("department_id")).collect();

    let rank_key: Option<String> = sqlx::query_scalar(
        r#"select rank from masterdata.person_rank
           where person_id = $1 and "from"::text <= $2 and ("to" is null or "to"::text >= $2)
           order by "from" desc limit 1"#,
    )
    .bind(id)
    .bind(&today)
    .fetch_optional(pool)
    .await?;

    let rank = match rank_key.as_deref() {
        Some(key) => Some(json!({ "key": key, "name": catalog_name(pool, "rank", key).await })),
        None => None,
    };

    let qual_rows = sqlx::query(
        r#"select qualification, acquired_on::text as acquired_on, valid_until::text as valid_until
           from masterdata.person_qualification
           where person_id = $1 and acquired_on::text <= $2
             and (valid_until is null or valid_until::text >= $2)
           order by acquired_on"#,
    )
    .bind(id)
    .bind(&today)
    .fetch_all(pool)
    .await?;
    let mut qualifications = Vec::new();
    for r in qual_rows {
        let key: String = r.get("qualification");
        let name = catalog_name(pool, "qualification", &key).await;
        qualifications.push(json!({
            "key": key,
            "name": name,
            "acquiredOn": r.get::<String, _>("acquired_on"),
            "validUntil": r.get::<Option<String>, _>("valid_until"),
        }));
    }

    let office_rows = sqlx::query(
        r#"select office, "from"::text as "from", "to"::text as "to"
           from masterdata.person_office
           where person_id = $1 and "from"::text <= $2 and ("to" is null or "to"::text >= $2)
           order by "from""#,
    )
    .bind(id)
    .bind(&today)
    .fetch_all(pool)
    .await?;
    let mut offices = Vec::new();
    for r in office_rows {
        let key: String = r.get("office");
        let name = catalog_name(pool, "office", &key).await;
        offices.push(json!({
            "key": key,
            "name": name,
            "from": r.get::<String, _>("from"),
            "to": r.get::<Option<String>, _>("to"),
        }));
    }

    let courses = open_courses(pool, id).await?;
    let respiratory = if module_active(pool, "respiratory-protection").await {
        respiratory_view(pool, person_id).await?
    } else {
        Value::Null
    };
    let incidents = if module_active(pool, "incidents").await {
        json!(recent_incidents(pool, person_id).await?)
    } else {
        Value::Null
    };
    let (sessions, upcoming) = if module_active(pool, "training").await {
        (
            json!(recent_sessions(pool, person_id).await?),
            json!(upcoming_sessions(pool, &membership_ids).await?),
        )
    } else {
        (Value::Null, Value::Null)
    };
    let clothing = if module_active(pool, "clothing").await {
        json!(held_clothing(pool, person_id).await?)
    } else {
        Value::Null
    };

    Ok(json!({
        "id": person.get::<String, _>("id"),
        "firstName": person.get::<String, _>("first_name"),
        "lastName": person.get::<String, _>("last_name"),
        "status": person.get::<String, _>("status"),
        "street": person.get::<String, _>("street"),
        "postalCode": person.get::<String, _>("postal_code"),
        "city": person.get::<String, _>("city"),
        "phonePrivate": person.get::<String, _>("phone_private"),
        "phoneMobile": person.get::<String, _>("phone_mobile"),
        "phoneWork": person.get::<String, _>("phone_work"),
        "email": person.get::<String, _>("email"),
        "joinedOn": person.get::<Option<String>, _>("joined_on"),
        "memberships": memberships.iter().map(|m| json!({
            "departmentId": m.get::<String, _>("department_id"),
            "name": m.get::<String, _>("name"),
            "primary": m.get::<bool, _>("primary"),
        })).collect::<Vec<_>>(),
        "rank": rank,
        "qualifications": qualifications,
        "offices": offices,
        "respiratory": respiratory,
        "incidents": incidents,
        "sessions": sessions,
        "upcoming": upcoming,
        "courses": courses,
        "clothing": clothing,
    }))
}

async fn catalog_name(pool: &PgPool, kind: &str, key: &str) -> Value {
    let name: Option<Value> = sqlx::query_scalar(
        "select name from masterdata.catalog_entry where kind = $1 and key = $2",
    )
    .bind(kind)
    .bind(key)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    name.unwrap_or_else(|| json!({ "de": key, "en": key }))
}

async fn open_courses(pool: &PgPool, person_id: Uuid) -> ApiResult<Vec<Value>> {
    let rows = sqlx::query(
        r#"select c.name as course_name, n.status, r.starts_on::text as starts_on, r.ends_on::text as ends_on,
                  coalesce(r.location, '') as location
           from masterdata.course_nomination n
           join masterdata.course c on c.id = n.course_id
           left join masterdata.course_run r on r.id = n.run_id
           where n.person_id = $1 and n.status in ('nominated', 'registered', 'confirmed')
           order by coalesce(r.starts_on::text, '9'), c.name->>'de'"#,
    )
    .bind(person_id)
    .fetch_all(pool)
    .await;
    let rows = match rows {
        Ok(r) => r,
        Err(_) => return Ok(vec![]),
    };
    Ok(rows
        .into_iter()
        .map(|r| {
            json!({
                "name": r.get::<Value, _>("course_name"),
                "status": r.get::<String, _>("status"),
                "startsOn": r.get::<Option<String>, _>("starts_on"),
                "endsOn": r.get::<Option<String>, _>("ends_on"),
                "location": r.get::<String, _>("location"),
            })
        })
        .collect())
}

async fn respiratory_view(pool: &PgPool, person_id: &str) -> ApiResult<Value> {
    // Nest FitnessLookup.personalView without importing the respiratory crate (module boundaries).
    // Color comes from the status table; nextDue is the earliest evidence valid_until (Berlin date text).
    let color: Option<String> = sqlx::query_scalar(
        r#"select color from respiratory_protection.status where person_id = $1"#,
    )
    .bind(person_id)
    .fetch_optional(pool)
    .await?;
    let examinations = sqlx::query(
        r#"select date::text as date, valid_until::text as valid_until, result
           from respiratory_protection.evidence
           where person_id = $1 and kind = 'examination' and not withdrawn
           order by date desc
           limit 20"#,
    )
    .bind(person_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let evidence = sqlx::query(
        r#"select kind, date::text as date, valid_until::text as valid_until, passed
           from respiratory_protection.evidence
           where person_id = $1 and kind <> 'examination' and not withdrawn
           order by date desc
           limit 40"#,
    )
    .bind(person_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut next_due: Option<String> = None;
    for r in examinations.iter().chain(evidence.iter()) {
        if let Some(v) = r.get::<Option<String>, _>("valid_until") {
            if next_due.as_ref().map(|n| v.as_str() < n.as_str()).unwrap_or(true) {
                next_due = Some(v);
            }
        }
    }
    let color = color.unwrap_or_else(|| "grey".into());
    if color == "grey" && examinations.is_empty() && evidence.is_empty() {
        return Ok(Value::Null);
    }
    Ok(json!({
        "color": color,
        "nextDue": next_due,
        "examinations": examinations.into_iter().map(|r| json!({
            "date": r.get::<Option<String>, _>("date"),
            "validUntil": r.get::<Option<String>, _>("valid_until"),
            "result": r.get::<Option<String>, _>("result"),
        })).collect::<Vec<_>>(),
        "evidence": evidence.into_iter().map(|r| json!({
            "kind": r.get::<String, _>("kind"),
            "date": r.get::<Option<String>, _>("date"),
            "validUntil": r.get::<Option<String>, _>("valid_until"),
            "passed": r.get::<Option<bool>, _>("passed"),
        })).collect::<Vec<_>>(),
    }))
}

async fn recent_incidents(pool: &PgPool, person_id: &str) -> ApiResult<Vec<Value>> {
    let rows = sqlx::query(
        r#"select i.id, i.alarmed_at, i.alarm_keyword, i.dispatch_number, i.location,
                  r.alarmed_at as report_alarmed, r.returned_at,
                  p."from" as p_from, p."to" as p_to, p.vehicle_id
           from incidents.report_personnel p
           join incidents.report r on r.id = p.report_id
           join incidents.incident i on i.id = r.incident_id
           where p.person_id = $1
           order by i.alarmed_at desc
           limit 40"#,
    )
    .bind(person_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let mut by_incident: Vec<(Uuid, Value, f64)> = Vec::new();
    for r in rows {
        let incident_id: Uuid = r.get("id");
        let from: DateTime<Utc> = r
            .get::<Option<DateTime<Utc>>, _>("p_from")
            .unwrap_or_else(|| r.get("report_alarmed"));
        let to: DateTime<Utc> = r
            .get::<Option<DateTime<Utc>>, _>("p_to")
            .unwrap_or_else(|| r.get("returned_at"));
        let hours = ((to - from).num_milliseconds().max(0) as f64) / 3_600_000.0;
        if let Some(existing) = by_incident.iter_mut().find(|(id, _, _)| *id == incident_id) {
            existing.2 += hours;
            continue;
        }
        let location: Value = r.get("location");
        let street = location.get("street").and_then(Value::as_str).unwrap_or("");
        let house = location.get("houseNumber").and_then(Value::as_str).unwrap_or("");
        let city = location.get("city").and_then(Value::as_str).unwrap_or("");
        let loc = [street, house]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let loc = if city.is_empty() {
            loc
        } else if loc.is_empty() {
            city.to_string()
        } else {
            format!("{loc}, {city}")
        };
        by_incident.push((
            incident_id,
            json!({
                "alarmedAt": iso(r.get("alarmed_at")),
                "alarmKeyword": r.get::<String, _>("alarm_keyword"),
                "dispatchNumber": r.get::<String, _>("dispatch_number"),
                "location": loc,
            }),
            hours,
        ));
        if by_incident.len() >= 15 {
            break;
        }
    }
    Ok(by_incident
        .into_iter()
        .map(|(_, mut v, hours)| {
            if let Some(obj) = v.as_object_mut() {
                obj.insert("hours".into(), json!((hours * 10.0).round() / 10.0));
            }
            v
        })
        .collect())
}

async fn recent_sessions(pool: &PgPool, person_id: &str) -> ApiResult<Vec<Value>> {
    let rows = sqlx::query(
        r#"select s.starts_at, s.title, a.status
           from training.attendance a
           join training.session s on s.id = a.session_id
           where a.person_id = $1
           order by s.starts_at desc
           limit 15"#,
    )
    .bind(person_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    Ok(rows
        .into_iter()
        .map(|r| {
            json!({
                "startsAt": iso(r.get("starts_at")),
                "title": r.get::<String, _>("title"),
                "status": r.get::<String, _>("status"),
            })
        })
        .collect())
}

async fn upcoming_sessions(pool: &PgPool, department_ids: &[String]) -> ApiResult<Vec<Value>> {
    if department_ids.is_empty() {
        return Ok(vec![]);
    }
    let rows = sqlx::query(
        r#"select s.starts_at, s.ends_at, s.title, s.type,
                  coalesce(t.name, jsonb_build_object('de', s.type, 'en', s.type)) as type_name
           from training.session s
           left join training.session_type t on t.key = s.type
           where s.starts_at >= now() and s.department_ids && $1::text[]
           order by s.starts_at asc
           limit 10"#,
    )
    .bind(department_ids)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    Ok(rows
        .into_iter()
        .map(|r| {
            json!({
                "startsAt": iso(r.get("starts_at")),
                "endsAt": iso(r.get("ends_at")),
                "title": r.get::<String, _>("title"),
                "typeName": r.get::<Value, _>("type_name"),
            })
        })
        .collect())
}

async fn held_clothing(pool: &PgPool, person_id: &str) -> ApiResult<Vec<Value>> {
    let rows = sqlx::query(
        r#"select i.size, i.inventory_number, i.issued_on::text as issued_on, i.article_key,
                  coalesce(a.name, jsonb_build_object('de', i.article_key, 'en', i.article_key)) as name
           from clothing.item i
           left join clothing.article a on a.key = i.article_key
           where i.holder_id = $1 and i.status = 'issued'
           order by i.inventory_number"#,
    )
    .bind(person_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    Ok(rows
        .into_iter()
        .map(|r| {
            json!({
                "name": r.get::<Value, _>("name"),
                "size": r.get::<String, _>("size"),
                "inventoryNumber": r.get::<String, _>("inventory_number"),
                "issuedOn": r.get::<Option<String>, _>("issued_on"),
            })
        })
        .collect())
}

#[allow(dead_code)]
fn _iso_opt_used(v: Option<DateTime<Utc>>) -> Value {
    iso_opt(v)
}
