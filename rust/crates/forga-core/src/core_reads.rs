//! Core reads and own-session management the web shell needs (Nest `UsersController` / `RolesController` /
//! `MySessionsController` / `BrigadeAssetsController` / `SettingsController` reads):
//!
//! `GET /api/core/users`, `GET /api/core/users/{id}`, `GET /api/core/roles`, `GET /api/core/me/sessions`,
//! `DELETE /api/core/me/sessions/{id}`, `POST /api/core/me/sessions/end-others`,
//! `GET /api/core/me/impersonations`, `GET /api/core/assets/{key}`, `GET|PUT /api/core/settings/{section}`.
//!
//! `GET /settings/{section}` merges Nest Zod schema defaults (`settings_defaults`), strips secret fields, and gates
//! manager-only sections like Nest. `PUT` runs Nest-parity Zod write validation (`settings_defaults::parse`), keeps
//! empty secret fields, rejects dedicated-endpoint sections, and notifies `settings_change` listeners (privacy notice).
//! `security.mfaEnabled` still defaults to false.

use std::collections::{HashMap, HashSet};

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::auth::{is_step_up_permission, AuthState, AuthedUser};
use crate::error::{validation_failed, ApiResult, ForgaError};
use crate::guard::{require_csrf_for, require_permission, require_user};
use crate::history::HistoryActor;
use crate::settings_change;
use crate::settings_defaults;

const USERS_MANAGE: &str = "core.users.manage";
const ROLES_MANAGE: &str = "core.roles.manage";
const SETTINGS_MANAGE: &str = "core.settings.manage";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/users", get(list_users))
        .route("/api/core/users/{id}", get(get_user))
        .route("/api/core/roles", get(list_roles))
        .route("/api/core/me/sessions", get(my_sessions))
        .route("/api/core/me/sessions/end-others", post(end_other_sessions))
        .route("/api/core/me/sessions/{id}", delete(end_session))
        .route("/api/core/me/impersonations", get(my_impersonations))
        .route("/api/core/assets/{key}", get(asset))
        .route("/api/core/settings/{section}", get(setting).put(put_setting))
        .with_state(auth)
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Nest `user.denied([...])`: the permissions of which one is needed.
fn denied(permissions: &[&str]) -> ForgaError {
    let mut error = ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden");
    error.body.permissions = Some(permissions.iter().map(|p| p.to_string()).collect());
    error
}

/// One of several permissions; a grant locked behind step-up answers `auth.stepUpRequired`.
async fn require_any(auth: &AuthState, user: &AuthedUser, permissions: &[&str]) -> ApiResult<()> {
    if permissions.iter().any(|p| AuthState::can(user, p)) {
        return Ok(());
    }
    for permission in permissions {
        if auth.step_up_blocks(user, permission).await? {
            return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled));
        }
    }
    Err(denied(permissions))
}

// ----- users -----

