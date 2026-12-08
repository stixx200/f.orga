//! Backup write routes (Nest `BackupController`): settings, target check, create / upload / verify / download /
//! delete of backups, restore check and start, restore status and dropping a kept previous database.
//!
//! Backups and restores are protocols and not historized (audit entries instead); the settings section
//! `backup.general` is, with the encrypted passphrase masked as `••••••` in `core.history`.
//!
//! **Real when `pg_dump` / `pg_restore` are on `PATH` or `FORGA_PG_BIN`:** create writes a Nest-compatible
//! `.forgabackup` (FORGABAK + frames + optional scrypt/AES-GCM); verify / restore-check decrypt, checksum and
//! `pg_restore --list`. Without the tools the Nest codes `backup.toolsMissing` / related dump errors apply.
//!
//! Restore: maintenance file + safety backup + clean (in-place) or swap path; status via token.
//! `FORGA_RESTORE_EXIT=off` finishes in-process (no process exit). Global API `503 maintenance`
//! middleware lives in `restore::maintenance_middleware` and is layered in `forga-server`.
//! Plugin packing / restore (`plugins.tgz`) stays stubbed: create writes `includes.plugins: false`.

use std::path::{Path as FsPath, PathBuf};

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, TimeZone, Utc};
use futures_util::StreamExt;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::crypto::{decrypt_secret, encrypt_secret, server_key};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor, HistoryEntry};
use forga_core::validate::{invalid, parse_body};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::Sha256;
use sqlx::{PgPool, Row};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use crate::{to_entry, BACKUP_MANAGE, ENTRY_COLUMNS};

pub(crate) const SETTINGS_SECTION: &str = "backup.general";
const EXTENSION: &str = ".forgabackup";
const MAGIC: &[u8] = b"FORGABAK";
const MAX_HEADER: usize = 64 * 1024;
pub(crate) const APP_VERSION: &str = "0.1.0";
const PASSPHRASE_MIN_LENGTH: usize = 12;

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/backup/settings", axum::routing::put(put_settings))
        .route("/api/backup/settings/test-target", post(test_target))
        .route("/api/backup/backups", post(create_backup))
        .route("/api/backup/backups/upload", post(upload))
        .route("/api/backup/backups/{id}", get(get_backup).delete(delete_backup))
        .route("/api/backup/backups/{id}/verify", post(verify))
        .route("/api/backup/backups/{id}/file", get(download))
        .route("/api/backup/restore/check", post(restore_check))
        .route("/api/backup/restore", post(restore_start))
        .route("/api/backup/restore/status", get(restore_status))
        .route("/api/backup/previous-databases/{name}", delete(drop_previous))
        .with_state(auth)
}

// ----- helpers -----

fn coded(status: StatusCode, code: &str) -> ForgaError {
    ForgaError::new(status, code)
}

fn bad(code: &str) -> ForgaError {
    ForgaError::bad_request(code)
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// CSRF, session and `backup.manage` (Nest: the whole controller needs `backup.manage`).
async fn manage(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    require_permission(auth, &user, BACKUP_MANAGE).await?;
    Ok(user)
}

/// Session and `backup.manage` for reads that stream (no CSRF header on a plain GET).
async fn manage_read(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_permission(auth, &user, BACKUP_MANAGE).await?;
    Ok(user)
}

/// Nest `Audit.log` (writes immediately; `impersonator_id` like Nest `UserContext.impersonatorId()`).
pub(crate) async fn audit(
    pool: &PgPool,
    user_id: Option<&str>,
    impersonator_id: Option<&str>,
    action: &str,
    details: Value,
) -> ApiResult<()> {
    sqlx::query(
        r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
           values ($1, now(), $2, $3, $4, $5)"#,
    )
    .bind(Uuid::now_v7())
    .bind(user_id)
    .bind(impersonator_id)
    .bind(action)
    .bind(details)
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) fn backup_root() -> Option<String> {
    std::env::var("FORGA_BACKUP_ROOT").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

pub(crate) fn instance_name() -> String {
    std::env::var("FORGA_INSTANCE").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| "forga".into())
}

// ----- target folder (Nest `rules.ts`) -----

/// The target folder below the root: relative, without `..`, never the root itself (`backup.pathOutsideRoot`).
fn resolve_target(root: &str, relative: &str) -> Result<PathBuf, &'static str> {
    const OUTSIDE: &str = "backup.pathOutsideRoot";
    let value = relative.trim();
    let windows_drive = value.len() >= 2 && value.as_bytes()[0].is_ascii_alphabetic() && value.as_bytes()[1] == b':';
    if value.is_empty() || value.contains('\0') || value.starts_with('/') || windows_drive {
        return Err(OUTSIDE);
    }
    let parts: Vec<&str> = value.split(['/', '\\']).collect();
    if parts.contains(&"..") {
        return Err(OUTSIDE);
    }
    let mut target = PathBuf::from(root);
    let base = target.clone();
    for part in parts.iter().filter(|p| !p.is_empty() && **p != ".") {
        target.push(part);
    }
    if target == base || !target.starts_with(&base) {
        return Err(OUTSIDE);
    }
    Ok(target)
}

/// Creates the target folder if needed and checks that it really lies below the root (also through links).
async fn ensure_target(root: &str, relative: &str) -> Result<PathBuf, &'static str> {
    let target = resolve_target(root, relative)?;
    let real_root = tokio::fs::canonicalize(root).await.map_err(|_| "backup.rootMissing")?;
    let mut existing = target.clone();
    while !tokio::fs::try_exists(&existing).await.unwrap_or(false) {
        if !existing.pop() || !existing.starts_with(root) {
            break;
        }
    }
    let real_existing = tokio::fs::canonicalize(&existing).await.unwrap_or_else(|_| real_root.clone());
    if real_existing != real_root && !real_existing.starts_with(&real_root) {
        return Err("backup.pathOutsideRoot");
    }
    tokio::fs::create_dir_all(&target).await.map_err(|_| "backup.targetNotWritable")?;
    let real_target = tokio::fs::canonicalize(&target).await.map_err(|_| "backup.targetNotWritable")?;
    if real_target == real_root || !real_target.starts_with(&real_root) {
        return Err("backup.pathOutsideRoot");
    }
    Ok(real_target)
}

