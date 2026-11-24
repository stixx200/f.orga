//! HTTP routes for Phase 1 core auth (+ OIDC stubs).

use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use forga_contracts::{LoginRequest, OkResponse, SetupRequest, StepUpRequest};
use tower_http::trace::TraceLayer;

use crate::auth::{AuthState, AuthedUser, ORIGINAL_SESSION_COOKIE, SESSION_COOKIE};
use crate::config::Config;
use crate::db::Db;
use crate::error::{ApiResult, ForgaError};

#[derive(Clone)]
pub struct AppState {
    pub auth: AuthState,
}

pub fn router(db: Db, config: Config) -> Router {
    let state = AppState {
        auth: AuthState {
            db,
            config: Arc::new(config),
        },
    };
    Router::new()
        .route("/api/core/setup", get(setup_state).post(setup))
        .route("/api/core/login", post(login))
        .route("/api/core/logout", post(logout))
        .route("/api/core/session", get(session))
        .route("/api/core/step-up", get(step_up_check).post(step_up))
        .route("/api/core/step-up/end", post(step_up_end))
        .route("/api/core/oidc/start", get(oidc_start))
        .route("/api/core/oidc/callback", get(oidc_callback))
        .route("/api/health", get(health))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn health() -> impl IntoResponse {
    Json(serde_json::json!({ "ok": true, "service": "forga-server" }))
}

async fn setup_state(State(state): State<AppState>) -> ApiResult<impl IntoResponse> {
    Ok(Json(state.auth.setup_state().await?))
}

async fn setup(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<SetupRequest>,
) -> ApiResult<Response> {
    require_csrf(&headers)?;
    let (token, body) = state.auth.setup(body).await?;
    let jar = set_session_cookie(jar, &state.auth.config, &token, false);
    Ok((jar, Json(body)).into_response())
}

async fn login(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<LoginRequest>,
) -> ApiResult<Response> {
    require_csrf(&headers)?;
    if body.username.trim().is_empty() || body.password.is_empty() {
        return Err(ForgaError::new(
            StatusCode::BAD_REQUEST,
            "validation.failed",
        ));
    }
    let ip = client_ip(&headers, &state.auth.config);
    let (token, body) = state.auth.login(body, ip.as_deref()).await?;
    let persistent = body.persistent.unwrap_or(false);
    let jar = set_session_cookie(jar, &state.auth.config, &token, persistent);
    Ok((jar, Json(body)).into_response())
}

async fn logout(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Response> {
    require_csrf(&headers)?;
    if let Some(c) = jar.get(SESSION_COOKIE) {
        state.auth.logout(c.value()).await?;
    }
    if let Some(c) = jar.get(ORIGINAL_SESSION_COOKIE) {
        state.auth.logout(c.value()).await?;
    }
    let jar = jar
        .remove(Cookie::from(SESSION_COOKIE))
        .remove(Cookie::from(ORIGINAL_SESSION_COOKIE));
    Ok((StatusCode::NO_CONTENT, jar).into_response())
}

async fn session(State(state): State<AppState>, jar: CookieJar) -> ApiResult<impl IntoResponse> {
    let user = require_user(&state, &jar).await?;
    Ok(Json(state.auth.session_response(&user).await?))
}

async fn step_up_check(State(state): State<AppState>, jar: CookieJar) -> ApiResult<Response> {
    let user = require_user(&state, &jar).await?;
    if user.elevated_until.is_some() {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired")
        .with_enrolled(user.mfa_enrolled))
}

async fn step_up(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<StepUpRequest>,
) -> ApiResult<impl IntoResponse> {
    require_csrf(&headers)?;
    let user = require_user(&state, &jar).await?;
    let token = jar
        .get(SESSION_COOKIE)
        .map(|c| c.value().to_string())
        .ok_or_else(|| ForgaError::new(StatusCode::UNAUTHORIZED, "auth.required"))?;
    Ok(Json(state.auth.step_up(&token, &user, body).await?))
}

async fn step_up_end(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Response> {
    require_csrf(&headers)?;
    let _ = require_user(&state, &jar).await?;
    if let Some(c) = jar.get(SESSION_COOKIE) {
        state.auth.end_step_up(c.value()).await?;
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// OIDC start: Nest redirects to the provider. Phase 1 returns 501 until settings are complete,
/// or 502-style codes matching Nest when discovery fails. Full flow uses `openidconnect` crate.
async fn oidc_start(State(state): State<AppState>) -> ApiResult<Response> {
    let oidc: Option<serde_json::Value> = sqlx::query_scalar(
        r#"select value from core.setting where section = 'oidc'"#,
    )
    .fetch_optional(&state.auth.db.pool)
    .await?;
    let Some(oidc) = oidc else {
        return Err(ForgaError::new(
            StatusCode::BAD_REQUEST,
            "auth.oidcIncomplete",
        ));
    };
    if !oidc
        .get("enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Err(ForgaError::new(StatusCode::BAD_REQUEST, "auth.oidcDisabled"));
    }
    if state.auth.config.public_url.is_none()
        && oidc
            .get("issuer")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .is_empty()
    {
        return Err(ForgaError::new(
            StatusCode::BAD_REQUEST,
            "auth.oidcNoPublicUrl",
        ));
    }
    // Full redirect implementation follows Nest oidc.ts (discovery + authorize URL).
    // Until wired, refuse with a stable code so contract tests can assert behaviour.
    Err(ForgaError::new(
        StatusCode::BAD_GATEWAY,
        "auth.oidcDiscoveryFailed",
    ))
}

async fn oidc_callback() -> Redirect {
    Redirect::temporary("/login?oidc=pending")
}

async fn require_user(state: &AppState, jar: &CookieJar) -> ApiResult<AuthedUser> {
    let token = jar
        .get(SESSION_COOKIE)
        .map(|c| c.value().to_string())
        .ok_or_else(|| ForgaError::new(StatusCode::UNAUTHORIZED, "auth.required"))?;
    state
        .auth
        .user_from_session(&token)
        .await?
        .ok_or_else(|| ForgaError::new(StatusCode::UNAUTHORIZED, "auth.required"))
}

fn set_session_cookie(
    jar: CookieJar,
    config: &Config,
    token: &str,
    persistent: bool,
) -> CookieJar {
    let mut cookie = Cookie::build((SESSION_COOKIE, token.to_string()))
        .http_only(true)
        .same_site(SameSite::Lax)
        .path("/")
        .secure(config.secure_cookies)
        .build();
    if persistent {
        cookie.set_max_age(cookie::time::Duration::days(14));
    }
    jar.add(cookie)
}

fn client_ip(headers: &HeaderMap, config: &Config) -> Option<String> {
    if config.trust_proxy.is_some() {
        headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .map(|s| s.trim().to_string())
    } else {
        None
    }
}

fn require_csrf(headers: &HeaderMap) -> ApiResult<()> {
    if headers.get("x-forga").and_then(|v| v.to_str().ok()) == Some("1") {
        return Ok(());
    }
    Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.csrf"))
}

#[allow(dead_code)]
fn _unused_ok() -> OkResponse {
    OkResponse {
        ok: true,
        persistent: None,
    }
}

#[allow(dead_code)]
fn _header_set() -> header::HeaderName {
    header::SET_COOKIE
}