/// `User` DTO of a row of `core."user"` plus its role assignments.
pub async fn user_dtos(auth: &AuthState, only: Option<Uuid>) -> ApiResult<Vec<Value>> {
    let pool = &auth.db.pool;
    let rows = sqlx::query(
        r#"select id, username, display_name, email, person_id, language, receive_digest, active, technical,
                  last_login, locked_at, oidc_subject, password_hash is not null as password_set, version
           from core."user"
           where technical = false and ($1::uuid is null or id = $1)
           order by display_name"#,
    )
    .bind(only)
    .fetch_all(pool)
    .await?;
    let mut roles: HashMap<Uuid, Vec<Value>> = HashMap::new();
    for row in sqlx::query(
        r#"select a.user_id, a.role_id, a.department_id
           from core.role_assignment a
           join core."user" u on u.id = a.user_id
           where u.technical = false and ($1::uuid is null or a.user_id = $1)"#,
    )
    .bind(only)
    .fetch_all(pool)
    .await?
    {
        roles.entry(row.get("user_id")).or_default().push(json!({
            "roleId": row.get::<Uuid, _>("role_id").to_string(),
            "departmentId": row.get::<Option<String>, _>("department_id"),
        }));
    }
    let enrolled: HashSet<Uuid> = sqlx::query_scalar("select user_id from core.user_mfa where confirmed_at is not null")
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
    let mfa_enabled = auth.security_settings().await?.mfa_enabled;
    // Active Directory (Rust only): the page marks accounts the directory verifies. Without a usable directory the
    // DTO has exactly the fields of the Nest server.
    let directory = auth.directory_settings().await?;
    let directory_usable = directory.usable();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let id: Uuid = row.get("id");
        let held = if mfa_enabled || directory_usable { Some(auth.held_permissions(id).await?) } else { None };
        let needed = mfa_enabled && held.as_ref().is_some_and(|h| h.keys().any(|p| is_step_up_permission(p)));
        let active: bool = row.get("active");
        let locked_at: Option<DateTime<Utc>> = row.get("locked_at");
        out.push(json!({
            "id": id.to_string(),
            "username": row.get::<String, _>("username"),
            "displayName": row.get::<String, _>("display_name"),
            "email": row.get::<Option<String>, _>("email"),
            "personId": row.get::<Option<String>, _>("person_id"),
            "language": row.get::<String, _>("language"),
            "receiveDigest": row.get::<bool, _>("receive_digest"),
            "active": active,
            "technical": row.get::<bool, _>("technical"),
            "lastLogin": row.get::<Option<DateTime<Utc>>, _>("last_login").map(iso),
            "lockedAt": if active { None } else { locked_at.map(iso) },
            "oidcLinked": row.get::<Option<String>, _>("oidc_subject").is_some(),
            "passwordSet": row.get::<bool, _>("password_set"),
            "mfaEnrolled": enrolled.contains(&id),
            "mfaNeeded": needed,
            "roles": roles.remove(&id).unwrap_or_default(),
            "version": row.get::<i32, _>("version"),
        }));
        // The directory is set up but not usable (switched off or incomplete): the page tells that the account is on the list.
        if !directory_usable && matches!(directory.mode, crate::directory::Mode::Listed) && directory.users.contains(&id) {
            if let Some(Value::Object(dto)) = out.last_mut() {
                dto.insert("directoryOff".into(), json!(true));
            }
        }
        if directory_usable {
            let excluded = held.as_ref().is_some_and(crate::oidc::is_administrator_account);
            if let Some(Value::Object(dto)) = out.last_mut() {
                dto.insert("directory".into(), json!(directory.binds_account(id, excluded)));
                dto.insert("directoryAllowed".into(), json!(!excluded));
            }
        }
    }
    Ok(out)
}

async fn list_users(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, USERS_MANAGE).await?;
    Ok(Json(Value::Array(user_dtos(&auth, None).await?)))
}

async fn get_user(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, USERS_MANAGE).await?;
    // Nest: no validation pipe on `:id`; an unknown or malformed id is simply not found.
    let id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    user_dtos(&auth, Some(id))
        .await?
        .into_iter()
        .next()
        .map(Json)
        .ok_or_else(ForgaError::not_found)
}

// ----- roles -----

/// Readable for role editing and for assigning roles to users (`core.roles.manage` or `core.users.manage`).
async fn list_roles(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_any(&auth, &user, &[ROLES_MANAGE, USERS_MANAGE]).await?;
    let rows = sqlx::query(
        r#"select id, template_key, name, description, permissions, permissions_all_departments, version
           from core.role order by lower(name->>'de'), id"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "templateKey": r.get::<Option<String>, _>("template_key"),
                "name": r.get::<Value, _>("name"),
                "description": r.get::<Value, _>("description"),
                "permissions": r.get::<Value, _>("permissions"),
                "permissionsAllDepartments": r.get::<Value, _>("permissions_all_departments"),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(Value::Array(items)))
}

// ----- own sessions ("Angemeldete Geräte") -----

/// Own sessions only, never during an impersonation.
fn assert_own(user: &AuthedUser) -> ApiResult<()> {
    if user.impersonator.is_some() {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.impersonationNotAllowed"));
    }
    Ok(())
}

