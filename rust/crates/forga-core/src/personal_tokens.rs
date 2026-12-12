//! Personal access tokens (PAT): tokens a user creates for himself, e.g. for an AI assistant that connects through the
//! MCP module. A PAT is no technical user: it acts as the real user, with his rights as of now reduced to the scopes of
//! the token (`AuthState::user_from_api_token`).
//!
//! What a PAT can never do (hard in code, not configurable):
//! - hold any permission of administration and security: everything of `core.*`, `backup.*`, `privacy.*`, every
//!   permission with step-up and every privileged one (`forbidden_permission`);
//! - reach the endpoints of users, roles, tokens, settings, second factor, password, sessions, sign-in (`path_allowed`,
//!   a middleware in front of the whole router that looks at the token prefix alone, whether the token is valid or not);
//! - create tokens, confirm a step-up, set cookies: those endpoints need a session.
//!
//! Creating a token needs the right `core.tokens.personal` and a session of the user; with the setting
//! `security.personalTokensRequireStepUp` (and the second factor switched on) also a fresh step-up. The plain token is
//! shown exactly once.

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::Utc;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::auth::{AuthState, AuthedUser, API_TOKEN_PREFIX, PERSONAL_TOKEN_PREFIX};
use crate::error::{ApiResult, ForgaError};
use crate::guard::{require_csrf_for, require_permission, require_user};
use crate::password::{generate_secret, hash_secret};
use crate::permissions_catalog;
use crate::validate::{add_berlin_days_date, berlin_day_end, berlin_today, check_date, text};

/// Right to create personal access tokens (in the role templates, not step-up, never granted to a token itself).
pub const PERSONAL_TOKENS_PERMISSION: &str = "core.tokens.personal";
/// Validity of a new token when the request names no day.
pub const PERSONAL_TOKEN_DEFAULT_DAYS: i64 = 90;
/// A personal access token ends after at most this many days.
pub const PERSONAL_TOKEN_MAX_DAYS: i64 = 365;
/// Active (not revoked, not expired) personal access tokens per user.
pub const PERSONAL_TOKEN_LIMIT: i64 = 10;

/// Permissions of whole modules a PAT never reaches: administration and security (`core.*`, backup, privacy) and the
/// modules whose endpoints hand out or send logins, links and keys for other people or devices (`personal`: access
/// links of members; `info-terminal`: terminal keys and links; `mp-feuer`: transfer of data to a third party).
const CLOSED_PERMISSION_PREFIXES: &[&str] = &["core.", "backup.", "privacy.", "personal.", "info-terminal.", "mp-feuer."];

/// Single permissions outside those modules that export bulk data or release credentials: contact lists, the compensation
/// export and the payout run, issuing notices (letters and e-mails to third parties).
const CREDENTIAL_AND_EXPORT_PERMISSIONS: &[&str] = &[
    "masterdata.lists.contact",
    "incidents.compensation.export",
    "compensation.runs",
    "compensation.runs.read",
    "cost-recovery.issue",
];

/// The permissions a PAT never holds, whatever its scopes and the roles of its user say: administration and security
/// (users, roles, tokens, settings, audit, second factor … are all `core.*`), backup, privacy, every module that hands
/// out credentials (see above), the settings of every module (`*.settings.manage`), bulk exports, every permission that
/// needs step-up or is privileged, and every unknown one.
pub fn forbidden_permission(id: &str) -> bool {
    CLOSED_PERMISSION_PREFIXES.iter().any(|prefix| id.starts_with(prefix))
        || CREDENTIAL_AND_EXPORT_PERMISSIONS.contains(&id)
        || id.ends_with(".settings.manage")
        || permissions_catalog::by_id(id).is_none_or(permissions_catalog::token_forbidden)
}

/// What a PAT may do: the permissions the user holds now (with the grant of the user, so the department reach stays
/// the user's own), listed by exact id in the scopes of the token (no patterns), not forbidden and not of an inactive
/// module. Never more than the user holds, never more than the token names.
pub fn effective_permissions(
    held: &HashMap<String, Value>,
    scopes: &[String],
    inactive_modules: &HashSet<String>,
) -> HashMap<String, Value> {
    held.iter()
        .filter(|(id, _)| {
            !forbidden_permission(id)
                && !inactive_modules.contains(id.split('.').next().unwrap_or(""))
                && scopes.iter().any(|scope| scope == *id)
        })
        .map(|(id, grant)| (id.clone(), grant.clone()))
        .collect()
}

