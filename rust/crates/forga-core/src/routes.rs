//! HTTP routes for core auth: setup, login, session, step-up, OIDC and impersonation.

use std::sync::Arc;

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use uuid::Uuid;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use forga_contracts::{LoginRequest, OkResponse, SetupRequest, StepUpRequest};
use tower_http::trace::TraceLayer;

use crate::auth::{AuthState, AuthedUser, SessionOrigin, ORIGINAL_SESSION_COOKIE, SESSION_COOKIE};
use crate::guard::{require_csrf_for, idle_seconds, require_permission};
use crate::history::{self, HistoryActor};
use crate::oidc::{
    Completed, OidcState, StepUpTarget, PENDING_COOKIE, PENDING_COOKIE_PATH, PENDING_SECONDS,
};
use crate::config::Config;
use crate::db::Db;
use crate::error::{ApiResult, ForgaError};

const USER: &str = "core.user";
const USER_HIDDEN: &[&str] = &["passwordHash"];

#[derive(Clone)]
pub struct AppState {
    pub auth: AuthState,
    pub oidc: Arc<OidcState>,
}

pub fn router(db: Db, config: Config) -> Router {
    let state = AppState {
        auth: AuthState {
            db,
            config: Arc::new(config),
        },
        oidc: Arc::new(OidcState::new()),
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
        .route("/api/core/oidc/link", post(oidc_link))
        .route("/api/core/oidc/step-up", post(oidc_step_up))
        .route("/api/core/settings/oidc/test", post(oidc_test))
        .route("/api/core/users/{id}/oidc", delete(oidc_unlink))
        .route("/api/core/users/{id}/impersonate", post(impersonate))
        .route("/api/core/impersonation/end", post(impersonation_end))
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
    let (ip, user_agent) = session_origin_owned(&headers, &state.auth.config);
    let origin = SessionOrigin {
        ip: ip.as_deref(),
        user_agent: user_agent.as_deref(),
    };
    let (token, body) = state.auth.setup(body, origin).await?;
    let jar = set_session_cookie(jar, &state.auth.config, &token, false);
    Ok((jar, Json(body)).into_response())
}

async fn login(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(raw): Json<serde_json::Value>,
) -> ApiResult<Response> {
    require_csrf(&headers)?;
    // Zod reports every missing or wrongly typed field, not only the first one.
    let mut issues = Vec::new();
    for field in ["username", "password"] {
        match raw.get(field) {
            Some(serde_json::Value::String(_)) => {}
            other => {
                let received = match other {
                    None => "undefined",
                    Some(serde_json::Value::Null) => "null",
                    Some(serde_json::Value::Bool(_)) => "boolean",
                    Some(serde_json::Value::Number(_)) => "number",
                    Some(serde_json::Value::Array(_)) => "array",
                    Some(_) => "object",
                };
                issues.push(serde_json::json!({
                    "path": field,
                    "code": "invalid_type",
                    "message": format!("Invalid input: expected string, received {received}"),
                }));
            }
        }
    }
    if !issues.is_empty() {
        return Err(crate::error::validation_failed(serde_json::Value::Array(issues)));
    }
    let body: LoginRequest = serde_json::from_value(raw)
        .map_err(|_| ForgaError::new(StatusCode::BAD_REQUEST, "validation.failed"))?;
    if body.username.trim().is_empty() || body.password.is_empty() {
        return Err(ForgaError::new(
            StatusCode::BAD_REQUEST,
            "validation.failed",
        ));
    }
    let (ip, user_agent) = session_origin_owned(&headers, &state.auth.config);
    let origin = SessionOrigin {
        ip: ip.as_deref(),
        user_agent: user_agent.as_deref(),
    };
    let (token, body) = state.auth.login(body, origin).await?;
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

async fn session(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    let user = require_user(&state, &jar, &headers).await?;
    Ok(Json(state.auth.session_response(&user).await?))
}

async fn step_up_check(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let user = require_user(&state, &jar, &headers).await?;
    // Nest `MfaController.check`: 204 while MFA is off or the session is already elevated.
    if !state.auth.mfa_enabled().await? || user.elevated_until.is_some() {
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
    let user = require_user(&state, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    // Nest `MfaService.stepUp`: session only (API tokens cannot elevate).
    if user.via_token || user.session_id.is_none() {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.sessionRequired"));
    }
    let token = jar
        .get(SESSION_COOKIE)
        .map(|c| c.value().to_string())
        .ok_or_else(|| ForgaError::new(StatusCode::FORBIDDEN, "auth.sessionRequired"))?;
    Ok(Json(state.auth.step_up(&token, &user, body).await?))
}

async fn step_up_end(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let user = require_user(&state, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    if let Some(c) = jar.get(SESSION_COOKIE) {
        state.auth.end_step_up(c.value()).await?;
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// A `302 Found` redirect like Express `res.redirect`.
fn found(location: &str) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, location.to_string())]).into_response()
}

fn pending_cookie(config: &Config, id: &str) -> Cookie<'static> {
    Cookie::build((PENDING_COOKIE, id.to_string()))
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(config.secure_cookies)
        .path(PENDING_COOKIE_PATH)
        .max_age(cookie::time::Duration::seconds(PENDING_SECONDS as i64))
        .build()
}

/// Redirects to the provider (Nest `GET /core/oidc/start`); problems come back as `/?oidcError=<code>`.
async fn oidc_start(State(state): State<AppState>, jar: CookieJar) -> ApiResult<Response> {
    let started = match state.oidc.start(&state.auth, None, None).await {
        Ok(started) => started,
        Err(_) => return Ok(found("/?oidcError=auth.oidcDiscoveryFailed")),
    };
    let Some((url, id)) = started else {
        return Ok(found("/?oidcError=auth.oidcDisabled"));
    };
    let jar = jar.add(pending_cookie(&state.auth.config, &id));
    Ok((jar, found(&url)).into_response())
}

/// Links the own account with the provider account (a POST with the CSRF header; the UI opens the returned URL).
async fn oidc_link(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let user = require_user(&state, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    if user.impersonator.is_some() {
        return Err(ForgaError::new(
            StatusCode::FORBIDDEN,
            "auth.impersonationNotAllowed",
        ));
    }
    let started = state
        .oidc
        .start(&state.auth, Some(user.id), None)
        .await
        .map_err(|_| ForgaError::new(StatusCode::BAD_GATEWAY, "auth.oidcDiscoveryFailed"))?;
    let Some((url, id)) = started else {
        return Err(ForgaError::new(StatusCode::BAD_REQUEST, "auth.oidcDisabled"));
    };
    let jar = jar.add(pending_cookie(&state.auth.config, &id));
    Ok((StatusCode::OK, jar, Json(serde_json::json!({ "url": url }))).into_response())
}

/// Step-up "confirm at the provider" (setting `oidc.stepUpViaProvider`): a new sign-in at the provider with a second
/// factor confirms the current session.
async fn oidc_step_up(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    body: Option<Json<serde_json::Value>>,
) -> ApiResult<Response> {
    let user = require_user(&state, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    let Some(session_id) = user.session_id.clone() else {
        return Err(ForgaError::new(
            StatusCode::FORBIDDEN,
            "auth.impersonationNotAllowed",
        ));
    };
    if user.impersonator.is_some() {
        return Err(ForgaError::new(
            StatusCode::FORBIDDEN,
            "auth.impersonationNotAllowed",
        ));
    }
    // Only a path of this site (`/^\/(?!\/)/`), never another address.
    let return_to = body
        .as_ref()
        .and_then(|b| b.get("returnTo"))
        .and_then(|v| v.as_str())
        .filter(|p| p.starts_with('/') && !p.starts_with("//"))
        .unwrap_or("/")
        .to_string();
    let target = StepUpTarget {
        user_id: user.id,
        session_id,
        return_to,
    };
    let started = state
        .oidc
        .start(&state.auth, None, Some(target))
        .await
        .map_err(|_| ForgaError::new(StatusCode::BAD_GATEWAY, "auth.oidcDiscoveryFailed"))?;
    let Some((url, id)) = started else {
        return Err(ForgaError::new(
            StatusCode::BAD_REQUEST,
            "auth.oidcStepUpDisabled",
        ));
    };
    let jar = jar.add(pending_cookie(&state.auth.config, &id));
    Ok((StatusCode::OK, jar, Json(serde_json::json!({ "url": url }))).into_response())
}

/// Checks the stored settings against the provider (discovery), for the settings page
/// (Nest `POST /core/settings/oidc/test`).
async fn oidc_test(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    let user = require_user(&state, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&state.auth, &user, "core.settings.manage").await?;
    let (issuer, redirect_uri) = state.oidc.test(&state.auth).await?;
    Ok(Json(serde_json::json!({
        "issuer": issuer,
        "redirectUri": redirect_uri,
    })))
}

/// Removes the link to the OIDC account (Nest `DELETE /core/users/:id/oidc`).
async fn oidc_unlink(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = require_user(&state, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&state.auth, &user, "core.users.manage").await?;
    let target_id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let exists: Option<Uuid> =
        sqlx::query_scalar(r#"select id from core."user" where id = $1"#)
            .bind(target_id)
            .fetch_optional(&state.auth.db.pool)
            .await?;
    if exists.is_none() {
        return Err(ForgaError::not_found());
    }
    state.auth.assert_may_manage(&user, target_id).await?;
    // Nest `OidcController.unlink`: assign + flush → HistorySubscriber on `User.oidcSubject`.
    let actor = HistoryActor::from(&user);
    let mut tx = state.auth.db.pool.begin().await?;
    let before = history::load_fields(&mut *tx, USER, target_id, &[], USER_HIDDEN)
        .await?
        .unwrap_or_default();
    sqlx::query(r#"update core."user" set oidc_subject = null where id = $1"#)
        .bind(target_id)
        .execute(&mut *tx)
        .await?;
    if history::record_updated_skipping(
        &mut *tx,
        &actor,
        USER,
        target_id,
        None,
        &before,
        &[],
        USER_HIDDEN,
    )
    .await?
    {
        history::bump_version(&mut *tx, USER, target_id).await?;
    }
    tx.commit().await?;
    state
        .auth
        .audit(
            "users.oidc-unlinked",
            serde_json::json!({ "userId": target_id.to_string() }),
            Some(user.id),
            user.impersonator.as_ref().map(|i| i.id),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The provider returns here; on success the session cookie is set and the app opens (Nest `GET /core/oidc/callback`).
async fn oidc_callback(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let id = jar.get(PENDING_COOKIE).map(|c| c.value().to_string());
    let jar = jar.remove(Cookie::build((PENDING_COOKIE, "")).path(PENDING_COOKIE_PATH));
    let auth = &state.auth;
    let completed = match state.oidc.complete(auth, id.as_deref(), &query).await {
        Ok(completed) => completed,
        Err(code) => return oidc_error(&state, jar, &code).await,
    };
    match completed {
        Completed::StepUp {
            target,
            elevated_until,
        } => {
            let confirmed = sqlx::query(
                r#"update core.session set elevated_until = $1
                   where id = $2 and user_id = $3 and impersonator_id is null"#,
            )
            .bind(elevated_until)
            .bind(&target.session_id)
            .bind(target.user_id)
            .execute(&auth.db.pool)
            .await?
            .rows_affected();
            if confirmed == 0 {
                return Ok((jar, found("/?oidcError=auth.oidcExpired")).into_response());
            }
            auth.audit(
                "auth.step-up",
                serde_json::json!({ "factor": "oidc" }),
                Some(target.user_id),
                None,
            )
            .await?;
            Ok((jar, found(&target.return_to)).into_response())
        }
        Completed::Linked { user_id } => {
            auth.audit(
                "users.oidc-linked",
                serde_json::json!({ "userId": user_id.to_string() }),
                Some(user_id),
                None,
            )
            .await?;
            Ok((jar, found("/profile?oidcLinked=1")).into_response())
        }
        Completed::SignIn {
            user_id,
            elevated_until,
        } => {
            // A second factor at the provider (`amr`) confirms the session until `auth_time` + 30 minutes.
            let (ip, user_agent) = session_origin_owned(&headers, &auth.config);
            let origin = SessionOrigin {
                ip: ip.as_deref(),
                user_agent: user_agent.as_deref(),
            };
            let token = auth.open_session(user_id, false, elevated_until, origin).await?;
            let details = if elevated_until.is_some() {
                serde_json::json!({ "via": "oidc", "stepUp": "provider" })
            } else {
                serde_json::json!({ "via": "oidc" })
            };
            auth.audit("auth.login", details, Some(user_id), None).await?;
            let jar = set_session_cookie(jar, &auth.config, &token, false);
            Ok((jar, found("/")).into_response())
        }
    }
}

async fn oidc_error(state: &AppState, jar: CookieJar, code: &str) -> ApiResult<Response> {
    state
        .auth
        .audit("auth.oidc-failed", serde_json::json!({ "code": code }), None, None)
        .await?;
    // Codes are plain ASCII (`auth.oidcExpired`); no escaping needed.
    Ok((jar, found(&format!("/?oidcError={code}"))).into_response())
}

/// Acts as another user; the own session is kept in a second cookie and restored at the end (Nest `impersonate`).
async fn impersonate(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> ApiResult<Response> {
    let user = require_user(&state, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&state.auth, &user, "core.users.impersonate").await?;
    let reason = body
        .get("reason")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if reason.chars().count() < 3 {
        return Err(crate::validate::invalid("reason", "Too small: expected string to have >=3 characters"));
    }
    let target_id = Uuid::parse_str(&id)
        .map_err(|_| ForgaError::new(StatusCode::NOT_FOUND, "auth.impersonationUnknownUser"))?;
    let own = jar
        .get(SESSION_COOKIE)
        .map(|c| c.value().to_string())
        .ok_or_else(|| ForgaError::new(StatusCode::FORBIDDEN, "auth.impersonationNeedsSession"))?;
    let token = state.auth.impersonate(&user, target_id, reason).await?;
    // Nest `Impersonations.notify`: e-mail to the user; failures never stop the impersonation.
    if let Ok(target_id) = Uuid::parse_str(&id) {
        crate::mail::notify_impersonation(&state.auth, target_id, &user.display_name, reason).await;
    }
    let config = &state.auth.config;
    let original = Cookie::build((ORIGINAL_SESSION_COOKIE, own))
        .http_only(true)
        .same_site(SameSite::Lax)
        .path("/")
        .secure(config.secure_cookies)
        .build();
    let jar = set_session_cookie(jar.add(original), config, &token, false);
    Ok((jar, Json(OkResponse { ok: true, persistent: None })).into_response())
}

/// Ends the impersonation; the administrator continues with the original session.
async fn impersonation_end(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let user = require_user(&state, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    let current = jar
        .get(SESSION_COOKIE)
        .map(|c| c.value().to_string())
        .unwrap_or_default();
    state.auth.end_impersonation(&current, &user).await?;
    let original = jar.get(ORIGINAL_SESSION_COOKIE).map(|c| c.value().to_string());
    let config = &state.auth.config;
    let jar = match original {
        Some(token) => {
            let persistent = state
                .auth
                .user_from_session(&token)
                .await?
                .map(|u| u.session_persistent)
                .unwrap_or(false);
            set_session_cookie(jar, config, &token, persistent)
        }
        None => jar.remove(Cookie::build((SESSION_COOKIE, "")).path("/")),
    };
    let jar = jar.remove(Cookie::build((ORIGINAL_SESSION_COOKIE, "")).path("/"));
    Ok((jar, Json(OkResponse { ok: true, persistent: None })).into_response())
}

async fn require_user(
    state: &AppState,
    jar: &CookieJar,
    headers: &HeaderMap,
) -> ApiResult<AuthedUser> {
    let token = jar
        .get(SESSION_COOKIE)
        .map(|c| c.value().to_string())
        .ok_or_else(|| ForgaError::new(StatusCode::UNAUTHORIZED, "auth.required"))?;
    // Seconds since the last input in the browser; polling requests do not keep the session alive.
    state
        .auth
        .user_from_session_idle(&token, idle_seconds(headers))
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

fn client_user_agent(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

/// Nest `AuthController.origin`: client IP (when the proxy is trusted) and User-Agent.
fn session_origin_owned(headers: &HeaderMap, config: &Config) -> (Option<String>, Option<String>) {
    (client_ip(headers, config), client_user_agent(headers))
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
