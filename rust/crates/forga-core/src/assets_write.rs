//! Brigade assets write + SMTP test (Nest `settings/assets.ts`).

use axum::extract::{Multipart, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use serde_json::{json, Value};

use crate::auth::AuthState;
use crate::error::{ApiResult, ForgaError};
use crate::guard::{require_csrf_for, require_permission, require_user};
use crate::mail::{self, Mail};

const SETTINGS_MANAGE: &str = "core.settings.manage";
const USERS_MANAGE: &str = "core.users.manage";
const ASSET_KEYS: [&str; 2] = ["logo", "letterhead"];
const TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/svg+xml"];
const MAX_SIZE: usize = 2 * 1024 * 1024;

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/assets/{key}", put(upload).delete(remove))
        .route("/api/core/settings/smtp/test", post(smtp_test))
        .route("/api/core/settings/directory/test", post(directory_test))
        .route("/api/core/settings/directory/status", get(directory_status))
        .route("/api/core/settings/directory/lookup", post(directory_lookup))
        .with_state(auth)
}

fn matches_type(data: &[u8], content_type: &str) -> bool {
    match content_type {
        "image/png" => data.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
        "image/jpeg" => data.len() >= 3 && data[0] == 0xff && data[1] == 0xd8 && data[2] == 0xff,
        "image/webp" => {
            data.len() >= 12
                && &data[0..4] == b"RIFF"
                && &data[8..12] == b"WEBP"
        }
        "image/svg+xml" => {
            let head = String::from_utf8_lossy(&data[..data.len().min(4096)]);
            head.to_ascii_lowercase().contains("<svg")
        }
        _ => false,
    }
}

fn asset_key(key: &str) -> ApiResult<&str> {
    if ASSET_KEYS.contains(&key) {
        Ok(key)
    } else {
        Err(ForgaError::not_found())
    }
}

async fn upload(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(key): Path<String>,
    mut multipart: Multipart,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, SETTINGS_MANAGE).await?;
    let key = asset_key(&key)?.to_string();

    let mut content_type: Option<String> = None;
    let mut data: Option<Vec<u8>> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|_| ForgaError::bad_request("imports.fileMissing"))?
    {
        if field.name() != Some("file") {
            continue;
        }
        content_type = field.content_type().map(|s| s.to_string());
        data = Some(
            field
                .bytes()
                .await
                .map_err(|_| ForgaError::bad_request("imports.fileMissing"))?
                .to_vec(),
        );
    }
    let (Some(mime), Some(bytes)) = (content_type, data) else {
        return Err(ForgaError::bad_request("imports.fileMissing"));
    };
    if bytes.len() > MAX_SIZE {
        return Err(ForgaError::bad_request("settings.imageType"));
    }
    if !TYPES.contains(&mime.as_str()) || !matches_type(&bytes, &mime) {
        return Err(ForgaError::bad_request("settings.imageType"));
    }

    sqlx::query(
        r#"insert into core.brigade_asset (key, content_type, data, updated_at)
           values ($1, $2, $3, now())
           on conflict (key) do update set content_type = excluded.content_type,
             data = excluded.data, updated_at = excluded.updated_at"#,
    )
    .bind(&key)
    .bind(&mime)
    .bind(&bytes)
    .execute(&auth.db.pool)
    .await?;
    auth.audit(
        "settings.asset-uploaded",
        json!({ "key": key, "size": bytes.len() }),
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok(Json(json!({ "ok": true })))
}

async fn remove(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, SETTINGS_MANAGE).await?;
    let key = asset_key(&key)?.to_string();
    sqlx::query("delete from core.brigade_asset where key = $1")
        .bind(&key)
        .execute(&auth.db.pool)
        .await?;
    auth.audit(
        "settings.asset-removed",
        json!({ "key": key }),
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn smtp_test(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, SETTINGS_MANAGE).await?;
    let email = user
        .email
        .clone()
        .filter(|e| !e.is_empty())
        .ok_or_else(|| ForgaError::bad_request("mail.noRecipient"))?;
    mail::send_mail(
        &auth.db.pool,
        &auth.config,
        &Mail::text(
            &email,
            "f.orga: Test-E-Mail",
            "Der E-Mail-Versand von f.orga funktioniert. / Sending e-mail from f.orga works.",
        ),
    )
    .await?;
    Ok(Json(json!({ "to": email })))
}

