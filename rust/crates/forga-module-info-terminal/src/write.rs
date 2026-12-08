//! Info terminal administration write routes (Nest `TerminalsController` / `TerminalsService`): create, update, show
//! the link again, rotate the key, revoke.
//!
//! Terminals, and the technical user created with each, are historized (`info_terminal.terminal`, `core.user` with
//! `forga_core::history`); the key hash and the encrypted key are hidden fields and never appear in the history.
//! Managing a terminal needs `info-terminal.manage` in all its departments (also those added).
//!
//! Kiosk endpoints live in [`crate::kiosk`].

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, Utc};
use forga_core::access::{forbidden, grant, Grant};
use forga_core::access::assert_version;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::crypto::{decrypt_secret, encrypt_secret, server_key};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor, HistoryEntry};
use forga_core::password::{generate_secret, hash_secret};
use forga_core::validate::{invalid, parse_body};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

const READ: &str = "info-terminal.read";
const MANAGE: &str = "info-terminal.manage";
const TERMINAL: &str = "info_terminal.terminal";
const USER: &str = "core.user";
const DEVICE_KEY_PREFIX: &str = "fit_";
/// Hidden fields: never part of the history.
const HIDDEN: &[&str] = &["keyHash", "keyEncrypted"];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/info-terminal/terminals", get(list).post(create))
        .route("/api/info-terminal/terminals/{id}", put(update))
        .route("/api/info-terminal/terminals/{id}/link", post(show_link))
        .route("/api/info-terminal/terminals/{id}/rotate", post(rotate))
        .route("/api/info-terminal/terminals/{id}/revoke", post(revoke))
        .with_state(auth)
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    #[serde(rename = "includeRevoked")]
    include_revoked: Option<String>,
}

/// Nest `GET /info-terminal/terminals`: `@RequirePermissions(READ)` + department filter (READ∪MANAGE).
async fn list(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let include_revoked = matches!(
        q.include_revoked.as_deref(),
        Some("1") | Some("true") | Some("yes")
    );
    let rows = sqlx::query(
        r#"select id, station_id, name, department_ids, allow_new_incident, allow_training,
                  language, key_prefix, key_encrypted, user_id, created_at, created_by,
                  revoked_at, revoked_by, last_seen_at, version
           from info_terminal.terminal
           where ($1 or revoked_at is null)
           order by created_at asc"#,
    )
    .bind(include_revoked)
    .fetch_all(&auth.db.pool)
    .await?;

    let mut items = Vec::new();
    for r in rows {
        let mut terminal = Terminal {
            id: r.get("id"),
            station_id: r.get("station_id"),
            name: r.get("name"),
            department_ids: r.get("department_ids"),
            allow_new_incident: r.get("allow_new_incident"),
            allow_training: r.get("allow_training"),
            language: r.get("language"),
            key_prefix: r.get("key_prefix"),
            key_encrypted: r.get("key_encrypted"),
            user_id: r.get("user_id"),
            created_at: r.get("created_at"),
            created_by: r.get("created_by"),
            revoked_at: r.get("revoked_at"),
            revoked_by: r.get("revoked_by"),
            last_seen_at: r.get("last_seen_at"),
            version: r.get("version"),
        };
        terminal.department_ids = scope.without_deleted(&terminal.department_ids);
        if !terminal
            .department_ids
            .iter()
            .any(|d| scope.can_in(READ, d) || scope.can_in(MANAGE, d))
        {
            continue;
        }
        let link_available = terminal.key_encrypted.is_some() && terminal.revoked_at.is_none();
        items.push(terminal_dto(&terminal, link_available));
    }
    Ok(Json(json!(items)))
}

// ----- helpers -----