async fn my_sessions(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    assert_own(&user)?;
    let rows = sqlx::query(
        r#"select id, ref, user_agent, address, created_at, last_activity_at, persistent
           from core.session
           where user_id = $1 and impersonator_id is null and expires_at > now()
           order by last_activity_at desc"#,
    )
    .bind(user.id)
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let id: String = r.get("id");
            json!({
                "id": r.get::<Uuid, _>("ref").to_string(),
                "browser": r.get::<Option<String>, _>("user_agent"),
                "address": r.get::<Option<String>, _>("address"),
                "createdAt": iso(r.get("created_at")),
                "lastActivityAt": iso(r.get("last_activity_at")),
                "persistent": r.get::<bool, _>("persistent"),
                "current": user.session_id.as_deref() == Some(id.as_str()),
            })
        })
        .collect();
    Ok(Json(Value::Array(items)))
}

async fn end_session(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    assert_own(&user)?;
    let reference = Uuid::parse_str(&id).map_err(|_| ForgaError::bad_request("validation.failed"))?;
    let session = sqlx::query(
        "select id, user_agent from core.session where ref = $1 and user_id = $2 and impersonator_id is null",
    )
    .bind(reference)
    .bind(user.id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "auth.sessionNotFound"))?;
    let session_id: String = session.get("id");
    if user.session_id.as_deref() == Some(session_id.as_str()) {
        return Err(ForgaError::bad_request("auth.sessionCurrent"));
    }
    sqlx::query("delete from core.session where id = $1")
        .bind(&session_id)
        .execute(&auth.db.pool)
        .await?;
    auth.audit(
        "auth.session-ended",
        json!({ "browser": session.get::<Option<String>, _>("user_agent") }),
        Some(user.id),
        None,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn end_other_sessions(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    assert_own(&user)?;
    let ended = sqlx::query("delete from core.session where user_id = $1 and impersonator_id is null and id <> $2")
        .bind(user.id)
        .bind(user.session_id.as_deref().unwrap_or(""))
        .execute(&auth.db.pool)
        .await?
        .rows_affected();
    // Ending all other sessions (e.g. after a loss) also ends the personal access tokens.
    crate::personal_tokens::revoke_all(&auth.db.pool, user.id).await?;
    auth.audit("auth.other-sessions-ended", json!({ "count": ended }), Some(user.id), None)
        .await?;
    Ok(Json(json!({ "ended": ended })))
}

/// An impersonation lasts at most an hour (Nest `IMPERSONATION_MS` / `Impersonations.of`).
const IMPERSONATION_MAX_MS: i64 = 60 * 60 * 1000;

/// "Anmeldungen als Sie" from the audit log (Nest `GET /core/me/impersonations`).
/// During an impersonation the administrator sees the list of the user being acted as.
async fn my_impersonations(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let target = user.id.to_string();
    let rows = sqlx::query(
        r#"select action, "timestamp", user_id, details
           from core.audit
           where action in ('auth.impersonation-started', 'auth.impersonation-ended')
             and details->>'targetId' = $1
           order by "timestamp" asc"#,
    )
    .bind(&target)
    .fetch_all(&auth.db.pool)
    .await?;

    let mut admin_ids: HashSet<Uuid> = HashSet::new();
    for row in &rows {
        if let Some(id) = row.get::<Option<String>, _>("user_id") {
            if let Ok(u) = Uuid::parse_str(&id) {
                admin_ids.insert(u);
            }
        }
    }
    let mut names: HashMap<Uuid, String> = HashMap::new();
    if !admin_ids.is_empty() {
        let ids: Vec<Uuid> = admin_ids.into_iter().collect();
        for row in sqlx::query(r#"select id, display_name from core."user" where id = any($1)"#)
            .bind(&ids)
            .fetch_all(&auth.db.pool)
            .await?
        {
            names.insert(row.get("id"), row.get("display_name"));
        }
    }

    struct Entry {
        action: String,
        timestamp: DateTime<Utc>,
        user_id: Option<String>,
        details: Value,
    }
    let entries: Vec<Entry> = rows
        .into_iter()
        .map(|r| Entry {
            action: r.get("action"),
            timestamp: r.get("timestamp"),
            user_id: r.get("user_id"),
            details: r.get("details"),
        })
        .collect();

    let now_ms = Utc::now().timestamp_millis();
    let mut result: Vec<Value> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        if entry.action != "auth.impersonation-started" {
            continue;
        }
        let start_ms = entry.timestamp.timestamp_millis();
        let end = entries[index + 1..].iter().find(|e| {
            e.user_id == entry.user_id
                && e.action == "auth.impersonation-ended"
                && e.timestamp.timestamp_millis() - start_ms <= IMPERSONATION_MAX_MS
        });
        let expired = now_ms - start_ms > IMPERSONATION_MAX_MS;
        let ended_at = if let Some(end) = end {
            Value::String(iso(end.timestamp))
        } else if expired {
            Value::String(iso(DateTime::<Utc>::from_timestamp_millis(start_ms + IMPERSONATION_MAX_MS)
                .unwrap_or(entry.timestamp)))
        } else {
            Value::Null
        };
        let administrator = entry
            .user_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
            .and_then(|id| names.get(&id).cloned())
            .or_else(|| {
                entry
                    .details
                    .get("actorName")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| "–".into());
        let reason = entry
            .details
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        result.push(json!({
            "startedAt": iso(entry.timestamp),
            "endedAt": ended_at,
            "administrator": administrator,
            "reason": reason,
        }));
    }
    result.reverse();
    Ok(Json(Value::Array(result)))
}

// ----- brigade assets (public, e.g. the coat of arms on the login page) -----

const ASSET_KEYS: [&str; 2] = ["logo", "letterhead"];

async fn asset(State(auth): State<AuthState>, Path(key): Path<String>) -> ApiResult<Response> {
    // Nest `assetKey()`: anything but the known keys is not found.
    if !ASSET_KEYS.contains(&key.as_str()) {
        return Err(ForgaError::not_found());
    }
    let row = sqlx::query("select content_type, data from core.brigade_asset where key = $1")
        .bind(&key)
        .fetch_optional(&auth.db.pool)
        .await?
        .ok_or_else(ForgaError::not_found)?;
    let content_type: String = row.get("content_type");
    let data: Vec<u8> = row.get("data");
    let mut response = Response::new(Body::from(data));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&content_type).unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; img-src data:; sandbox"),
    );
    Ok(response)
}