/// A new service token: `forga_` + secret. It never starts with the prefix of the personal ones.
pub fn new_service_token() -> String {
    loop {
        let token = format!("{API_TOKEN_PREFIX}{}", generate_secret());
        if !token.starts_with(PERSONAL_TOKEN_PREFIX) {
            return token;
        }
    }
}

fn new_personal_token() -> String {
    format!("{PERSONAL_TOKEN_PREFIX}{}", generate_secret())
}

/// Whether the request carries a personal access token (by prefix, valid or not).
pub fn carries_personal_token(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|token| token.trim().starts_with(PERSONAL_TOKEN_PREFIX))
}

/// Endpoints of `/api/core` a PAT may call (read only). Everything else of the core is closed to it: users, roles,
/// tokens, settings, second factor, password, profile, sessions, sign-in, imports, export, retention, audit.
const CORE_READ_PATHS: &[&str] = &["/api/core/session", "/api/core/tasks", "/api/core/search", "/api/core/codes"];

/// The modules whose endpoints a PAT may use (the permissions decide what within them). Every other first segment is
/// closed: `backup`, `privacy`, `personal`, `info-terminal`, `mp-feuer` and anything added later until it is listed here.
const OPEN_MODULES: &[&str] = &[
    "masterdata",
    "incidents",
    "training",
    "respiratory-protection",
    "compensation",
    "equipment",
    "cost-recovery",
    "promotions",
    "clothing",
    "duty-officer",
    "mcp",
];

/// Path segments of endpoints that return, register, rotate or send logins, keys, links and codes for other people or
/// devices (device and licence tokens, calendar feeds, check-in codes, kiosk, links). Closed in every module.
const CLOSED_SEGMENTS: &[&str] = &[
    "tokens", "device-tokens", "feed-links", "feed", "check-in", "kiosk", "link", "links", "rotate", "invitation", "invitations",
    // Documents and bulk exports: a token (and an assistant) reads data as JSON, it downloads no files.
    "export", "exports", "download", "statements", "certificates", "pdf", "print", "printed", "labels", "archive", "backup",
];

/// File endings of documents and bulk exports (`export.xlsx`, `statements.pdf`, `transfer.csv`, `transfer.xml`, calendar
/// feeds). Closed in every module.
const CLOSED_ENDINGS: &[&str] = &[".xlsx", ".csv", ".pdf", ".xml", ".zip", ".ics", ".json-export"];

/// Whether a request with a personal access token may go to this path: an allow-list. Not an API path: nothing a token
/// reaches is protected there.
pub fn path_allowed(method: &Method, path: &str) -> bool {
    let path = path.trim_end_matches('/').to_ascii_lowercase();
    let Some(rest) = path.strip_prefix("/api/") else {
        return true;
    };
    let mut segments = rest.split('/');
    let module = segments.next().unwrap_or("");
    if module == "core" {
        return matches!(*method, Method::GET | Method::HEAD) && CORE_READ_PATHS.contains(&path.as_str());
    }
    let segments: Vec<&str> = segments.collect();
    OPEN_MODULES.contains(&module)
        && !segments.iter().any(|segment| CLOSED_SEGMENTS.contains(segment))
        && !segments.last().is_some_and(|last| CLOSED_ENDINGS.iter().any(|ending| last.ends_with(ending)))
}

/// Middleware in front of the whole router: a request with a personal access token only reaches the paths of
/// `path_allowed`. It looks at the prefix of the token, so a wrong or expired token gets the same answer.
pub async fn guard(request: Request, next: Next) -> Response {
    let internal = request.extensions().get::<InternalDispatch>().is_some();
    if carries_personal_token(request.headers()) && !path_allowed(request.method(), request.uri().path()) {
        return ForgaError::new(StatusCode::FORBIDDEN, "auth.tokenForbidden").into_response();
    }
    // The token of the request (set when it authenticates) goes into the history and audit entries of this request.
    INTERNAL.scope(internal, TOKEN_CONTEXT.scope(std::sync::Mutex::new(None), next.run(request))).await
}

/// Marker (request extension, so no client can send it) of a request the server makes to itself on behalf of a caller
/// that already authenticated and was counted, e.g. a tool of the MCP module. Such a request does not count again
/// against the rate limit of the token.
#[derive(Clone, Copy)]
pub struct InternalDispatch;