fn coded(status: StatusCode, code: &str) -> ForgaError {
    ForgaError::new(status, code)
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

async fn authorize(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    require_permission(auth, &user, MANAGE).await?;
    Ok(user)
}

async fn audit(pool: &PgPool, user: &AuthedUser, action: &str, details: Value) -> ApiResult<()> {
    sqlx::query(
        r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
           values ($1, now(), $2, $3, $4, $5)"#,
    )
    .bind(Uuid::now_v7())
    .bind(user.id.to_string())
    .bind(user.impersonator_id())
    .bind(action)
    .bind(details)
    .execute(pool)
    .await?;
    Ok(())
}

/// A new device key: 32 random bytes with the prefix `fit_`.
fn generate_device_key() -> String {
    format!("{DEVICE_KEY_PREFIX}{}", generate_secret())
}

fn secret(auth: &AuthState) -> ApiResult<[u8; 32]> {
    server_key(auth.config.secret_key.as_deref()).ok_or_else(|| coded(StatusCode::SERVICE_UNAVAILABLE, "info-terminal.noSecretKey"))
}

/// Address of f.orga for the link (brigade settings or `FORGA_PUBLIC_URL`).
async fn public_url(auth: &AuthState) -> ApiResult<String> {
    let brigade: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'brigade'")
        .fetch_optional(&auth.db.pool)
        .await?;
    let configured = brigade
        .as_ref()
        .and_then(|b| b.get("publicUrl").and_then(Value::as_str))
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .or_else(|| auth.config.public_url.clone())
        .unwrap_or_default();
    let base = configured.trim_end_matches('/').to_string();
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err(coded(StatusCode::SERVICE_UNAVAILABLE, "info-terminal.noPublicUrl"));
    }
    Ok(base)
}

fn terminal_link(base: &str, key: &str) -> String {
    format!("{base}/terminal#k={key}")
}

fn check_uuid(path: &str, value: &str) -> ApiResult<()> {
    if value.len() == 36 && Uuid::parse_str(value).is_ok() {
        Ok(())
    } else {
        Err(invalid(path, "Invalid UUID"))
    }
}

// ----- permissions (department tree like Nest `computeGrants(…, subDepartments)`) -----

struct Scope<'a> {
    user: &'a AuthedUser,
    parents: HashMap<String, Option<String>>,
    known: Vec<String>,
}