// ----- settings -----

/// Access rules of Nest `SettingsAccess` for the sections that restrict reading.
struct Access {
    managers_only: bool,
    managers: &'static [&'static str],
    manager_fields: &'static [&'static str],
}

fn access_of(section: &str) -> Access {
    match section {
        "smtp" | "oidc" | "directory" | "retention" | "reminders" | "security" => Access {
            managers_only: true,
            managers: &[SETTINGS_MANAGE],
            manager_fields: &[],
        },
        "mp-feuer.remembered" => Access {
            managers_only: true,
            managers: &[SETTINGS_MANAGE, "mp-feuer.settings.manage"],
            manager_fields: &[],
        },
        "backup.general" => Access {
            managers_only: true,
            managers: &[SETTINGS_MANAGE, "backup.settings.manage"],
            manager_fields: &[],
        },
        "privacy.contacts" | "privacy.texts" | "privacy.selfServiceAccess" | "privacy.activities" | "privacy.consents" => Access {
            managers_only: true,
            managers: &["privacy.manage"],
            manager_fields: &[],
        },
        "training.general" => Access {
            managers_only: false,
            managers: &[SETTINGS_MANAGE, "training.settings.manage"],
            manager_fields: &["feedToken"],
        },
        _ => Access {
            managers_only: false,
            managers: &[SETTINGS_MANAGE],
            manager_fields: &[],
        },
    }
}