tokio::task_local! {
    static TOKEN_CONTEXT: std::sync::Mutex<Option<Uuid>>;
    static INTERNAL: bool;
}

/// Whether the current request is an `InternalDispatch`.
pub fn is_internal_dispatch() -> bool {
    INTERNAL.try_with(|internal| *internal).unwrap_or(false)
}

/// Called when an API token authenticated the request.
pub fn set_current_token(id: Uuid) {
    let _ = TOKEN_CONTEXT.try_with(|cell| {
        if let Ok(mut slot) = cell.lock() {
            *slot = Some(id);
        }
    });
}

/// The API token the current request authenticated with, if any (history and audit entries carry it).
pub fn current_token() -> Option<Uuid> {
    TOKEN_CONTEXT.try_with(|cell| cell.lock().ok().and_then(|slot| *slot)).ok().flatten()
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/me/tokens", get(list_own).post(create))
        .route("/api/core/me/tokens/scopes", get(available_scopes))
        .route("/api/core/me/tokens/{id}", delete(revoke))
        .with_state(auth)
}

/// Revokes every personal access token of a user inside a transaction (a change of the credentials of the account).
pub async fn revoke_all_in(conn: &mut sqlx::PgConnection, user_id: Uuid) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        r#"update core.api_token set revoked_at = now() where user_id = $1 and kind = 'personal' and revoked_at is null"#,
    )
    .bind(user_id)
    .execute(conn)
    .await?
    .rows_affected())
}

/// Revokes every personal access token of a user (password change, reset of the second factor, ending all sessions).
pub async fn revoke_all(pool: &sqlx::PgPool, user_id: Uuid) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        r#"update core.api_token set revoked_at = now() where user_id = $1 and kind = 'personal' and revoked_at is null"#,
    )
    .bind(user_id)
    .execute(pool)
    .await?
    .rows_affected())
}

fn iso(at: Option<chrono::DateTime<Utc>>) -> Option<String> {
    at.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// Tokens are managed in a session of the user, never with a token (also not with a personal one).
fn require_session(user: &AuthedUser) -> ApiResult<()> {
    if user.via_token || user.session_id.is_none() {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.sessionRequired"));
    }
    Ok(())
}

fn dto(row: &sqlx::postgres::PgRow, held: &HashMap<String, Value>) -> Value {
    let scopes: Vec<String> = row
        .get::<Value, _>("scopes")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    // Scopes without effect now: forbidden for tokens, or the user does not hold the permission (any more).
    let inactive: Vec<&String> = scopes.iter().filter(|s| forbidden_permission(s) || !held.contains_key(*s)).collect();
    json!({
        "id": row.get::<Uuid, _>("id").to_string(),
        "name": row.get::<String, _>("name"),
        "kind": "personal",
        "allowedAddresses": row.get::<Value, _>("allowed_addresses"),
        "scopes": scopes,
        "prefix": row.get::<String, _>("prefix"),
        "createdAt": iso(Some(row.get("created_at"))),
        "expiresAt": iso(row.get("expires_at")),
        "lastUsedAt": iso(row.get("last_used_at")),
        "revokedAt": iso(row.get("revoked_at")),
        "inactiveScopes": inactive,
    })
}

const COLUMNS: &str = "id, name, allowed_addresses, scopes, prefix, created_at, expires_at, last_used_at, revoked_at";

async fn list_own(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_session(&user)?;
    let held = auth.held_permissions(user.id).await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from core.api_token where user_id = $1 and kind = 'personal' order by created_at desc"
    )))
    .bind(user.id)
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(Json(Value::Array(rows.iter().map(|r| dto(r, &held)).collect())))
}

/// The permissions the user may name as scopes: those he holds and a token may have at all, in catalog order.
async fn available_scopes(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_session(&user)?;
    require_permission(&auth, &user, PERSONAL_TOKENS_PERMISSION).await?;
    let held = auth.held_permissions(user.id).await?;
    let scopes: Vec<Value> = permissions_catalog::all()
        .iter()
        .filter(|p| held.contains_key(&p.id) && !forbidden_permission(&p.id))
        .map(|p| json!({ "id": p.id, "name": p.name, "scope": p.scope }))
        .collect();
    Ok(Json(Value::Array(scopes)))
}