impl<'a> Scope<'a> {
    async fn load(pool: &PgPool, user: &'a AuthedUser) -> ApiResult<Scope<'a>> {
        let rows = sqlx::query("select id::text as id, parent_id::text as parent_id from masterdata.department")
            .fetch_all(pool)
            .await?;
        let known = rows.iter().map(|r| r.get::<String, _>("id")).collect();
        let parents = rows.into_iter().map(|r| (r.get("id"), r.get("parent_id"))).collect();
        Ok(Self { user, parents, known })
    }

    fn can_in(&self, permission: &str, department_id: &str) -> bool {
        match grant(self.user, permission) {
            None => false,
            Some(Grant::Brigade) => true,
            Some(Grant::Departments(ids)) => {
                let mut current = Some(department_id.to_string());
                for _ in 0..64 {
                    let Some(id) = current else { return false };
                    if ids.contains(&id) {
                        return true;
                    }
                    current = self.parents.get(&id).cloned().flatten();
                }
                false
            }
        }
    }

    /// `info-terminal.manage` for every one of the departments, also those added (Nest `assertManage`).
    fn assert_manage(&self, department_ids: &[String]) -> ApiResult<()> {
        if department_ids.iter().all(|d| self.can_in(MANAGE, d)) {
            Ok(())
        } else {
            Err(forbidden(MANAGE))
        }
    }

    /// A deleted department drops out of the terminal.
    fn without_deleted(&self, department_ids: &[String]) -> Vec<String> {
        department_ids.iter().filter(|d| self.known.contains(d)).cloned().collect()
    }
}

// ----- terminals -----

struct Terminal {
    id: Uuid,
    station_id: String,
    name: String,
    department_ids: Vec<String>,
    allow_new_incident: bool,
    allow_training: bool,
    language: String,
    key_prefix: String,
    key_encrypted: Option<String>,
    user_id: String,
    created_at: DateTime<Utc>,
    created_by: String,
    revoked_at: Option<DateTime<Utc>>,
    revoked_by: Option<String>,
    last_seen_at: Option<DateTime<Utc>>,
    version: i32,
}

const TERMINAL_COLUMNS: &str = "id, station_id, name, department_ids, allow_new_incident, allow_training, language, \
    key_prefix, key_encrypted, user_id, created_at, created_by, revoked_at, revoked_by, last_seen_at, version";

async fn load_row(conn: &mut PgConnection, id: Uuid) -> ApiResult<Option<Terminal>> {
    Ok(sqlx::query(&format!("select {TERMINAL_COLUMNS} from info_terminal.terminal where id = $1"))
        .bind(id)
        .fetch_optional(conn)
        .await?
        .map(|r| Terminal {
            id: r.get("id"),
            station_id: r.get("station_id"),
            name: r.get("name"),
            department_ids: r.get("department_ids"),
            allow_new_incident: r.get("allow_new_incident"),
            allow_training: r.get("allow_training"),
            language: r.get("language"),
            key_prefix: r.get("key_prefix"),
            key_encrypted: r.get("key_encrypted"),
            user_id: r.get("user_id"),
            created_at: r.get("created_at"),
            created_by: r.get("created_by"),
            revoked_at: r.get("revoked_at"),
            revoked_by: r.get("revoked_by"),
            last_seen_at: r.get("last_seen_at"),
            version: r.get("version"),
        }))
}

fn terminal_dto(t: &Terminal, link_available: bool) -> Value {
    json!({
        "id": t.id.to_string(),
        "stationId": t.station_id,
        "name": t.name,
        "departmentIds": t.department_ids,
        "allowNewIncident": t.allow_new_incident,
        "allowTraining": t.allow_training,
        "language": t.language,
        "keyPrefix": t.key_prefix,
        "createdAt": iso(t.created_at),
        "createdBy": t.created_by,
        "revokedAt": t.revoked_at.map(iso),
        "revokedBy": t.revoked_by,
        "lastSeenAt": t.last_seen_at.map(iso),
        "linkAvailable": link_available,
        "version": t.version,
    })
}

/// Terminal the user may read or manage in one of its departments; otherwise `404` (Nest `load`). A deleted department
/// drops out of the terminal.
async fn load_visible(pool: &PgPool, scope: &Scope<'_>, id: &str) -> ApiResult<Terminal> {
    let id = Uuid::parse_str(id).ok().filter(|_| id.len() == 36).ok_or_else(ForgaError::not_found)?;
    let mut conn = pool.acquire().await?;
    let mut terminal = load_row(&mut conn, id).await?.ok_or_else(ForgaError::not_found)?;
    terminal.department_ids = scope.without_deleted(&terminal.department_ids);
    if !terminal.department_ids.iter().any(|d| scope.can_in(READ, d) || scope.can_in(MANAGE, d)) {
        return Err(ForgaError::not_found());
    }
    Ok(terminal)
}

fn assert_active(terminal: &Terminal) -> ApiResult<()> {
    if terminal.revoked_at.is_some() {
        return Err(ForgaError::conflict("info-terminal.revoked"));
    }
    Ok(())
}

struct Station {
    name: String,
    department_id: String,
}

async fn station(pool: &PgPool, station_id: &str) -> ApiResult<Station> {
    let row = match Uuid::parse_str(station_id) {
        Ok(id) => sqlx::query("select name, department_id::text as department_id from masterdata.station where id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await?,
        Err(_) => None,
    };
    let row = row.ok_or_else(|| ForgaError::bad_request("info-terminal.unknownStation"))?;
    Ok(Station { name: row.get("name"), department_id: row.get("department_id") })
}

/// The station's department first, then the other departments (existing ones only, without duplicates).
fn departments(scope: &Scope<'_>, station: &Station, requested: &[String]) -> ApiResult<Vec<String>> {
    if requested.iter().any(|d| !scope.known.contains(d)) {
        return Err(ForgaError::bad_request("masterdata.unknownDepartment"));
    }
    let mut out = vec![station.department_id.clone()];
    for d in requested {
        if !out.contains(d) {
            out.push(d.clone());
        }
    }
    Ok(out)
}

/// Name of the technical user of a terminal, shown in the history: "Infoterminal <station> · <device>".
fn technical_name(station: &Station, name: &str) -> String {
    format!("Infoterminal {} · {name}", station.name)
}

/// `TerminalInput` / `TerminalUpdate` after parsing (defaults applied).
struct Input {
    station_id: Option<String>,
    name: String,
    department_ids: Vec<String>,
    allow_new_incident: bool,
    allow_training: bool,
    language: String,
    version: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Body {
    station_id: Option<String>,
    name: Option<String>,
    department_ids: Option<Vec<String>>,
    allow_new_incident: Option<bool>,
    allow_training: Option<bool>,
    language: Option<String>,
    version: Option<i64>,
}

fn parse_input(body: Value, update: bool) -> ApiResult<Input> {
    let body: Body = parse_body(body)?;
    let station_id = if update {
        None
    } else {
        let id = body.station_id.ok_or_else(|| invalid("stationId", "Invalid input: expected string"))?;
        check_uuid("stationId", &id)?;
        Some(id)
    };
    let name = body.name.ok_or_else(|| invalid("name", "Invalid input: expected string"))?.trim().to_string();
    if name.is_empty() {
        return Err(invalid("name", "Too small: expected string to have >=1 characters"));
    }
    if name.chars().count() > 100 {
        return Err(invalid("name", "Too big: expected string to have <=100 characters"));
    }
    let department_ids = body.department_ids.unwrap_or_default();
    if department_ids.len() > 20 {
        return Err(invalid("departmentIds", "Too big: expected array to have <=20 items"));
    }
    for (i, d) in department_ids.iter().enumerate() {
        check_uuid(&format!("departmentIds.{i}"), d)?;
    }
    let language = body.language.unwrap_or_else(|| "de".into());
    if language != "de" && language != "en" {
        return Err(invalid("language", "Invalid option: expected one of \"de\"|\"en\""));
    }
    let version = if update {
        Some(body.version.ok_or_else(|| invalid("version", "Invalid input: expected number"))?)
    } else {
        None
    };
    Ok(Input {
        station_id,
        name,
        department_ids,
        allow_new_incident: body.allow_new_incident.unwrap_or(true),
        allow_training: body.allow_training.unwrap_or(true),
        language,
        version,
    })
}

/// History entry of an update without the hidden fields (`record_updated` reads every column); bumps `version`.
async fn record_update(
    conn: &mut PgConnection,
    user: &AuthedUser,
    table: &str,
    id: Uuid,
    before: &history::Fields,
    skip: &[&str],
) -> ApiResult<()> {
    let Some(after) = history::load_fields(conn, table, id, &[], skip).await? else { return Ok(()) };
    if let Some(changes) = history::updated_changes(before, &after) {
        history::record_history(
            &mut *conn,
            &HistoryActor::from(user),
            HistoryEntry { entity: table, entity_id: id.to_string(), parent: None, action: history::UPDATED, changes },
        )
        .await?;
        history::bump_version(conn, table, id).await?;
    }
    Ok(())
}

/// `POST /api/info-terminal/terminals` – creates a terminal and returns its link once with it.
async fn create(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = authorize(&auth, &jar, &headers).await?;
    let input = parse_input(body, false)?;
    let pool = &auth.db.pool;
    let station = station(pool, input.station_id.as_deref().unwrap_or_default()).await?;
    let scope = Scope::load(pool, &user).await?;
    let department_ids = departments(&scope, &station, &input.department_ids)?;
    scope.assert_manage(&department_ids)?;
    let base = public_url(&auth).await?;
    let secret = secret(&auth)?;
    let key = generate_device_key();
    let key_prefix: String = key.chars().take(10).collect();
    let technical_id = Uuid::now_v7();
    let terminal_id = Uuid::now_v7();
    let actor = HistoryActor::from(&user);

    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"insert into core."user" (id, username, display_name, technical, active, language, receive_digest, hidden_tasks, version)
           values ($1, $2, $3, true, true, 'de', true, '[]'::jsonb, 1)"#,
    )
    .bind(technical_id)
    .bind(format!("info-terminal-{}", Uuid::now_v7()))
    .bind(technical_name(&station, &input.name))
    .execute(&mut *tx)
    .await?;
    // Nest sets only these fields on the user; the others stay `undefined` and out of the first history entry.
    history::record_created_skipping(
        &mut tx,
        &actor,
        USER,
        technical_id,
        None,
        &[],
        &["email", "passwordHash", "personId", "language", "receiveDigest", "active", "lockedAt", "lastLogin", "oidcSubject"],
    )
    .await?;
    sqlx::query(
        r#"insert into info_terminal.terminal
           (id, station_id, name, department_ids, allow_new_incident, allow_training, language, key_hash, key_prefix,
            key_encrypted, user_id, created_at, created_by, version)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, now(), $12, 1)"#,
    )
    .bind(terminal_id)
    .bind(&input.station_id)
    .bind(&input.name)
    .bind(&department_ids)
    .bind(input.allow_new_incident)
    .bind(input.allow_training)
    .bind(&input.language)
    .bind(hash_secret(&key))
    .bind(&key_prefix)
    .bind(encrypt_secret(&key, &secret))
    .bind(technical_id.to_string())
    .bind(&user.display_name)
    .execute(&mut *tx)
    .await?;
    let mut skip = HIDDEN.to_vec();
    skip.extend(["revokedAt", "revokedBy", "lastSeenAt"]);
    history::record_created_skipping(&mut tx, &actor, TERMINAL, terminal_id, None, &[], &skip).await?;
    let terminal = load_row(&mut tx, terminal_id).await?.ok_or_else(ForgaError::not_found)?;
    tx.commit().await?;
    audit(
        pool,
        &user,
        "info-terminal.created",
        json!({ "terminalId": terminal_id.to_string(), "stationId": terminal.station_id, "name": terminal.name, "departmentIds": department_ids }),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(json!({ "terminal": terminal_dto(&terminal, true), "url": terminal_link(&base, &key) }))))
}