/// Write-only fields never sent to the client (`SECRET_SETTING_FIELDS`).
fn secret_fields(section: &str) -> &'static [&'static str] {
    match section {
        "smtp" => &["password"],
        "oidc" => &["clientSecret"],
        "directory" => &["bindPassword"],
        "backup.general" => &["passphraseEncrypted"],
        _ => &[],
    }
}

/// May the user manage the settings section (history of the section follows the same rule, Nest `managerPermissions`).
pub fn may_manage_section(user: &AuthedUser, section: &str) -> bool {
    AuthState::can(user, SETTINGS_MANAGE) || is_manager(user, section, &access_of(section))
}

fn is_manager(user: &AuthedUser, section: &str, access: &Access) -> bool {
    let module = section.split_once('.').map(|(m, _)| m).filter(|m| *m != "core");
    access.managers.iter().any(|p| AuthState::can(user, p))
        || (access.managers == [SETTINGS_MANAGE]
            && module.is_some_and(|m| AuthState::can(user, &format!("{m}.settings.manage"))))
}

async fn setting(
    State(auth): State<AuthState>,
    jar: CookieJar, headers: HeaderMap,
    Path(section): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    if !settings_defaults::is_known_section(&section) {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "settings.unknownSection")
            .with_params(json!({ "section": section })));
    }
    let access = access_of(&section);
    let manager = is_manager(&user, &section, &access);
    if access.managers_only && !manager {
        let mut permissions: Vec<String> = access.managers.iter().map(|p| p.to_string()).collect();
        if access.managers == [SETTINGS_MANAGE] {
            if let Some((module, _)) = section.split_once('.').filter(|(m, _)| *m != "core") {
                permissions.push(format!("{module}.settings.manage"));
            }
        }
        for permission in &permissions {
            if auth.step_up_blocks(&user, permission).await? {
                return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled));
            }
        }
        let mut error = ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden");
        error.body.permissions = Some(permissions);
        return Err(error);
    }
    let stored: Option<Value> = sqlx::query_scalar("select value from core.setting where section = $1")
        .bind(&section)
        .fetch_optional(&auth.db.pool)
        .await?;
    let Some(Value::Object(mut value)) = settings_defaults::apply(&section, stored.as_ref()) else {
        return Ok(Json(Value::Null));
    };
    for field in secret_fields(&section) {
        value.remove(*field);
    }
    if !manager {
        for field in access.manager_fields {
            value.remove(*field);
        }
    }
    Ok(Json(Value::Object(value)))
}

fn dedicated_endpoint(section: &str) -> bool {
    matches!(
        section,
        "privacy.texts" | "privacy.activities" | "privacy.consents" | "backup.general"
    )
}

/// Nest `PUT /api/core/settings/:section` (ZodPipe via `settings_defaults::parse`).
async fn put_setting(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(section): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    if !settings_defaults::is_known_section(&section) {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "settings.unknownSection")
            .with_params(json!({ "section": section })));
    }
    let access = access_of(&section);
    if !is_manager(&user, &section, &access) {
        let mut permissions: Vec<String> = access.managers.iter().map(|p| p.to_string()).collect();
        if access.managers == [SETTINGS_MANAGE] {
            if let Some((module, _)) = section.split_once('.').filter(|(m, _)| *m != "core") {
                permissions.push(format!("{module}.settings.manage"));
            }
        }
        for permission in &permissions {
            if auth.step_up_blocks(&user, permission).await? {
                return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled));
            }
        }
        let mut error = ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden");
        error.body.permissions = Some(permissions);
        return Err(error);
    }
    if dedicated_endpoint(&section) {
        return Err(ForgaError::bad_request("settings.dedicatedEndpoint").with_params(json!({ "section": section })));
    }
    let value = settings_defaults::parse(&section, &body).map_err(|issues| validation_failed(Value::Array(issues)))?;
    settings_change::set_section(
        &auth.db.pool,
        &HistoryActor::from(&user),
        &section,
        value,
        secret_fields(&section),
        auth.config.secret_key.as_deref(),
    )
    .await?;
    // Same redaction as GET.
    setting(State(auth), jar, headers, Path(section)).await
}
