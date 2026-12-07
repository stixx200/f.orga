//! MFA enrolment / recovery renew (Nest `security/mfa.ts` enrolment routes).
//!
//! Step-up and admin MFA reset live elsewhere; `mfaEnabled` defaults remain **false**.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{Duration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::auth::{AuthState, AuthedUser, SESSION_COOKIE};
use crate::crypto::{decrypt_secret, encrypt_secret, server_key};
use crate::error::{ApiResult, ForgaError};
use crate::guard::{require_csrf_for, require_user};
use crate::password::{hash_secret, verify_password};
use crate::totp::{
    generate_recovery_codes, generate_totp_secret, hash_recovery_code, otpauth_uri, verify_totp,
};

const STEP_UP_MINUTES: i64 = 30;
const MAX_FAILURES: i32 = 5;
const FAILURE_WINDOW_MINUTES: i64 = 15;
const LOCK_MINUTES: i64 = 15;

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/mfa/enrolment", post(start_enrolment))
        .route("/api/core/mfa/enrolment/confirm", post(confirm_enrolment))
        .route("/api/core/mfa/recovery-codes", post(renew_recovery_codes))
        .with_state(auth)
}

fn assert_own_session(user: &AuthedUser) -> ApiResult<()> {
    if user.via_token || user.session_id.is_none() {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.sessionRequired"));
    }
    if user.impersonator.is_some() {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.impersonationNotAllowed"));
    }
    Ok(())
}

fn require_key(auth: &AuthState) -> ApiResult<[u8; 32]> {
    server_key(auth.config.secret_key.as_deref())
        .ok_or_else(|| ForgaError::new(StatusCode::SERVICE_UNAVAILABLE, "auth.mfaNoSecretKey"))
}

#[derive(Debug, Deserialize)]
struct EnrolmentStart {
    password: Option<String>,
}

