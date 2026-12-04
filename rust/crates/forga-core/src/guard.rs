//! Auth helpers for module routes (session + permission / step-up).

use axum::http::{HeaderMap, StatusCode};
use axum_extra::extract::CookieJar;

use crate::auth::{is_step_up_permission, AuthState, AuthedUser, IDLE_HEADER, SESSION_COOKIE};
use crate::error::{ApiResult, ForgaError};

pub fn require_csrf(headers: &HeaderMap) -> ApiResult<()> {
    if headers.get("x-forga").and_then(|v| v.to_str().ok()) == Some("1") {
        return Ok(());
    }
    Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.csrf"))
}

/// Nest CSRF: browser mutations need `x-forga: 1`; API tokens (`via === 'token'`) do not.
pub fn require_csrf_for(user: &AuthedUser, headers: &HeaderMap) -> ApiResult<()> {
    if user.via_token {
        return Ok(());
    }
    require_csrf(headers)
}

/// Seconds since the last browser input (`x-forga-idle`), same parse as Nest `AuthGuard`.
pub fn idle_seconds(headers: &HeaderMap) -> Option<i64> {
    headers
        .get(IDLE_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v as i64)
}

fn client_ip(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| headers.get("x-real-ip").and_then(|v| v.to_str().ok()))
}

/// Nest `AuthGuard.authenticate`: Bearer API token first, else session cookie.
pub async fn require_user(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    if let Some(header) = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if let Some(token) = header.strip_prefix("Bearer ") {
            if let Some(user) = auth.user_from_api_token(token.trim(), client_ip(headers)).await? {
                return Ok(user);
            }
            return Err(ForgaError::new(StatusCode::UNAUTHORIZED, "auth.required"));
        }
    }
    let token = jar
        .get(SESSION_COOKIE)
        .map(|c| c.value().to_string())
        .ok_or_else(|| ForgaError::new(StatusCode::UNAUTHORIZED, "auth.required"))?;
    auth.user_from_session_idle(&token, idle_seconds(headers))
        .await?
        .ok_or_else(|| ForgaError::new(StatusCode::UNAUTHORIZED, "auth.required"))
}

/// Nest `RequirePermissions`: missing grant → forbidden; step-up locked → `auth.stepUpRequired`.
pub async fn require_permission(
    auth: &AuthState,
    user: &AuthedUser,
    permission: &str,
) -> ApiResult<()> {
    if AuthState::can(user, permission) {
        return Ok(());
    }
    if auth.step_up_blocks(user, permission).await? {
        return Err(
            ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired")
                .with_enrolled(user.mfa_enrolled),
        );
    }
    let _ = is_step_up_permission(permission);
    Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden"))
}