async fn create(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    require_session(&actor)?;
    // An administrator acting as this user never creates a token that outlives the impersonation.
    if actor.impersonator.is_some() {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "tokens.impersonation"));
    }
    require_permission(&auth, &actor, PERSONAL_TOKENS_PERMISSION).await?;
    // Setting `security.personalTokensRequireStepUp` (default off): a fresh second factor, so a stolen session cookie
    // alone does not create a long-lived token. Nothing to confirm while the second factor is switched off.
    let security = auth.security_settings().await?;
    if security.personal_tokens_require_step_up && security.mfa_enabled && actor.elevated_until.is_none() {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(actor.mfa_enrolled));
    }

    let name = text("name", body.get("name").and_then(Value::as_str).unwrap_or(""), 100)?;
    if name.is_empty() {
        return Err(crate::validate::invalid("name", "required"));
    }
    let mut scopes: Vec<String> = body
        .get("scopes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    scopes.sort();
    scopes.dedup();
    if scopes.is_empty() {
        return Err(crate::validate::invalid("scopes", "required"));
    }
    let unknown: Vec<_> = scopes.iter().filter(|s| permissions_catalog::by_id(s).is_none()).cloned().collect();
    if !unknown.is_empty() {
        return Err(ForgaError::bad_request("tokens.unknownScopes").with_params(json!({ "scopes": unknown })));
    }
    let forbidden: Vec<_> = scopes.iter().filter(|s| forbidden_permission(s)).cloned().collect();
    if !forbidden.is_empty() {
        return Err(ForgaError::bad_request("tokens.forbiddenScopes").with_params(json!({ "scopes": forbidden })));
    }
    // Never more than the user holds (in any department).
    let held = auth.held_permissions(actor.id).await?;
    let mut wider: Vec<String> = scopes.iter().filter(|s| !held.contains_key(*s)).cloned().collect();
    if !wider.is_empty() {
        wider.sort();
        let mut err = ForgaError::new(StatusCode::FORBIDDEN, "tokens.scopesWider");
        err.body.permissions = Some(wider);
        return Err(err);
    }

    let expires_on = match body.get("expiresOn").and_then(Value::as_str) {
        Some(day) => day.to_string(),
        None => add_berlin_days_date(PERSONAL_TOKEN_DEFAULT_DAYS),
    };
    check_date("expiresOn", &expires_on)?;
    if expires_on.as_str() < berlin_today().as_str() {
        return Err(ForgaError::bad_request("tokens.expiryInPast"));
    }
    if expires_on.as_str() > add_berlin_days_date(PERSONAL_TOKEN_MAX_DAYS).as_str() {
        return Err(ForgaError::bad_request("tokens.personalExpiryTooLate").with_params(json!({ "days": PERSONAL_TOKEN_MAX_DAYS })));
    }
    let allowed: Vec<String> = body
        .get("allowedAddresses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if allowed.len() > 20 {
        return Err(crate::validate::invalid("allowedAddresses", "Too many"));
    }
    let invalid: Vec<_> = allowed.iter().filter(|e| !crate::core_admin::valid_address_entry(e)).cloned().collect();
    if !invalid.is_empty() {
        return Err(ForgaError::bad_request("tokens.addressInvalid").with_params(json!({ "addresses": invalid })));
    }
    let expires_at = berlin_day_end(&expires_on)?;

    let token_id = Uuid::now_v7();
    let plain = new_personal_token();
    let prefix: String = plain.chars().take(PERSONAL_TOKEN_PREFIX.len() + 4).collect();
    let mut tx = auth.db.pool.begin().await?;
    // The lock on the user row serialises concurrent creations, so the limit holds.
    sqlx::query(r#"select id from core."user" where id = $1 for update"#)
        .bind(actor.id)
        .fetch_one(&mut *tx)
        .await?;
    let active: i64 = sqlx::query_scalar(
        r#"select count(*)::bigint from core.api_token
           where user_id = $1 and kind = 'personal' and revoked_at is null and expires_at > now()"#,
    )
    .bind(actor.id)
    .fetch_one(&mut *tx)
    .await?;
    if active >= PERSONAL_TOKEN_LIMIT {
        return Err(ForgaError::conflict("tokens.personalLimit").with_params(json!({ "limit": PERSONAL_TOKEN_LIMIT })));
    }
    sqlx::query(
        r#"insert into core.api_token
           (id, name, recipient, purpose, allowed_addresses, user_id, scopes, prefix, hash, created_at, expires_at, kind)
           values ($1, $2, '', '', $3, $4, $5, $6, $7, now(), $8, 'personal')"#,
    )
    .bind(token_id)
    .bind(&name)
    .bind(json!(allowed))
    .bind(actor.id)
    .bind(json!(scopes))
    .bind(&prefix)
    .bind(hash_secret(&plain))
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;
    // The audit entry is part of the transaction: no token without its entry.
    crate::auth::audit_in(
        &mut tx,
        "tokens.personal.created",
        json!({
            "tokenId": token_id.to_string(),
            "scopes": scopes,
            "expiresOn": expires_on,
            "allowedAddresses": allowed,
        }),
        Some(actor.id),
        None,
    )
    .await?;
    tx.commit().await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("select {COLUMNS} from core.api_token where id = $1")))
        .bind(token_id)
        .fetch_one(&auth.db.pool)
        .await?;
    let mut created = dto(&row, &held);
    created["token"] = json!(plain);
    Ok((StatusCode::CREATED, Json(created)))
}