async fn start_enrolment(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<EnrolmentStart>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    assert_own_session(&user)?;
    let key = require_key(&auth)?;

    let row = sqlx::query(r#"select username, password_hash from core."user" where id = $1"#)
        .bind(user.id)
        .fetch_one(&auth.db.pool)
        .await?;
    let password_hash: Option<String> = row.get("password_hash");
    let username: String = row.get("username");
    let typed_password = body.password.as_deref().unwrap_or("");
    // An account the directory (Active Directory) is responsible for proves itself with the directory password.
    match auth.directory_password_matches(user.id, &username, typed_password).await? {
        Some(true) => {}
        Some(false) => return Err(ForgaError::new(StatusCode::UNAUTHORIZED, "auth.passwordRequired")),
        None => {
            if let Some(hash) = password_hash.filter(|h| !h.is_empty()) {
                if typed_password.is_empty() || !verify_password(typed_password, &hash) {
                    return Err(ForgaError::new(StatusCode::UNAUTHORIZED, "auth.passwordRequired"));
                }
            }
        }
    }

    let existing = sqlx::query(
        r#"select confirmed_at is not null as enrolled from core.user_mfa where user_id = $1"#,
    )
    .bind(user.id)
    .fetch_optional(&auth.db.pool)
    .await?;
    if existing.as_ref().is_some_and(|r| r.get::<bool, _>("enrolled")) {
        return Err(ForgaError::conflict("auth.mfaEnrolled"));
    }

    let secret = generate_totp_secret();
    let stored = encrypt_secret(&secret, &key)
        .ok_or_else(|| ForgaError::new(StatusCode::SERVICE_UNAVAILABLE, "auth.mfaNoSecretKey"))?;

    if existing.is_some() {
        sqlx::query(
            r#"update core.user_mfa set secret = $1, last_step = null, confirmed_at = null,
               recovery_codes = '[]'::jsonb, failures = 0, failure_window_start = null, locked_until = null
               where user_id = $2"#,
        )
        .bind(&stored)
        .bind(user.id)
        .execute(&auth.db.pool)
        .await?;
    } else {
        sqlx::query(
            r#"insert into core.user_mfa (id, user_id, secret, recovery_codes, failures)
               values ($1, $2, $3, '[]'::jsonb, 0)"#,
        )
        .bind(Uuid::now_v7())
        .bind(user.id)
        .bind(&stored)
        .execute(&auth.db.pool)
        .await?;
    }

    let brigade: Option<Value> =
        sqlx::query_scalar("select value from core.setting where section = 'brigade'")
            .fetch_optional(&auth.db.pool)
            .await?;
    let brigade_name = brigade
        .as_ref()
        .and_then(|v| v.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let issuer = match brigade_name {
        Some(name) => format!("f.orga {name}"),
        None => "f.orga".into(),
    };
    let username: String = row.get("username");
    Ok(Json(json!({
        "secret": secret,
        "uri": otpauth_uri(&issuer, &username, &secret),
    })))
}

#[derive(Debug, Deserialize)]
struct EnrolmentConfirm {
    code: String,
}

async fn confirm_enrolment(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<EnrolmentConfirm>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    assert_own_session(&user)?;
    let key = require_key(&auth)?;
    let session_token = jar
        .get(SESSION_COOKIE)
        .map(|c| c.value().to_string())
        .ok_or_else(|| ForgaError::new(StatusCode::FORBIDDEN, "auth.sessionRequired"))?;

    let mut tx = auth.db.pool.begin().await?;
    let row = sqlx::query(
        r#"select secret, last_step, locked_until, failures, failure_window_start, confirmed_at
           from core.user_mfa where user_id = $1 for update"#,
    )
    .bind(user.id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ForgaError::bad_request("auth.mfaNotStarted"))?;

    if row.get::<Option<chrono::DateTime<Utc>>, _>("confirmed_at").is_some() {
        return Err(ForgaError::conflict("auth.mfaEnrolled"));
    }
    assert_not_locked(row.get("locked_until"))?;

    let stored: String = row.get("secret");
    let secret = decrypt_secret(&stored, &key)
        .ok_or_else(|| ForgaError::new(StatusCode::SERVICE_UNAVAILABLE, "auth.mfaNoSecretKey"))?;
    let last_step: Option<i32> = row.get("last_step");
    let now_ms = Utc::now().timestamp_millis() as u64;
    let Some(step) = verify_totp(&secret, &body.code, now_ms, last_step.map(i64::from)) else {
        let locked = count_failure(&mut tx, user.id, &row).await?;
        tx.commit().await?;
        return refuse(&auth, &user, locked, "enrolment").await;
    };

    let recovery_codes = generate_recovery_codes(10);
    let hashed: Vec<Value> = recovery_codes
        .iter()
        .map(|c| json!(hash_recovery_code(c)))
        .collect();
    sqlx::query(
        r#"update core.user_mfa set confirmed_at = now(), last_step = $1, recovery_codes = $2::jsonb,
           failures = 0, failure_window_start = null, locked_until = null where user_id = $3"#,
    )
    .bind(step as i32)
    .bind(Value::Array(hashed))
    .bind(user.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let elevated = elevate(&auth, &session_token).await?;
    auth.audit(
        "auth.mfa-enrolled",
        json!({}),
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok(Json(json!({
        "recoveryCodes": recovery_codes,
        "elevatedUntil": elevated,
    })))
}

async fn renew_recovery_codes(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    assert_own_session(&user)?;
    let Some(elevated_until) = user.elevated_until else {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled));
    };

    let enrolled: bool = sqlx::query_scalar(
        r#"select exists(select 1 from core.user_mfa where user_id = $1 and confirmed_at is not null)"#,
    )
    .bind(user.id)
    .fetch_one(&auth.db.pool)
    .await?;
    if !enrolled {
        return Err(ForgaError::bad_request("auth.mfaNotEnrolled"));
    }

    let recovery_codes = generate_recovery_codes(10);
    let hashed: Vec<Value> = recovery_codes
        .iter()
        .map(|c| json!(hash_recovery_code(c)))
        .collect();
    sqlx::query(r#"update core.user_mfa set recovery_codes = $1::jsonb where user_id = $2"#)
        .bind(Value::Array(hashed))
        .bind(user.id)
        .execute(&auth.db.pool)
        .await?;
    auth.audit(
        "auth.recovery-codes-renewed",
        json!({}),
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok(Json(json!({
        "recoveryCodes": recovery_codes,
        "elevatedUntil": crate::auth::iso_ms(elevated_until),
    })))
}

fn assert_not_locked(locked_until: Option<chrono::DateTime<Utc>>) -> ApiResult<()> {
    if locked_until.map(|t| t > Utc::now()).unwrap_or(false) {
        let mut err = ForgaError::new(StatusCode::TOO_MANY_REQUESTS, "auth.stepUpLocked");
        if let Some(until) = locked_until {
            err = err.with_params(json!({ "until": until.to_rfc3339_opts(chrono::SecondsFormat::Millis, true) }));
        }
        return Err(err);
    }
    Ok(())
}

async fn count_failure(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: Uuid,
    row: &sqlx::postgres::PgRow,
) -> ApiResult<bool> {
    let now = Utc::now();
    let mut failures: i32 = row.get("failures");
    let window_start: Option<chrono::DateTime<Utc>> = row.get("failure_window_start");
    let window_fresh = window_start
        .map(|t| now - t > Duration::minutes(FAILURE_WINDOW_MINUTES))
        .unwrap_or(true);
    if window_fresh {
        failures = 1;
        sqlx::query(
            r#"update core.user_mfa set failures = 1, failure_window_start = $1 where user_id = $2"#,
        )
        .bind(now)
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    } else {
        failures += 1;
        sqlx::query(r#"update core.user_mfa set failures = $1 where user_id = $2"#)
            .bind(failures)
            .bind(user_id)
            .execute(&mut **tx)
            .await?;
    }
    if failures >= MAX_FAILURES {
        let until = now + Duration::minutes(LOCK_MINUTES);
        sqlx::query(
            r#"update core.user_mfa set locked_until = $1, failures = 0, failure_window_start = null
               where user_id = $2"#,
        )
        .bind(until)
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
        return Ok(true);
    }
    Ok(false)
}

async fn refuse(auth: &AuthState, user: &AuthedUser, locked: bool, during: &str) -> ApiResult<Json<Value>> {
    let mut details = json!({ "during": during });
    if locked {
        details["locked"] = json!(true);
    }
    auth.audit(
        "auth.step-up-failed",
        details,
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    if locked {
        return Err(ForgaError::new(StatusCode::TOO_MANY_REQUESTS, "auth.stepUpLocked"));
    }
    Err(ForgaError::bad_request("auth.invalidCode"))
}

async fn elevate(auth: &AuthState, session_token: &str) -> ApiResult<String> {
    let until = crate::auth::trunc_ms(Utc::now() + Duration::minutes(STEP_UP_MINUTES));
    sqlx::query(r#"update core.session set elevated_until = $1 where id = $2"#)
        .bind(until)
        .bind(hash_secret(session_token))
        .execute(&auth.db.pool)
        .await?;
    Ok(crate::auth::iso_ms(until))
}