/// Test of the directory (Active Directory) settings as they are saved: connect, bind the service account and
/// search the base. Only in the Rust backend. The answer names the server and whether the connection is
/// encrypted; the failures are codes the page translates.
async fn directory_test(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    use crate::directory::{test_connection, DirectoryError};
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, SETTINGS_MANAGE).await?;
    let settings = auth.directory_settings().await?;
    match test_connection(&settings).await {
        Ok(report) => Ok(Json(json!({
            "server": report.server,
            "secure": report.secure,
            "serviceAccount": report.service_account,
            "usersFound": report.users_found,
        }))),
        Err(DirectoryError::Misconfigured(code)) => {
            // `directory.…` codes of the settings; other details stay in the server log.
            let code = if code.starts_with("directory.") { code } else { "directory.misconfigured".to_string() };
            Err(ForgaError::bad_request(code))
        }
        Err(DirectoryError::Unreachable(detail)) => {
            tracing::warn!("Directory test: {detail}");
            Err(ForgaError::new(StatusCode::BAD_GATEWAY, "directory.unreachable").with_params(json!({ "detail": detail })))
        }
        Err(other) => Err(ForgaError::bad_request(format!("directory.{}", other.key()))),
    }
}

/// Whether the directory (Active Directory) can be offered when an account is created, without the settings
/// themselves (those need `core.settings.manage`): for those who manage users or settings. Only in the Rust backend
/// (another backend answers 404 and the page hides the option).
async fn directory_status(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    if require_permission(&auth, &user, USERS_MANAGE).await.is_err() {
        require_permission(&auth, &user, SETTINGS_MANAGE).await?;
    }
    let settings = auth.directory_settings().await?;
    Ok(Json(json!({
        "available": true,
        "enabled": settings.enabled,
        "usable": settings.usable(),
        "problems": settings.problems(),
        "mode": if settings.mode == crate::directory::Mode::AllUnprivileged { "all" } else { "listed" },
        "serviceAccount": !settings.bind_dn.is_empty(),
        "groupSet": !settings.group_dn.is_empty(),
        "domain": settings.domain,
        "upnSuffix": settings.upn_suffix,
    })))
}

/// Looks an account up in the directory for the administrator who creates an f.orga account from it: with the
/// service account, never with a password of the account. Limited per administrator.
async fn directory_lookup(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    use crate::directory::{lookup, parse_login_name, DirectoryError};
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, USERS_MANAGE).await?;
    let rule = crate::rate_limits::RateLimitRule { limit: 30, window_ms: 60_000, block_ms: Some(60_000) };
    if !crate::rate_limits::hit(&auth.db, "directory.lookup", &user.id.to_string(), &rule).await? {
        return Err(ForgaError::new(StatusCode::TOO_MANY_REQUESTS, "directory.lookupLimited"));
    }
    let typed = body.get("username").and_then(Value::as_str).unwrap_or("");
    let login = parse_login_name(typed).ok_or_else(|| ForgaError::bad_request("directory.invalidName"))?;
    let settings = auth.directory_settings().await?;
    if !settings.usable() {
        return Err(ForgaError::bad_request("users.directoryUnavailable"));
    }
    // A name of another domain is not looked up (the same rule as at sign-in).
    if let Some(domain) = &login.domain {
        if !settings.domain.is_empty() && !domain.eq_ignore_ascii_case(&settings.domain) {
            return Err(ForgaError::bad_request("directory.otherDomain"));
        }
    }
    if let (Some(upn), false) = (&login.upn, settings.upn_suffix.is_empty()) {
        let suffix = upn.rsplit_once('@').map(|(_, s)| s).unwrap_or("");
        if !suffix.eq_ignore_ascii_case(&settings.upn_suffix) {
            return Err(ForgaError::bad_request("directory.otherDomain"));
        }
    }
    match lookup(&settings, &login).await {
        Ok(report) => Ok(Json(json!({
            "found": report.found,
            "username": report.sam_account_name,
            "userPrincipalName": report.user_principal_name,
            "email": report.mail,
            "displayName": report.display_name,
            "disabled": report.disabled,
            "inGroup": report.in_group,
        }))),
        Err(DirectoryError::Misconfigured(code)) => {
            let code = if code.starts_with("directory.") { code } else { "directory.misconfigured".to_string() };
            Err(ForgaError::bad_request(code))
        }
        Err(DirectoryError::Unreachable(detail)) => {
            tracing::warn!("Directory lookup: {detail}");
            Err(ForgaError::new(StatusCode::BAD_GATEWAY, "directory.unreachable"))
        }
        Err(other) => Err(ForgaError::bad_request(format!("directory.{}", other.key()))),
    }
}
