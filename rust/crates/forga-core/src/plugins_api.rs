//! Plugin packages API (Nest `plugins/plugins.controller.ts`).
//!
//! Rust deploy currently has no plugin directory; list reports `enabled: false`.
//! Upload/remove return Nest-compatible errors (`plugins.disabled`).

use axum::extract::{Multipart, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use serde_json::{json, Value};

use crate::auth::AuthState;
use crate::error::{ApiResult, ForgaError};
use crate::guard::{require_csrf_for, require_permission, require_user};

const MODULES_MANAGE: &str = "core.modules.manage";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/plugins", get(list).post(upload))
        .route("/api/core/plugins/{id}", delete(remove))
        .with_state(auth)
}

async fn list(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, MODULES_MANAGE).await?;
    Ok(Json(json!({
        "enabled": false,
        "allowUnsigned": false,
        "trustedKeys": [],
        "plugins": [],
    })))
}

async fn upload(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, MODULES_MANAGE).await?;
    let mut found = false;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|_| ForgaError::bad_request("imports.fileMissing"))?
    {
        if field.name() == Some("file") {
            let _ = field
                .bytes()
                .await
                .map_err(|_| ForgaError::bad_request("imports.fileMissing"))?;
            found = true;
            break;
        }
    }
    if !found {
        return Err(ForgaError::bad_request("imports.fileMissing"));
    }
    Err(ForgaError::bad_request("plugins.disabled"))
}

async fn remove(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(_id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, MODULES_MANAGE).await?;
    Err(ForgaError::not_found())
}