/// `PUT /api/info-terminal/terminals/{id}` – name, departments, allowed actions, language; the station stays.
async fn update(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers).await?;
    let input = parse_input(body, true)?;
    let pool = &auth.db.pool;
    let scope = Scope::load(pool, &user).await?;
    let terminal = load_visible(pool, &scope, &id).await?;
    assert_active(&terminal)?;
    assert_version(terminal.version, input.version.map(|v| v as i32))?;
    let station = station(pool, &terminal.station_id).await?;
    let department_ids = departments(&scope, &station, &input.department_ids)?;
    // The permission is needed for the departments before and after the change.
    let mut all = terminal.department_ids.clone();
    all.extend(department_ids.iter().cloned());
    scope.assert_manage(&all)?;
    let before_departments = terminal.department_ids.clone();

    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, TERMINAL, terminal.id, &[], HIDDEN).await?.unwrap_or_default();
    sqlx::query(
        "update info_terminal.terminal set name = $2, department_ids = $3, allow_new_incident = $4, allow_training = $5, language = $6 where id = $1",
    )
    .bind(terminal.id)
    .bind(&input.name)
    .bind(&department_ids)
    .bind(input.allow_new_incident)
    .bind(input.allow_training)
    .bind(&input.language)
    .execute(&mut *tx)
    .await?;
    record_update(&mut tx, &user, TERMINAL, terminal.id, &before, HIDDEN).await?;
    if let Ok(technical) = Uuid::parse_str(&terminal.user_id) {
        if let Some(before_user) = history::load_fields(&mut tx, USER, technical, &[], &["passwordHash"]).await? {
            sqlx::query(r#"update core."user" set display_name = $2 where id = $1"#)
                .bind(technical)
                .bind(technical_name(&station, &input.name))
                .execute(&mut *tx)
                .await?;
            record_update(&mut tx, &user, USER, technical, &before_user, &["passwordHash"]).await?;
        }
    }
    let updated = load_row(&mut tx, terminal.id).await?.ok_or_else(ForgaError::not_found)?;
    tx.commit().await?;
    audit(
        pool,
        &user,
        "info-terminal.changed",
        json!({
            "terminalId": updated.id.to_string(), "name": updated.name,
            "departmentsBefore": before_departments, "departmentsAfter": department_ids,
        }),
    )
    .await?;
    Ok(Json(terminal_dto(&updated, updated.key_encrypted.is_some())))
}

