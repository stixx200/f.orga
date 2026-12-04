//! Device-cookie authentication for the info-terminal kiosk (Nest `TerminalAuth` / `TerminalGuard`).

use axum::http::{HeaderMap, StatusCode};
use axum_extra::extract::cookie::{Cookie, SameSite};
use chrono::{DateTime, Duration, Utc};
use forga_core::auth::AuthState;
use forga_core::config::Config;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::require_csrf;
use forga_core::password::hash_secret;
use forga_core::rate_limits::{self, RateLimitRule};
use serde_json::json;
use sqlx::{PgPool, Row};
use uuid::Uuid;

pub const TERMINAL_COOKIE: &str = "forga_terminal";
pub const KIOSK_API_PATH: &str = "/api/info-terminal/kiosk";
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

pub struct Terminal {
    pub id: Uuid,
    pub station_id: String,
    pub name: String,
    pub department_ids: Vec<String>,
    pub allow_new_incident: bool,
    pub allow_training: bool,
    pub language: String,
    pub user_id: String,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
}

fn coded(status: StatusCode, code: &str) -> ForgaError {
    ForgaError::new(status, code)
}

pub fn client_ip(headers: &HeaderMap, config: &Config) -> String {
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

pub fn terminal_cookie(config: &Config, key: &str) -> Cookie<'static> {
    Cookie::build((TERMINAL_COOKIE, key.to_string()))
        .http_only(true)
        .same_site(SameSite::Strict)
        .path(KIOSK_API_PATH)
        .secure(config.secure_cookies)
        .max_age(cookie::time::Duration::seconds(COOKIE_MAX_AGE_SECS))
        .build()
}

async fn find_by_key(pool: &PgPool, key: &str) -> ApiResult<Option<Terminal>> {
    let hash = hash_secret(key);
    let row = sqlx::query(
        r#"select id, station_id, name, department_ids, allow_new_incident, allow_training, language,
                  user_id, last_seen_at, revoked_at, key_hash
           from info_terminal.terminal where key_hash = $1"#,
    )
    .bind(&hash)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|r| {
        let stored: String = r.get("key_hash");
        if stored != hash {
            return None;
        }
        Some(Terminal {
            id: r.get("id"),
            station_id: r.get("station_id"),
            name: r.get("name"),
            department_ids: r.get("department_ids"),
            allow_new_incident: r.get("allow_new_incident"),
            allow_training: r.get("allow_training"),
            language: r.get("language"),
            user_id: r.get("user_id"),
            last_seen_at: r.get("last_seen_at"),
            revoked_at: r.get("revoked_at"),
        })
    }))
}

/// Nest `TerminalAuth.authenticate`.
pub async fn authenticate(auth: &AuthState, key: Option<&str>, ip: &str) -> ApiResult<Terminal> {
    if rate_limits::blocked(&auth.db, "info-terminal.key", ip).await? {
        return Err(coded(StatusCode::TOO_MANY_REQUESTS, "info-terminal.tooManyAttempts"));
    }
    let terminal = match key {
        Some(k) if !k.is_empty() => find_by_key(&auth.db.pool, k).await?,
        _ => None,
    };
    let Some(terminal) = terminal else {
        if key.map(|k| !k.is_empty()).unwrap_or(false) {
            let _ = rate_limits::hit(&auth.db, "info-terminal.key", ip, &FAILURES).await?;
            if rate_limits::hit(&auth.db, "info-terminal.key-logged", ip, &ONCE_AN_HOUR).await? {
                let _ = sqlx::query(
                    r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
                       values ($1, now(), null, null, 'info-terminal.invalid-key', $2)"#,
                )
                .bind(Uuid::now_v7())
                .bind(json!({ "ip": ip }))
                .execute(&auth.db.pool)
                .await;
            }
        }
        return Err(coded(StatusCode::UNAUTHORIZED, "info-terminal.invalidKey"));
    };
    if terminal.revoked_at.is_some() {
        return Err(coded(StatusCode::FORBIDDEN, "info-terminal.revoked"));
    }
    Ok(terminal)
}

/// Nest `TerminalAuth.seen`: at most once a minute.
pub async fn touch(pool: &PgPool, terminal: &Terminal) -> ApiResult<bool> {
    let now = Utc::now();
    if terminal.last_seen_at.is_some_and(|t| now - t < SEEN_INTERVAL) {
        return Ok(false);
    }
    sqlx::query("update info_terminal.terminal set last_seen_at = $2 where id = $1")
        .bind(terminal.id)
        .bind(now)
        .execute(pool)
        .await?;
    Ok(true)
}

/// Nest `TerminalGuard`: CSRF on mutating methods, cookie auth, touch.
pub async fn require_terminal(
    auth: &AuthState,
    headers: &HeaderMap,
    method: &axum::http::Method,
    key: Option<&str>,
    ip: &str,
) -> ApiResult<(Terminal, bool)> {
    let safe = matches!(
        *method,
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    );
    if !safe {
        require_csrf(headers)?;
    }
    let terminal = authenticate(auth, key, ip).await?;
    let renewed = touch(&auth.db.pool, &terminal).await?;
    Ok((terminal, renewed))
}