async fn revoke(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    require_session(&actor)?;
    let id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    // Only the own tokens: a foreign token does not exist for this user.
    let revoked = sqlx::query(
        r#"update core.api_token set revoked_at = coalesce(revoked_at, now())
           where id = $1 and user_id = $2 and kind = 'personal'"#,
    )
    .bind(id)
    .bind(actor.id)
    .execute(&auth.db.pool)
    .await?
    .rows_affected();
    if revoked == 0 {
        return Err(ForgaError::not_found());
    }
    auth.audit(
        "tokens.personal.revoked",
        json!({ "tokenId": id.to_string() }),
        Some(actor.id),
        actor.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(ids: &[&str]) -> HashMap<String, Value> {
        ids.iter().map(|id| (id.to_string(), json!("brigade"))).collect()
    }

    fn scopes(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn administration_and_security_permissions_are_forbidden_for_tokens() {
        for id in [
            "core.users.manage",
            "core.roles.manage",
            "core.tokens.manage",
            "core.tokens.personal",
            "core.settings.manage",
            "core.audit.read",
            "backup.manage",
            "backup.notify",
            "privacy.manage",
            "privacy.consents",
            "masterdata.persons.sensitive",
            "no.such.permission",
            // Credentials and links for other people and devices, exports, settings of modules.
            "personal.manage",
            "personal.read",
            "info-terminal.manage",
            "info-terminal.read",
            "mp-feuer.transfer",
            "mp-feuer.read",
            "incidents.compensation.export",
            "masterdata.lists.contact",
            "compensation.runs",
            "compensation.runs.read",
            "cost-recovery.issue",
            "training.settings.manage",
            "equipment.settings.manage",
        ] {
            assert!(forbidden_permission(id), "{id}");
        }
        for id in ["masterdata.persons.read", "equipment.read", "training.self", "incidents.reports.read"] {
            assert!(!forbidden_permission(id), "{id}");
        }
    }

    #[test]
    fn the_effective_permissions_are_the_intersection_of_the_user_and_the_scopes() {
        let user = held(&["equipment.read", "equipment.write", "masterdata.persons.read", "core.users.manage"]);
        let inactive = HashSet::new();
        let got = effective_permissions(&user, &scopes(&["equipment.read", "training.read"]), &inactive);
        // Held and named: kept. Named but not held: not granted. Held but not named: not granted.
        assert_eq!(got.keys().collect::<Vec<_>>(), vec!["equipment.read"]);
    }

    #[test]
    fn a_token_never_gets_administration_even_when_user_and_scope_have_it() {
        let user = held(&["core.users.manage", "core.tokens.personal", "backup.manage", "privacy.manage", "equipment.read"]);
        let named = scopes(&["core.users.manage", "core.tokens.personal", "backup.manage", "privacy.manage", "equipment.read"]);
        let got = effective_permissions(&user, &named, &HashSet::new());
        assert_eq!(got.keys().collect::<Vec<_>>(), vec!["equipment.read"]);
    }

    #[test]
    fn scope_patterns_grant_nothing() {
        let user = held(&["equipment.read", "equipment.write"]);
        assert!(effective_permissions(&user, &scopes(&["*", "equipment.*"]), &HashSet::new()).is_empty());
    }

    #[test]
    fn the_grant_of_the_user_stays_his_own_and_inactive_modules_drop_out() {
        let mut user = HashMap::new();
        user.insert("equipment.read".to_string(), json!(["dep-1"]));
        user.insert("training.read".to_string(), json!("brigade"));
        let inactive = HashSet::from(["training".to_string()]);
        let got = effective_permissions(&user, &scopes(&["equipment.read", "training.read"]), &inactive);
        assert_eq!(got.get("equipment.read"), Some(&json!(["dep-1"])));
        assert!(!got.contains_key("training.read"));
    }

    #[test]
    fn service_tokens_never_start_like_a_personal_one() {
        for _ in 0..200 {
            assert!(!new_service_token().starts_with(PERSONAL_TOKEN_PREFIX));
        }
        assert!(new_personal_token().starts_with("forga_pat_"));
        assert!(new_personal_token().starts_with(API_TOKEN_PREFIX));
    }

    #[test]
    fn a_personal_token_reaches_modules_but_not_the_administration() {
        let get = Method::GET;
        let post = Method::POST;
        for path in [
            "/api/core/session",
            "/api/core/tasks",
            "/api/core/search",
            "/api/equipment/items",
            "/api/masterdata/persons",
            "/api/training/me",
            "/api/incidents/incidents/0190c0de-0000-7000-8000-000000000001",
            "/api/incidents/statistics/2026",
            "/api/equipment/items",
        ] {
            assert!(path_allowed(&get, path), "{path}");
        }
        for path in [
            "/api/core/users",
            "/api/core/users/1",
            "/api/core/users/1/impersonate",
            "/api/core/roles",
            "/api/core/tokens",
            "/api/core/me/tokens",
            "/api/core/me/sessions",
            "/api/core/mfa/enrolment",
            "/api/core/password",
            "/api/core/profile",
            "/api/core/step-up",
            "/api/core/login",
            "/api/core/logout",
            "/api/core/settings/smtp",
            "/api/core/audit",
            "/api/core/export",
            "/api/core/oidc/link",
            "/api/core/retention/run",
            "/api/core/imports",
            "/api/core/modules",
            "/api/backup/backups",
            "/api/backup/restore",
            "/api/privacy/me/consents",
            "/api/privacy/register",
            "/API/Backup/backups",
            "/api/personal/links",
            "/api/personal/persons/1/link/show",
            "/api/personal/persons/1/link/mail",
            "/api/personal/kiosk/session",
            "/api/info-terminal/terminals/1/link",
            "/api/info-terminal/terminals/1/rotate",
            "/api/info-terminal/kiosk/session",
            "/api/mp-feuer/runs",
            "/api/training/feed-links",
            "/api/training/sessions/1/check-in",
            "/api/masterdata/persons/1/device-tokens",
            "/api/masterdata/persons/1/driver-license/tokens",
            "/api/somenewmodule/data",
            // Documents and bulk exports of the open modules.
            "/api/compensation/runs/1/export.xlsx",
            "/api/compensation/runs/1/statements.pdf",
            "/api/compensation/runs/1/transfer.csv",
            "/api/compensation/runs/1/transfer.xml",
            "/api/cost-recovery/export",
            "/api/cost-recovery/export/hand-over",
            "/api/cost-recovery/notices/1/pdf",
            "/api/incidents/incidents/1/export",
            "/api/incidents/reports/1/pdf",
            "/api/incidents/statistics/2026/export",
            "/api/masterdata/persons/honors/certificates.pdf",
            "/api/promotions/lists/1/certificates.pdf",
            "/api/equipment/items/labels/printed",
            "/api/training/feed/token.ics",
            "/api/masterdata/persons/1/report.PDF",
            "/api/core/Users",
            "/api/core/users/",
            "/api/core/session/../users",
        ] {
            assert!(!path_allowed(&get, path), "{path}");
        }
        // Even the readable core paths are read only.
        assert!(!path_allowed(&post, "/api/core/session"));
        assert!(!path_allowed(&post, "/api/core/tasks"));
    }

    #[test]
    fn requests_with_a_personal_token_are_recognised_by_the_prefix_only() {
        let mut headers = HeaderMap::new();
        assert!(!carries_personal_token(&headers));
        headers.insert("authorization", "Bearer forga_pat_abc".parse().unwrap());
        assert!(carries_personal_token(&headers));
        headers.insert("authorization", "Bearer forga_abc".parse().unwrap());
        assert!(!carries_personal_token(&headers));
    }
}