#[derive(Deserialize)]
struct LinkBody {
    purpose: Option<String>,
}

/// `POST /api/info-terminal/terminals/{id}/link` – the link again (to show, copy or open it); audit entry.
async fn show_link(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers).await?;
    let purpose = match body {
        Some(Json(value)) => {
            let input: LinkBody = parse_body(value)?;
            let purpose = input.purpose.unwrap_or_else(|| "show".into());
            if !["show", "copy", "open"].contains(&purpose.as_str()) {
                return Err(invalid("purpose", "Invalid option: expected one of \"show\"|\"copy\"|\"open\""));
            }
            purpose
        }
        None => "show".into(),
    };
    let pool = &auth.db.pool;
    let scope = Scope::load(pool, &user).await?;
    let terminal = load_visible(pool, &scope, &id).await?;
    scope.assert_manage(&terminal.department_ids)?;
    assert_active(&terminal)?;
    let base = public_url(&auth).await?;
    // E.g. the server key was changed: the device keeps working (hash), a new link is needed to show it again.
    let key = terminal
        .key_encrypted
        .as_deref()
        .and_then(|stored| decrypt_secret(stored, &secret(&auth).ok()?))
        .ok_or_else(|| ForgaError::conflict("info-terminal.linkUnavailable"))?;
    audit(
        pool,
        &user,
        "info-terminal.link-shown",
        json!({ "terminalId": terminal.id.to_string(), "name": terminal.name, "purpose": purpose }),
    )
    .await?;
    Ok(Json(json!({ "terminal": terminal_dto(&terminal, true), "url": terminal_link(&base, &key) })))
}