/// A name of a backup file as uploaded or listed: no folders, no hidden files, our extension.
fn is_backup_file_name(name: &str) -> bool {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    first_ok
        && name.len() <= 201
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && name.ends_with(EXTENSION)
}

#[cfg(unix)]
pub(crate) fn free_bytes_pub(path: &FsPath) -> Option<i64> {
    free_bytes(path)
}

#[cfg(not(unix))]
pub(crate) fn free_bytes_pub(path: &FsPath) -> Option<i64> {
    free_bytes(path)
}

#[cfg(unix)]
fn free_bytes(path: &FsPath) -> Option<i64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `stat` a properly sized out-parameter.
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut stat) };
    (rc == 0).then(|| (stat.f_bavail as i64).saturating_mul(stat.f_frsize as i64))
}

#[cfg(not(unix))]
fn free_bytes(_: &FsPath) -> Option<i64> {
    None
}

// ----- settings (`backup.general`) -----

/// What the administrator sets up (`BackupSettings` with its defaults), as stored.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SettingsBody {
    target_path: Option<String>,
    schedule: Option<ScheduleBody>,
    keep_count: Option<i64>,
    keep_days: Option<i64>,
    verify_after_backup: Option<bool>,
    encryption: Option<bool>,
    include: Option<IncludeBody>,
    notify: Option<NotifyBody>,
    passphrase: Option<String>,
    passphrase_repeat: Option<String>,
    passphrase_kept_safe: Option<bool>,
    unencrypted_confirmed: Option<bool>,
}