/// Writes departments that dropped out (a deleted department) like Nest's flush of the loaded entity does.
async fn sync_departments(conn: &mut PgConnection, terminal: &Terminal) -> ApiResult<()> {
    sqlx::query("update info_terminal.terminal set department_ids = $2 where id = $1")
        .bind(terminal.id)
        .bind(&terminal.department_ids)
        .execute(conn)
        .await?;
    Ok(())
}

/// `POST /api/info-terminal/terminals/{id}/rotate` – a new key; the old one stops working at once.
async fn rotate(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers).await?;
    let pool = &auth.db.pool;
    let scope = Scope::load(pool, &user).await?;
    let terminal = load_visible(pool, &scope, &id).await?;
    scope.assert_manage(&terminal.department_ids)?;
    assert_active(&terminal)?;
    let base = public_url(&auth).await?;
    let secret = secret(&auth)?;
    let key = generate_device_key();
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, TERMINAL, terminal.id, &[], HIDDEN).await?.unwrap_or_default();
    sync_departments(&mut tx, &terminal).await?;
    sqlx::query("update info_terminal.terminal set key_hash = $2, key_prefix = $3, key_encrypted = $4 where id = $1")
        .bind(terminal.id)
        .bind(hash_secret(&key))
        .bind(key.chars().take(10).collect::<String>())
        .bind(encrypt_secret(&key, &secret))
        .execute(&mut *tx)
        .await?;
    record_update(&mut tx, &user, TERMINAL, terminal.id, &before, HIDDEN).await?;
    let updated = load_row(&mut tx, terminal.id).await?.ok_or_else(ForgaError::not_found)?;
    tx.commit().await?;
    audit(pool, &user, "info-terminal.key-rotated", json!({ "terminalId": updated.id.to_string(), "name": updated.name })).await?;
    Ok(Json(json!({ "terminal": terminal_dto(&updated, true), "url": terminal_link(&base, &key) })))
}

/// `POST /api/info-terminal/terminals/{id}/revoke` – revoked at once and for good: the encrypted key is deleted, the
/// technical user deactivated; bookings stay.
async fn revoke(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&auth, &jar, &headers).await?;
    let pool = &auth.db.pool;
    let scope = Scope::load(pool, &user).await?;
    let terminal = load_visible(pool, &scope, &id).await?;
    scope.assert_manage(&terminal.department_ids)?;
    assert_active(&terminal)?;
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, TERMINAL, terminal.id, &[], HIDDEN).await?.unwrap_or_default();
    sync_departments(&mut tx, &terminal).await?;
    sqlx::query("update info_terminal.terminal set revoked_at = now(), revoked_by = $2, key_encrypted = null where id = $1")
        .bind(terminal.id)
        .bind(&user.display_name)
        .execute(&mut *tx)
        .await?;
    record_update(&mut tx, &user, TERMINAL, terminal.id, &before, HIDDEN).await?;
    if let Ok(technical) = Uuid::parse_str(&terminal.user_id) {
        if let Some(before_user) = history::load_fields(&mut tx, USER, technical, &[], &["passwordHash"]).await? {
            sqlx::query(r#"update core."user" set active = false where id = $1"#).bind(technical).execute(&mut *tx).await?;
            record_update(&mut tx, &user, USER, technical, &before_user, &["passwordHash"]).await?;
        }
    }
    let updated = load_row(&mut tx, terminal.id).await?.ok_or_else(ForgaError::not_found)?;
    tx.commit().await?;
    audit(pool, &user, "info-terminal.revoked", json!({ "terminalId": updated.id.to_string(), "name": updated.name })).await?;
    Ok(Json(terminal_dto(&updated, false)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_keys_have_the_prefix() {
        let key = generate_device_key();
        assert!(key.starts_with("fit_"));
        assert_eq!(key.len(), 4 + 43);
    }

    #[test]
    fn link_points_to_the_terminal_page() {
        assert_eq!(terminal_link("https://f.example", "fit_x"), "https://f.example/terminal#k=fit_x");
    }

    #[test]
    fn input_defaults_and_limits() {
        let ok = parse_input(
            json!({ "stationId": "018f0000-0000-7000-8000-000000000000", "name": "  Tablet  " }),
            false,
        )
        .unwrap();
        assert_eq!(ok.name, "Tablet");
        assert!(ok.allow_new_incident && ok.allow_training);
        assert_eq!(ok.language, "de");
        assert!(parse_input(json!({ "stationId": "x", "name": "a" }), false).is_err());
        assert!(parse_input(json!({ "name": "a" }), true).is_err());
        assert!(parse_input(json!({ "name": "a", "version": 1 }), true).is_ok());
    }

    #[test]
    fn device_keys_are_random_url_safe_and_checked_by_their_sha256() {
        let key = generate_device_key();
        assert!(key.starts_with("fit_"));
        assert!(key[4..].chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_ne!(generate_device_key(), key);
        assert_eq!(hash_secret(&key), hash_secret(&key));
        assert_ne!(hash_secret(&key), hash_secret(&format!("{key}x")));
        assert_eq!(hash_secret(&key).len(), 64);
    }
}