#[derive(Deserialize)]
struct ScheduleBody {
    mode: Option<String>,
    time: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IncludeBody {
    plugins: Option<bool>,
    settings_copy: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NotifyBody {
    on_failure: Option<bool>,
    stale_hours: Option<i64>,
}

/// `BackupSettings.parse` of the form fields (no secrets).
fn parse_settings(body: &SettingsBody) -> ApiResult<Value> {
    let target_path = body.target_path.as_deref().map(str::trim).unwrap_or("forga");
    if target_path.is_empty() {
        return Err(invalid("targetPath", "Too small: expected string to have >=1 characters"));
    }
    if target_path.chars().count() > 200 {
        return Err(invalid("targetPath", "Too big: expected string to have <=200 characters"));
    }
    let mode = body.schedule.as_ref().and_then(|s| s.mode.as_deref()).unwrap_or("daily");
    if !["off", "daily", "weekdays"].contains(&mode) {
        return Err(invalid("schedule.mode", "Invalid option: expected one of \"off\"|\"daily\"|\"weekdays\""));
    }
    let time = body.schedule.as_ref().and_then(|s| s.time.as_deref()).unwrap_or("02:30");
    let b = time.as_bytes();
    let time_ok = b.len() == 5
        && b[2] == b':'
        && b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[3].is_ascii_digit()
        && b[4].is_ascii_digit()
        && matches!((b[0], b[1]), (b'0' | b'1', _) | (b'2', b'0'..=b'3'))
        && b[3] <= b'5';
    if !time_ok {
        return Err(invalid("schedule.time", "Invalid string: must match pattern /^([01]\\d|2[0-3]):[0-5]\\d$/"));
    }
    let int = |path: &str, value: Option<i64>, default: i64, min: i64, max: i64| -> ApiResult<i64> {
        let v = value.unwrap_or(default);
        if v < min {
            return Err(invalid(path, &format!("Too small: expected number to be >={min}")));
        }
        if v > max {
            return Err(invalid(path, &format!("Too big: expected number to be <={max}")));
        }
        Ok(v)
    };
    Ok(json!({
        "targetPath": target_path,
        "schedule": { "mode": mode, "time": time },
        "keepCount": int("keepCount", body.keep_count, 14, 1, 1000)?,
        "keepDays": int("keepDays", body.keep_days, 30, 0, 3650)?,
        "verifyAfterBackup": body.verify_after_backup.unwrap_or(true),
        "encryption": body.encryption.unwrap_or(true),
        "include": {
            "plugins": body.include.as_ref().and_then(|i| i.plugins).unwrap_or(true),
            "settingsCopy": body.include.as_ref().and_then(|i| i.settings_copy).unwrap_or(true),
        },
        "notify": {
            "onFailure": body.notify.as_ref().and_then(|n| n.on_failure).unwrap_or(true),
            "staleHours": int("notify.staleHours", body.notify.as_ref().and_then(|n| n.stale_hours), 36, 1, 24 * 30)?,
        },
    }))
}

/// The stored section: settings with defaults and the write-only fields.
pub(crate) struct Loaded {
    pub settings: Value,
    pub stored: Map<String, Value>,
}

impl Loaded {
    fn secret(&self, field: &str) -> Option<String> {
        self.stored.get(field).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
    }

    pub(crate) fn target_path(&self) -> String {
        self.settings["targetPath"].as_str().unwrap_or("forga").to_string()
    }

    pub(crate) fn encryption(&self) -> bool {
        self.settings["encryption"].as_bool().unwrap_or(true)
    }

    pub(crate) fn verify_after_backup(&self) -> bool {
        self.settings["verifyAfterBackup"].as_bool().unwrap_or(true)
    }

    pub(crate) fn schedule_mode(&self) -> &str {
        self.settings["schedule"]["mode"].as_str().unwrap_or("daily")
    }

    pub(crate) fn schedule_time(&self) -> &str {
        self.settings["schedule"]["time"].as_str().unwrap_or("02:30")
    }

    /// The stored passphrase; `None` without one or if it cannot be decrypted (server key missing or changed).
    pub(crate) fn passphrase(&self, auth: &AuthState) -> Option<String> {
        let key = server_key(auth.config.secret_key.as_deref())?;
        decrypt_secret(&self.secret("passphraseEncrypted")?, &key)
    }
}

/// Whether the administrator has saved `backup.general` at least once (Nest `loaded.saved`).
pub(crate) async fn settings_saved(pool: &PgPool) -> ApiResult<bool> {
    Ok(sqlx::query_scalar("select exists(select 1 from core.setting where section = $1)")
        .bind(SETTINGS_SECTION)
        .fetch_one(pool)
        .await?)
}

pub(crate) async fn load_settings(pool: &PgPool) -> ApiResult<Loaded> {
    let stored: Option<Value> = sqlx::query_scalar("select value from core.setting where section = $1")
        .bind(SETTINGS_SECTION)
        .fetch_optional(pool)
        .await?;
    let stored = match stored {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    // Defaults like `BackupSettings.parse` (a stored section that does not parse falls back to them).
    let body: SettingsBody = serde_json::from_value(Value::Object(stored.clone())).unwrap_or(SettingsBody {
        target_path: None,
        schedule: None,
        keep_count: None,
        keep_days: None,
        verify_after_backup: None,
        encryption: None,
        include: None,
        notify: None,
        passphrase: None,
        passphrase_repeat: None,
        passphrase_kept_safe: None,
        unencrypted_confirmed: None,
    });
    let settings = parse_settings(&body)?;
    Ok(Loaded { settings, stored })
}

pub(crate) fn settings_view(loaded: &Loaded, auth: &AuthState) -> Value {
    let encrypted = loaded.secret("passphraseEncrypted");
    let mut view = loaded.settings.clone();
    let object = view.as_object_mut().expect("settings are an object");
    object.insert("passphraseSet".into(), json!(encrypted.is_some()));
    object.insert("passphraseId".into(), loaded.stored.get("passphraseId").cloned().filter(Value::is_string).unwrap_or(Value::Null));
    object.insert("passphraseUnreadable".into(), json!(encrypted.is_some() && loaded.passphrase(auth).is_none()));
    view
}

/// Fingerprint of a passphrase shown with every backup (e.g. `3F9AC21B`): first 8 hex digits of an HMAC over a scrypt
/// hash (Nest `passphraseId`; N = 2^17, r = 8, p = 1).
fn passphrase_id(passphrase: &str) -> Option<String> {
    use unicode_normalization::UnicodeNormalization;
    let normalized: String = passphrase.nfc().collect();
    let params = scrypt::Params::new(17, 8, 1, 32).ok()?;
    let mut hash = [0u8; 32];
    scrypt::scrypt(normalized.as_bytes(), b"forga-backup passphrase id", &params, &mut hash).ok()?;
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&hash).ok()?;
    mac.update(b"id");
    Some(hex::encode(mac.finalize().into_bytes())[..8].to_uppercase())
}

/// Masks the write-only field of the section in a history value (`••••••`).
fn masked(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(field) = value.get_mut("passphraseEncrypted") {
        if field.as_str().is_some_and(|s| !s.is_empty()) {
            *field = json!("••••••");
        }
    }
    value
}

/// Writes the section like Nest `SettingsService.set` with its history entry (`core.setting`, key = section).
async fn save_settings(pool: &PgPool, user: &AuthedUser, value: Value) -> ApiResult<()> {
    persist_settings(pool, &HistoryActor::from(user), value).await
}

/// Nest `SettingsService.set` path used by UI saves and by system writes (e.g. first `instanceId`).
pub(crate) async fn persist_settings(pool: &PgPool, actor: &HistoryActor, value: Value) -> ApiResult<()> {
    let mut tx = pool.begin().await?;
    let before: Option<Value> = sqlx::query_scalar("select value from core.setting where section = $1 for update")
        .bind(SETTINGS_SECTION)
        .fetch_optional(&mut *tx)
        .await?;
    let changes = match &before {
        None => {
            sqlx::query("insert into core.setting (section, value, version) values ($1, $2, 1)")
                .bind(SETTINGS_SECTION)
                .bind(&value)
                .execute(&mut *tx)
                .await?;
            Some(json!({ "value": { "old": Value::Null, "new": masked(&value) } }))
        }
        Some(old) if old == &value => None,
        Some(old) => {
            sqlx::query("update core.setting set value = $2, version = version + 1 where section = $1")
                .bind(SETTINGS_SECTION)
                .bind(&value)
                .execute(&mut *tx)
                .await?;
            Some(json!({ "value": { "old": masked(old), "new": masked(&value) } }))
        }
    };
    if let Some(changes) = changes {
        history::record_history(
            &mut tx,
            actor,
            HistoryEntry {
                entity: "core.setting",
                entity_id: SETTINGS_SECTION.to_string(),
                parent: None,
                action: if before.is_none() { history::CREATED } else { history::UPDATED },
                changes,
            },
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// `PUT /api/backup/settings` – the passphrase is write-only; a new one needs the repetition and the confirmation that
/// it is kept safely.
async fn put_settings(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = manage(&auth, &jar, &headers).await?;
    let input: SettingsBody = parse_body(body)?;
    let settings = parse_settings(&input)?;
    let passphrase = input.passphrase.as_deref();
    if let Some(p) = passphrase {
        if p.chars().count() < PASSPHRASE_MIN_LENGTH {
            return Err(invalid("passphrase", &format!("Too small: expected string to have >={PASSPHRASE_MIN_LENGTH} characters")));
        }
        if p.chars().count() > 500 {
            return Err(invalid("passphrase", "Too big: expected string to have <=500 characters"));
        }
    }
    if input.passphrase_repeat.as_deref().is_some_and(|p| p.chars().count() > 500) {
        return Err(invalid("passphraseRepeat", "Too big: expected string to have <=500 characters"));
    }
    let pool = &auth.db.pool;
    if let Some(root) = backup_root().or_else(|| Some("/backups".into())) {
        if let Err(code) = resolve_target(&root, settings["targetPath"].as_str().unwrap_or("forga")) {
            return Err(bad(code));
        }
    }
    let loaded = load_settings(pool).await?;
    let mut encrypted = loaded.secret("passphraseEncrypted");
    let mut fingerprint = loaded.stored.get("passphraseId").cloned().filter(Value::is_string).unwrap_or(Value::Null);
    if let Some(passphrase) = passphrase.filter(|p| !p.is_empty()) {
        if Some(passphrase) != input.passphrase_repeat.as_deref() {
            return Err(bad("backup.passphraseMismatch"));
        }
        if !input.passphrase_kept_safe.unwrap_or(false) {
            return Err(bad("backup.passphraseNotConfirmed"));
        }
        let key = server_key(auth.config.secret_key.as_deref()).ok_or_else(|| bad("backup.noSecretKey"))?;
        encrypted = encrypt_secret(passphrase, &key);
        let owned = passphrase.to_string();
        fingerprint = tokio::task::spawn_blocking(move || passphrase_id(&owned))
            .await
            .ok()
            .flatten()
            .map_or(Value::Null, Value::String);
    }
    if settings["encryption"] == json!(false) && loaded.encryption() && !input.unencrypted_confirmed.unwrap_or(false) {
        return Err(bad("backup.unencryptedNotConfirmed"));
    }
    // The encrypted passphrase is write-only: an empty value keeps the stored one.
    let mut value = settings;
    let object = value.as_object_mut().expect("settings are an object");
    if let Some(encrypted) = encrypted {
        object.insert("passphraseEncrypted".into(), json!(encrypted));
    }
    object.insert("passphraseId".into(), fingerprint);
    if let Some(instance) = loaded.stored.get("instanceId") {
        object.insert("instanceId".into(), instance.clone());
    }
    save_settings(pool, &user, value).await?;
    let loaded = load_settings(pool).await?;
    Ok(Json(settings_view(&loaded, &auth)))
}

/// Nest `BackupsService.checkTarget` – path, writable probe, free bytes.
pub(crate) async fn check_target(pool: &PgPool, target_path: Option<&str>) -> Value {
    let checked_at = iso(Utc::now());
    let Some(root) = backup_root() else {
        return json!({ "path": "", "writable": false, "freeBytes": null, "error": "backup.notConfigured", "checkedAt": checked_at });
    };
    let loaded = match load_settings(pool).await {
        Ok(l) => l,
        Err(_) => {
            return json!({
                "path": "", "writable": false, "freeBytes": null,
                "error": "backup.targetNotWritable", "checkedAt": checked_at
            });
        }
    };
    let relative = target_path.map(str::to_string).unwrap_or_else(|| loaded.target_path());
    let fallback = PathBuf::from(&root).join(&relative);
    match ensure_target(&root, &relative).await {
        Ok(path) => {
            let probe = path.join(format!(".forga-write-test-{}", std::process::id()));
            let wrote = tokio::fs::write(&probe, "f.orga").await;
            let _ = tokio::fs::remove_file(&probe).await;
            match wrote {
                Ok(()) => json!({
                    "path": path.to_string_lossy(),
                    "writable": true,
                    "freeBytes": free_bytes(&path),
                    "error": null,
                    "checkedAt": checked_at,
                }),
                Err(_) => json!({
                    "path": path.to_string_lossy(),
                    "writable": false,
                    "freeBytes": null,
                    "error": "backup.targetNotWritable",
                    "checkedAt": checked_at,
                }),
            }
        }
        Err(code) => json!({
            "path": fallback.to_string_lossy(),
            "writable": false,
            "freeBytes": null,
            "error": code,
            "checkedAt": checked_at,
        }),
    }
}

/// `POST /api/backup/settings/test-target` – writes and deletes a test file in the (given or saved) target folder.
async fn test_target(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    manage(&auth, &jar, &headers).await?;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        target_path: Option<String>,
    }
    let input: Input = parse_body(body)?;
    if input.target_path.as_deref().is_some_and(|p| p.chars().count() > 200) {
        return Err(invalid("targetPath", "Too big: expected string to have <=200 characters"));
    }
    Ok(Json(check_target(&auth.db.pool, input.target_path.as_deref()).await))
}

// ----- backups -----

async fn find_run(pool: &PgPool, id: &str) -> ApiResult<sqlx::postgres::PgRow> {
    let not_found = || coded(StatusCode::NOT_FOUND, "backup.notFound");
    let id = Uuid::parse_str(id).map_err(|_| not_found())?;
    let row = sqlx::query(&format!("select {ENTRY_COLUMNS}, target_path from backup.run where id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(not_found)?;
    if row.get::<String, _>("status") == "deleted" {
        return Err(not_found());
    }
    Ok(row)
}

/// The target folder (created if needed); `backup.notConfigured` without `FORGA_BACKUP_ROOT`.
pub(crate) async fn target_dir(loaded: &Loaded) -> ApiResult<PathBuf> {
    let root = backup_root().ok_or_else(|| bad("backup.notConfigured"))?;
    ensure_target(&root, &loaded.target_path()).await.map_err(bad)
}

/// Path of the file of a backup; `backup.fileMissing` if it is gone.
async fn file_of(pool: &PgPool, run: &sqlx::postgres::PgRow) -> ApiResult<PathBuf> {
    let status: String = run.get("status");
    let file_name: Option<String> = run.get("file_name");
    let Some(file_name) = file_name.filter(|_| status != "failed" && status != "running") else {
        return Err(bad("backup.fileMissing"));
    };
    let target = target_dir(&load_settings(pool).await?).await?;
    let path = target.join(file_name);
    match tokio::fs::metadata(&path).await {
        Ok(meta) if meta.is_file() => Ok(path),
        _ => Err(bad("backup.fileMissing")),
    }
}

pub(crate) async fn is_running(pool: &PgPool) -> ApiResult<bool> {
    Ok(sqlx::query_scalar("select exists(select 1 from backup.run where status = 'running')")
        .fetch_one(pool)
        .await?)
}

async fn entry_by_id(pool: &PgPool, id: Uuid) -> ApiResult<Value> {
    let row = sqlx::query(&format!("select {ENTRY_COLUMNS} from backup.run where id = $1"))
        .bind(id)
        .fetch_one(pool)
        .await?;
    Ok(to_entry(&row))
}

/// `GET /api/backup/backups/{id}`.
async fn get_backup(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    manage_read(&auth, &jar, &headers).await?;
    let run = find_run(&auth.db.pool, &id).await?;
    Ok(Json(to_entry(&run)))
}

#[derive(Deserialize)]
struct NowBody {
    verify: Option<bool>,
    passphrase: Option<String>,
}

/// `POST /api/backup/backups` – „Jetzt sichern“: records the run (status `running`) and answers `202`; the
/// background step runs `pg_dump` into a `.forgabackup` when the tool is available.
async fn create_backup(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = manage(&auth, &jar, &headers).await?;
    let input: NowBody = parse_body(body)?;
    if input.passphrase.as_deref().is_some_and(|p| p.chars().count() > 500) {
        return Err(invalid("passphrase", "Too big: expected string to have <=500 characters"));
    }
    let verify = input.verify.unwrap_or(true);
    let pool = &auth.db.pool;
    if is_running(pool).await? {
        return Err(ForgaError::conflict("backup.running"));
    }
    let loaded = load_settings(pool).await?;
    let target = target_dir(&loaded).await?;
    let passphrase = if loaded.encryption() {
        input.passphrase.filter(|p| !p.is_empty()).or_else(|| loaded.passphrase(&auth))
    } else {
        None
    };
    if loaded.encryption() && passphrase.is_none() {
        return Err(bad("backup.noPassphrase"));
    }
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into backup.run (id, trigger, user_id, user_name, started_at, status, target_path, encrypted, instance, app_version)
           values ($1, 'manual', $2, $3, now(), 'running', $4, $5, $6, $7)"#,
    )
    .bind(id)
    .bind(user.id.to_string())
    .bind(&user.display_name)
    .bind(loaded.target_path())
    .bind(passphrase.is_some())
    .bind(instance_name())
    .bind(APP_VERSION)
    .execute(pool)
    .await?;
    let entry = entry_by_id(pool, id).await?;

    let auth = auth.clone();
    let user_id = user.id.to_string();
    tokio::spawn(async move {
        let loaded = match load_settings(&auth.db.pool).await {
            Ok(l) => l,
            Err(error) => {
                tracing::error!(?error, "loading settings for backup failed");
                return;
            }
        };
        if let Err(error) = crate::ops::run_create(
            &auth,
            id,
            target,
            &loaded,
            passphrase,
            verify,
            "manual",
            Some(&user_id),
        )
        .await
        {
            tracing::warn!(code = %error.code, detail = ?error.detail, "backup create finished with error");
        }
    });
    Ok((StatusCode::ACCEPTED, Json(entry)))
}

#[derive(Deserialize)]
struct UploadQuery {
    name: Option<String>,
}

/// Header of a backup file (`FORGABAK`, length, JSON), `None` for other files.
async fn read_header(path: &FsPath) -> Option<Value> {
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let mut start = [0u8; 12];
    file.read_exact(&mut start).await.ok()?;
    if &start[..8] != MAGIC {
        return None;
    }
    let length = u32::from_be_bytes([start[8], start[9], start[10], start[11]]) as usize;
    if !(2..=MAX_HEADER).contains(&length) {
        return None;
    }
    let mut json = vec![0u8; length];
    file.read_exact(&mut json).await.ok()?;
    let header: Value = serde_json::from_slice(&json).ok()?;
    (header.get("app").and_then(Value::as_str) == Some("f.orga")).then_some(header)
}

/// `POST /api/backup/backups/upload?name=…` – body: the file (`application/octet-stream`) into the target folder.
async fn upload(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<UploadQuery>,
    body: Body,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = manage(&auth, &jar, &headers).await?;
    let name = query.name.unwrap_or_default();
    if !is_backup_file_name(&name) {
        return Err(bad("backup.invalidFileName"));
    }
    let pool = &auth.db.pool;
    let loaded = load_settings(pool).await?;
    let target = target_dir(&loaded).await?;
    let path = target.join(&name);
    if tokio::fs::metadata(&path).await.is_ok() {
        return Err(ForgaError::conflict("backup.fileExists"));
    }
    let length = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<i64>().ok());
    if let (Some(length), Some(free)) = (length, free_bytes(&target)) {
        if length > free {
            return Err(bad("backup.diskFull"));
        }
    }
    let part = target.join(format!("{name}.part"));
    let written = async {
        let mut file = tokio::fs::OpenOptions::new().write(true).create_new(true).open(&part).await?;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(std::io::Error::other)?;
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        file.sync_all().await
    }
    .await;
    if let Err(error) = written {
        let _ = tokio::fs::remove_file(&part).await;
        tracing::error!(?error, "backup upload failed");
        return Err(bad("backup.targetNotWritable"));
    }
    let Some(header) = read_header(&part).await else {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(bad("backup.notABackup"));
    };
    if let Err(error) = tokio::fs::rename(&part, &path).await {
        let _ = tokio::fs::remove_file(&part).await;
        tracing::error!(?error, "backup upload rename failed");
        return Err(bad("backup.targetNotWritable"));
    }
    let size = tokio::fs::metadata(&path).await.map(|m| m.len() as i64).unwrap_or(0);
    let created_at = header
        .get("createdAt")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map_or_else(Utc::now, |t| t.with_timezone(&Utc));
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into backup.run (id, file_name, target_path, trigger, user_id, user_name, started_at, finished_at, size,
                                   status, encrypted, passphrase_id, instance, app_version)
           values ($1, $2, $3, 'upload', $4, $5, $6, $6, $7, 'ok', $8, $9, $10, $11)"#,
    )
    .bind(id)
    .bind(&name)
    .bind(loaded.target_path())
    .bind(user.id.to_string())
    .bind(&user.display_name)
    .bind(created_at)
    .bind(size)
    .bind(header.get("encryption").is_some_and(|e| !e.is_null()))
    .bind(header.get("passphraseId").and_then(Value::as_str))
    .bind(header.get("instance").and_then(Value::as_str))
    .bind(header.get("appVersion").and_then(Value::as_str))
    .execute(pool)
    .await?;
    audit(pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "backup.uploaded", json!({ "backupId": id.to_string(), "fileName": name, "size": size })).await?;
    Ok((StatusCode::CREATED, Json(entry_by_id(pool, id).await?)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VerifyBody {
    passphrase: Option<String>,
    restore_test: Option<bool>,
}

/// `POST /api/backup/backups/{id}/verify` – decrypts the archive and runs `pg_restore --list` when tools exist.
async fn verify(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = manage(&auth, &jar, &headers).await?;
    let input: VerifyBody = parse_body(body)?;
    if input.passphrase.as_deref().is_some_and(|p| p.chars().count() > 500) {
        return Err(invalid("passphrase", "Too big: expected string to have <=500 characters"));
    }
    let restore_test = input.restore_test.unwrap_or(false);
    let pool = &auth.db.pool;
    let run = find_run(pool, &id).await?;
    let path = file_of(pool, &run).await?;
    let loaded = load_settings(pool).await?;
    let encrypted = run.get::<Option<bool>, _>("encrypted").unwrap_or(false);
    let passphrase = if encrypted {
        input.passphrase.filter(|p| !p.is_empty()).or_else(|| loaded.passphrase(&auth))
    } else {
        None
    };
    let verification = crate::ops::verify_file(&path, passphrase.as_deref(), restore_test, &auth, &Value::Null).await;
    let run_id: Uuid = run.get("id");
    sqlx::query("update backup.run set verification = $2 where id = $1")
        .bind(run_id)
        .bind(&verification)
        .execute(pool)
        .await?;
    let ok = verification.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let restore_tested = verification.get("restoreTested").and_then(Value::as_bool).unwrap_or(false);
    let action = if !ok {
        "backup.verify-failed"
    } else if restore_tested {
        "backup.restore-tested"
    } else {
        "backup.verified"
    };
    audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        action,
        json!({
            "backupId": run_id.to_string(),
            "fileName": run.get::<Option<String>, _>("file_name"),
            "error": verification.get("error").cloned().unwrap_or(Value::Null),
        }),
    )
    .await?;
    Ok(Json(entry_by_id(pool, run_id).await?))
}

/// `GET /api/backup/backups/{id}/file` – the file as it lies in the target folder (encrypted); audit entry.
async fn download(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Response> {
    let user = manage_read(&auth, &jar, &headers).await?;
    let pool = &auth.db.pool;
    let run = find_run(pool, &id).await?;
    let path = file_of(pool, &run).await?;
    let size = tokio::fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0);
    let file_name: String = run.get::<Option<String>, _>("file_name").unwrap_or_default();
    let run_id: Uuid = run.get("id");
    audit(pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "backup.downloaded", json!({ "backupId": run_id.to_string(), "fileName": file_name })).await?;
    let file = tokio::fs::File::open(&path).await.map_err(|_| bad("backup.fileMissing"))?;
    let stream = futures_util::stream::unfold(file, |mut file| async move {
        let mut buffer = vec![0u8; 64 * 1024];
        match file.read(&mut buffer).await {
            Ok(0) => None,
            Ok(n) => {
                buffer.truncate(n);
                Some((Ok::<_, std::io::Error>(axum::body::Bytes::from(buffer)), file))
            }
            Err(error) => Some((Err(error), file)),
        }
    });
    let mut response = Response::new(Body::from_stream(stream));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{file_name}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    Ok(response)
}

/// `DELETE /api/backup/backups/{id}` – removes the file, keeps the record as `deleted`.
async fn delete_backup(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = manage(&auth, &jar, &headers).await?;
    let pool = &auth.db.pool;
    let run = find_run(pool, &id).await?;
    let status: String = run.get("status");
    if run.get::<String, _>("trigger") == "foreign" {
        return Err(bad("backup.foreignNotDeletable"));
    }
    if status == "running" {
        return Err(ForgaError::conflict("backup.running"));
    }
    let file_name: Option<String> = run.get("file_name");
    if let (Some(name), "ok") = (&file_name, status.as_str()) {
        let target = target_dir(&load_settings(pool).await?).await?;
        let _ = tokio::fs::remove_file(target.join(name)).await;
    }
    let run_id: Uuid = run.get("id");
    sqlx::query("update backup.run set status = 'deleted', deleted_at = now() where id = $1")
        .bind(run_id)
        .execute(pool)
        .await?;
    audit(pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "backup.deleted", json!({ "backupId": run_id.to_string(), "fileName": file_name })).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ----- restore -----

/// Brigade names are compared without surrounding spaces and case.
fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

async fn brigade_name(pool: &PgPool) -> ApiResult<Option<String>> {
    let value: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'brigade'")
        .fetch_optional(pool)
        .await?;
    Ok(value.and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_string)).filter(|n| !n.is_empty()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestoreBody {
    backup_id: String,
    passphrase: Option<String>,
    confirm_name: Option<String>,
    users_informed: Option<bool>,
    real_data_reason: Option<String>,
}

fn restore_input(body: Value, full: bool) -> ApiResult<RestoreBody> {
    let input: RestoreBody = parse_body(body)?;
    if input.backup_id.len() != 36 || Uuid::parse_str(&input.backup_id).is_err() {
        return Err(invalid("backupId", "Invalid UUID"));
    }
    if input.passphrase.as_deref().is_some_and(|p| p.chars().count() > 500) {
        return Err(invalid("passphrase", "Too big: expected string to have <=500 characters"));
    }
    if full {
        match &input.confirm_name {
            None => return Err(invalid("confirmName", "Invalid input: expected string, received undefined")),
            Some(n) if n.chars().count() > 300 => {
                return Err(invalid("confirmName", "Too big: expected string to have <=300 characters"));
            }
            _ => {}
        }
        if input.users_informed != Some(true) {
            return Err(invalid("usersInformed", "Invalid input: expected true"));
        }
        if input.real_data_reason.as_deref().is_some_and(|r| r.trim().chars().count() > 500) {
            return Err(invalid("realDataReason", "Too big: expected string to have <=500 characters"));
        }
    }
    Ok(input)
}

/// `POST /api/backup/restore/check` – step „Prüfen“: reads the manifest and verifies the dump TOC when tools exist.
async fn restore_check(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    manage(&auth, &jar, &headers).await?;
    let input = restore_input(body, false)?;
    let pool = &auth.db.pool;
    let run = find_run(pool, &input.backup_id).await?;
    let path = file_of(pool, &run).await?;
    let passphrase = input.passphrase.filter(|p| !p.is_empty());
    let passphrase = passphrase.as_deref();
    let manifest = crate::ops::read_manifest_value(&path, passphrase)
        .await
        .map_err(backup_err)?;
    let verification = crate::ops::verify_file(&path, passphrase, false, &auth, &manifest).await;
    let run_id: Uuid = run.get("id");
    sqlx::query("update backup.run set verification = $2 where id = $1")
        .bind(run_id)
        .bind(&verification)
        .execute(pool)
        .await?;
    let entry = entry_by_id(pool, run_id).await?;
    let current = crate::pg::current_counts(pool).await.map_err(backup_err)?;
    let method = if crate::pg::can_create_database(pool).await {
        "swap"
    } else {
        "clean"
    };
    let stage = std::env::var("FORGA_STAGE").unwrap_or_else(|_| "production".into());
    let real_data = stage == "test"
        && match manifest.get("stage").and_then(Value::as_str) {
            Some("production") => true,
            Some(_) => false,
            None => {
                let loaded = load_settings(pool).await?;
                let ours = loaded.stored.get("instanceId").and_then(Value::as_str);
                manifest.get("instanceId").and_then(Value::as_str) != ours
            }
        };
    Ok(Json(json!({
        "entry": entry,
        "manifest": manifest,
        "verification": verification,
        "current": current,
        "runningVersion": APP_VERSION,
        "brigadeName": brigade_name(pool).await?,
        "restoreMethod": method,
        "realData": real_data,
    })))
}

fn backup_err(error: crate::format::BackupError) -> ForgaError {
    ForgaError::bad_request(&error.code)
}

/// `POST /api/backup/restore` – maintenance, safety backup, clean or swap restore (Nest `RestoreService.start`).
async fn restore_start(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = manage(&auth, &jar, &headers).await?;
    let input = restore_input(body, true)?;
    let pool = &auth.db.pool;
    if is_running(pool).await? {
        return Err(ForgaError::conflict("backup.running"));
    }
    let run = find_run(pool, &input.backup_id).await?;
    let path = file_of(pool, &run).await?;
    let brigade = brigade_name(pool).await?;
    if !brigade.as_deref().is_some_and(|b| same_name(b, input.confirm_name.as_deref().unwrap_or(""))) {
        return Err(bad("backup.confirmNameMismatch"));
    }
    let passphrase = input.passphrase.filter(|p| !p.is_empty());
    let passphrase = passphrase.as_deref();
    let manifest = crate::ops::read_manifest_value(&path, passphrase)
        .await
        .map_err(backup_err)?;
    let (compatible, missing) = crate::ops::compatibility(&manifest);
    if !compatible && missing.is_empty() {
        return Err(ForgaError::new(StatusCode::BAD_REQUEST, "backup.newerVersion")
            .with_params(json!({ "version": manifest.get("appVersion").cloned().unwrap_or(Value::Null) })));
    }
    if !missing.is_empty() {
        return Err(ForgaError::new(StatusCode::BAD_REQUEST, "backup.missingModules"));
    }
    if crate::pg::pg_tool("pg_restore").await.is_none() {
        return Err(bad("backup.toolsMissing"));
    }
    let loaded = load_settings(pool).await?;
    let safety_passphrase = if loaded.encryption() {
        loaded.passphrase(&auth).or_else(|| passphrase.map(str::to_string))
    } else {
        None
    };
    if loaded.encryption() && safety_passphrase.is_none() {
        return Err(bad("backup.noPassphrase"));
    }
    let _ = target_dir(&loaded).await?;
    let stage = std::env::var("FORGA_STAGE").unwrap_or_else(|_| "production".into());
    let real_data = stage == "test"
        && match manifest.get("stage").and_then(Value::as_str) {
            Some("production") => true,
            Some(_) => false,
            None => {
                let ours = loaded.stored.get("instanceId").and_then(Value::as_str);
                manifest.get("instanceId").and_then(Value::as_str) != ours
            }
        };
    let file_name: String = run.get::<Option<String>, _>("file_name").unwrap_or_default();
    let run_id: Uuid = run.get("id");
    let token = crate::restore::start(
        &auth,
        &user,
        &path,
        &file_name,
        run_id,
        passphrase,
        safety_passphrase.as_deref(),
        &manifest,
        real_data,
        input.real_data_reason.as_deref(),
    )
    .await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "token": token }))))
}

/// `GET /api/backup/restore/status?token=…` – public in Nest (works during maintenance).
async fn restore_status(Query(query): Query<std::collections::HashMap<String, String>>) -> ApiResult<Json<Value>> {
    let token = query.get("token").map(String::as_str).unwrap_or("");
    crate::restore::progress(token)
        .map(Json)
        .ok_or_else(|| coded(StatusCode::NOT_FOUND, "backup.restoreNotFound"))
}

// ----- previous databases -----

/// Name of the database of the server (path of `DATABASE_URL`).
pub(crate) fn database_name(database_url: &str) -> String {
    let without_query = database_url.split('?').next().unwrap_or("");
    let name = without_query.rsplit('/').next().unwrap_or("");
    if name.is_empty() || without_query.ends_with("//") { "postgres".into() } else { name.to_string() }
}

/// Nest `stampOf`: when a stamped database (`<db>_<kind>_<yyyymmdd_hhmmss>`) was created; `None` for other names.
pub(crate) fn stamp_of(name: &str, database: &str, kind: &str) -> Option<DateTime<Utc>> {
    let prefix = format!("{database}_{kind}_");
    let rest = name.strip_prefix(&prefix)?;
    let b = rest.as_bytes();
    if b.len() != 15 || b[8] != b'_' || !b.iter().enumerate().all(|(i, c)| i == 8 || c.is_ascii_digit()) {
        return None;
    }
    let y: i32 = rest[0..4].parse().ok()?;
    let m: u32 = rest[4..6].parse().ok()?;
    let d: u32 = rest[6..8].parse().ok()?;
    let h: u32 = rest[9..11].parse().ok()?;
    let min: u32 = rest[11..13].parse().ok()?;
    let s: u32 = rest[13..15].parse().ok()?;
    Utc.with_ymd_and_hms(y, m, d, h, min, s).single()
}

/// `<db>_before_<yyyymmdd_hhmmss>` (Nest `stampOf(name, database, 'before')`).
fn is_previous_database(name: &str, database: &str) -> bool {
    stamp_of(name, database, "before").is_some()
}

/// Drops previous / leftover restore databases older than the Nest thresholds (7 days for `_before_`, 24h for
/// `_restore_` / `_restoretest_`). Returns how many databases were dropped.
pub(crate) async fn clean_up_restore_databases(pool: &PgPool, database_url: &str, now: DateTime<Utc>) -> ApiResult<u64> {
    let database = database_name(database_url);
    let names: Vec<String> = sqlx::query_scalar("select datname from pg_database order by datname desc")
        .fetch_all(pool)
        .await?;
    let mut dropped = 0u64;
    for name in names {
        let age = stamp_of(&name, &database, "before")
            .map(|at| (now - at, KEEP_PREVIOUS_DAYS))
            .or_else(|| {
                stamp_of(&name, &database, "restore")
                    .or_else(|| stamp_of(&name, &database, "restoretest"))
                    .map(|at| (now - at, KEEP_RESTORE_HOURS))
            });
        let Some((age, limit)) = age else { continue };
        if age <= limit {
            continue;
        }
        match sqlx::query(&format!("drop database if exists {} with (force)", crate::pg::quote_ident(&name)))
            .execute(pool)
            .await
        {
            Ok(_) => {
                dropped += 1;
                let _ = audit(pool, None, None, "backup.previous-database-dropped", json!({ "database": name })).await;
            }
            Err(error) => tracing::warn!(?error, database = %name, "dropping restore database failed"),
        }
    }
    Ok(dropped)
}

const KEEP_PREVIOUS_DAYS: chrono::TimeDelta = chrono::TimeDelta::days(7);
const KEEP_RESTORE_HOURS: chrono::TimeDelta = chrono::TimeDelta::hours(24);

/// `DELETE /api/backup/previous-databases/{name}` – „Alte Datenbank löschen“: the database kept after a restore.
async fn drop_previous(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    let user = manage(&auth, &jar, &headers).await?;
    let pool = &auth.db.pool;
    let database = database_name(&auth.config.database_url);
    let names: Vec<String> = sqlx::query_scalar("select datname from pg_database order by datname desc")
        .fetch_all(pool)
        .await?;
    if !is_previous_database(&name, &database) || !names.contains(&name) {
        return Err(coded(StatusCode::NOT_FOUND, "backup.notFound"));
    }
    sqlx::query(&format!("drop database if exists {} with (force)", crate::pg::quote_ident(&name)))
        .execute(pool)
        .await?;
    audit(pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "backup.previous-database-dropped", json!({ "database": name })).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_stays_below_the_root() {
        assert_eq!(resolve_target("/backups", "forga").unwrap(), PathBuf::from("/backups/forga"));
        assert_eq!(resolve_target("/backups", "a/./b//c").unwrap(), PathBuf::from("/backups/a/b/c"));
        for bad in ["", "/etc", "../x", "a/../../x", "C:\\x", ".", "a\0b"] {
            assert!(resolve_target("/backups", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn target_folder_accepts_folders_below_the_root_only() {
        assert_eq!(resolve_target("/backups", "forga").unwrap(), PathBuf::from("/backups/forga"));
        assert_eq!(resolve_target("/backups/", "real/daily").unwrap(), PathBuf::from("/backups/real/daily"));
        for bad in ["", " ", "..", "../etc", "a/../../etc", "/etc", "C:\\temp", ".", "./", "a/.."] {
            assert_eq!(resolve_target("/backups", bad), Err("backup.pathOutsideRoot"), "{bad:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn target_folder_refuses_links_pointing_outside_the_root() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(base.path().join("outside")).unwrap();
        std::os::unix::fs::symlink(base.path().join("outside"), root.join("escape")).unwrap();
        let root = root.to_str().unwrap();
        assert_eq!(ensure_target(root, "escape").await, Err("backup.pathOutsideRoot"));
        assert_eq!(ensure_target(root, "escape/deeper").await, Err("backup.pathOutsideRoot"));
        assert!(!base.path().join("outside/deeper").exists(), "nothing is created behind the link");
        assert!(ensure_target(root, "forga/real").await.unwrap().ends_with("root/forga/real"));
    }

    #[test]
    fn only_plain_backup_file_names_are_accepted() {
        assert!(is_backup_file_name("forga-real-2026-10-28_0230.forgabackup"));
        for bad in ["../x.forgabackup", ".hidden.forgabackup", "a/b.forgabackup", "dump.sql", "x.forgabackup.part"] {
            assert!(!is_backup_file_name(bad), "{bad}");
        }
    }

    #[test]
    fn backup_file_names() {
        assert!(is_backup_file_name("forga-real-2026-10-28_0230.forgabackup"));
        assert!(!is_backup_file_name(".hidden.forgabackup"));
        assert!(!is_backup_file_name("a/b.forgabackup"));
        assert!(!is_backup_file_name("x.tar"));
    }

    #[test]
    fn previous_database_names() {
        assert!(is_previous_database("forga_before_20261124_103000", "forga"));
        assert!(!is_previous_database("forga_before_20261124", "forga"));
        assert!(!is_previous_database("other_before_20261124_103000", "forga"));
        assert_eq!(database_name("postgres://u:p@host:5432/forga?sslmode=disable"), "forga");
        assert_eq!(
            stamp_of("forga_before_20261124_103000", "forga", "before"),
            Some(Utc.with_ymd_and_hms(2026, 11, 24, 10, 30, 0).unwrap())
        );
        assert!(stamp_of("forga_restore_20261124_103000", "forga", "restore").is_some());
        assert!(stamp_of("forga_restoretest_20261124_103000", "forga", "restoretest").is_some());
    }

    #[test]
    fn settings_defaults_and_ranges() {
        let body: SettingsBody = serde_json::from_value(json!({})).unwrap();
        let value = parse_settings(&body).unwrap();
        assert_eq!(value["keepCount"], 14);
        assert_eq!(value["schedule"]["time"], "02:30");
        let body: SettingsBody = serde_json::from_value(json!({ "keepCount": 0 })).unwrap();
        assert!(parse_settings(&body).is_err());
        let body: SettingsBody = serde_json::from_value(json!({ "schedule": { "time": "24:00" } })).unwrap();
        assert!(parse_settings(&body).is_err());
    }

    #[test]
    fn secret_is_masked_in_history() {
        let value = json!({ "targetPath": "forga", "passphraseEncrypted": "v1.x.y.z" });
        assert_eq!(masked(&value)["passphraseEncrypted"], "••••••");
        assert_eq!(masked(&value)["targetPath"], "forga");
    }
}
