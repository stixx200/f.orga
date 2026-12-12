//! Backup HTTP routes (list / status / settings reads; writes in `write`; scheduled job in `jobs`).

mod audit_references;
pub mod cli;
mod digest;
mod format;
mod jobs;
mod ops;
mod pg;
mod register_meta;
mod restore;
mod write;

/// Registers backup audit reference resolvers.
pub fn register_audit_references() {
    audit_references::register_audit_references();
}

pub use digest::register_digest;
pub use jobs::register_jobs;
pub use register_meta::register as register_register_meta;
pub use restore::bootstrap as bootstrap_restore;
pub use restore::maintenance_middleware;

use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Utc};
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use forga_core::guard::{require_permission, require_user};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

pub(crate) const BACKUP_MANAGE: &str = "backup.manage";

/// Columns of `to_entry`.
pub(crate) const ENTRY_COLUMNS: &str = "id, file_name, trigger, user_name, started_at, finished_at, size, status, \
    error_code, encrypted, passphrase_id, instance, app_version, keep_until, verification";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/backup/backups", get(backups))
        .route("/api/backup/settings", get(settings))
        .route("/api/backup/status", get(status))
        .with_state(auth.clone())
        .merge(write::routes(auth))
}

fn iso(ts: Option<DateTime<Utc>>) -> Value {
    match ts {
        Some(t) => json!(t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        None => Value::Null,
    }
}

pub(crate) fn to_entry(r: &sqlx::postgres::PgRow) -> Value {
    let started: DateTime<Utc> = r.get("started_at");
    let finished: Option<DateTime<Utc>> = r.get("finished_at");
    let duration_ms = finished.map(|f| (f - started).num_milliseconds());
    let verification: Option<Value> = r.get("verification");
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "fileName": r.get::<Option<String>, _>("file_name"),
        "trigger": r.get::<String, _>("trigger"),
        "userName": r.get::<Option<String>, _>("user_name"),
        "startedAt": started.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "durationMs": duration_ms,
        "size": r.get::<Option<i64>, _>("size"),
        "status": r.get::<String, _>("status"),
        "errorCode": r.get::<Option<String>, _>("error_code"),
        "encrypted": r.get::<Option<bool>, _>("encrypted"),
        "passphraseId": r.get::<Option<String>, _>("passphrase_id"),
        "instance": r.get::<Option<String>, _>("instance"),
        "appVersion": r.get::<Option<String>, _>("app_version"),
        "keepUntil": iso(r.get("keep_until")),
        "verification": verification.unwrap_or(Value::Null),
    })
}

/// Name rule of `isBackupFileName` (Nest `rules.ts`).
fn is_backup_file_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 201
        && bytes[0].is_ascii_alphanumeric()
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && name.ends_with(".forgabackup")
}

/// Compares the target folder with the records (Nest `BackupsService.list`): files without a record get one (as
/// "foreign" when they come from another installation), records whose file is gone show "missing" (a foreign one
/// disappears), a returned file is "ok" again. Without a usable folder the records stay as they are.
async fn sync_folder(auth: &AuthState) {
    let pool = &auth.db.pool;
    let Ok(loaded) = write::load_settings(pool).await else { return };
    let Ok(target) = write::target_dir(&loaded).await else { return };
    let Ok(mut dir) = tokio::fs::read_dir(&target).await else { return };
    let mut files = std::collections::HashSet::new();
    while let Ok(Some(entry)) = dir.next_entry().await {
        if let Some(name) = entry.file_name().to_str().filter(|n| is_backup_file_name(n)) {
            files.insert(name.to_string());
        }
    }
    let Ok(rows) = sqlx::query("select id, file_name, trigger, status from backup.run where deleted_at is null").fetch_all(pool).await else { return };
    let known: std::collections::HashSet<String> = rows.iter().filter_map(|r| r.get::<Option<String>, _>("file_name")).collect();
    let instance_id = loaded.stored.get("instanceId").and_then(Value::as_str).map(str::to_string);
    for name in files.iter().filter(|f| !known.contains(*f)) {
        let path = target.join(name);
        let Some(header) = format::read_file_header(&path).await else { continue };
        let trigger_in_file = header.get("trigger").and_then(Value::as_str).unwrap_or("manual");
        let own = instance_id.is_some() && header.get("instanceId").and_then(Value::as_str) == instance_id.as_deref() && trigger_in_file != "foreign";
        let trigger = if own { trigger_in_file } else { "foreign" };
        let created: DateTime<Utc> = header
            .get("createdAt")
            .and_then(Value::as_str)
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);
        let size = tokio::fs::metadata(&path).await.map(|m| m.len() as i64).unwrap_or(0);
        let keep_until = (trigger == "safety").then(|| created + chrono::Duration::days(30));
        let _ = sqlx::query(
            r#"insert into backup.run (id, file_name, target_path, trigger, started_at, size, status, encrypted, passphrase_id, instance, app_version, keep_until)
               values ($1, $2, $3, $4, $5, $6, 'ok', $7, $8, $9, $10, $11)"#,
        )
        .bind(Uuid::now_v7())
        .bind(name)
        .bind(loaded.target_path())
        .bind(trigger)
        .bind(created)
        .bind(size)
        .bind(header.get("encryption").is_some_and(|e| !e.is_null()))
        .bind(header.get("passphraseId").and_then(Value::as_str))
        .bind(header.get("instance").and_then(Value::as_str))
        .bind(header.get("appVersion").and_then(Value::as_str))
        .bind(keep_until)
        .execute(pool)
        .await;
    }
    for row in &rows {
        let Some(name) = row.get::<Option<String>, _>("file_name") else { continue };
        let status: String = row.get("status");
        let id: Uuid = row.get("id");
        if status == "ok" && !files.contains(&name) {
            if row.get::<String, _>("trigger") == "foreign" {
                let _ = sqlx::query("delete from backup.run where id = $1").bind(id).execute(pool).await;
            } else {
                let _ = sqlx::query("update backup.run set status = 'missing' where id = $1").bind(id).execute(pool).await;
            }
        } else if status == "missing" && files.contains(&name) {
            let _ = sqlx::query("update backup.run set status = 'ok' where id = $1").bind(id).execute(pool).await;
        }
    }
}

async fn load_entries(auth: &AuthState) -> ApiResult<Vec<Value>> {
    sync_folder(auth).await;
    let rows = sqlx::query(
        r#"select id, file_name, trigger, user_name, started_at, finished_at, size, status,
                  error_code, encrypted, passphrase_id, instance, app_version, keep_until, verification
           from backup.run
           where deleted_at is null
           order by started_at desc"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(rows.iter().map(to_entry).collect())
}

async fn backups(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, BACKUP_MANAGE).await?;
    Ok(Json(json!(load_entries(&auth).await?)))
}

async fn settings(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, BACKUP_MANAGE).await?;
    let loaded = write::load_settings(&auth.db.pool).await?;
    Ok(Json(write::settings_view(&loaded, &auth)))
}

async fn status(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, BACKUP_MANAGE).await?;
    let pool = &auth.db.pool;
    let settings_saved = write::settings_saved(pool).await?;
    let loaded = write::load_settings(pool).await?;
    let settings = write::settings_view(&loaded, &auth);
    let entries = load_entries(&auth).await?;
    let root = write::backup_root();
    let configured = root.is_some();
    let last_success = entries.iter().find(|e| {
        e.get("status").and_then(|v| v.as_str()) == Some("ok")
            && !matches!(
                e.get("trigger").and_then(|v| v.as_str()),
                Some("foreign") | Some("upload")
            )
    });
    let own: Vec<&Value> = entries
        .iter()
        .filter(|e| e.get("status").and_then(|v| v.as_str()) == Some("ok") && e.get("fileName").and_then(Value::as_str).is_some())
        .collect();
    let oldest = own
        .last()
        .and_then(|e| e.get("startedAt").and_then(Value::as_str))
        .map(str::to_string);
    let running = entries
        .iter()
        .any(|e| e.get("status").and_then(|v| v.as_str()) == Some("running"));

    let target = if configured {
        Some(write::check_target(pool, None).await)
    } else {
        None
    };
    let pg_dump = pg::client_version().await;
    let server = pg::server_version(pool).await;
    let tools = json!({ "pgDump": pg_dump, "server": server });
    let restore_method = if pg::can_create_database(pool).await {
        "swap"
    } else {
        "clean"
    };

    let now = Utc::now();
    let next_scheduled = if configured && settings_saved {
        let last: Option<DateTime<Utc>> = sqlx::query_scalar(
            "select started_at from backup.run where trigger = 'scheduled' order by started_at desc limit 1",
        )
        .fetch_optional(pool)
        .await?;
        jobs::next_scheduled(now, loaded.schedule_mode(), loaded.schedule_time(), last)
            .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    } else {
        None
    };

    let mut warnings: Vec<&str> = Vec::new();
    if !configured {
        warnings.push("backup.notConfigured");
    } else if settings_saved {
        if forga_core::crypto::server_key(auth.config.secret_key.as_deref()).is_none() {
            warnings.push("backup.noSecretKey");
        }
        if settings.get("encryption").and_then(Value::as_bool).unwrap_or(true)
            && !settings.get("passphraseSet").and_then(Value::as_bool).unwrap_or(false)
        {
            warnings.push("backup.noPassphrase");
        }
        if settings.get("passphraseUnreadable").and_then(Value::as_bool) == Some(true) {
            warnings.push("backup.passphraseUnreadable");
        }
        if settings.get("encryption").and_then(Value::as_bool) == Some(false) {
            warnings.push("backup.unencrypted");
        }
        let stale_hours = settings
            .pointer("/notify/staleHours")
            .and_then(Value::as_i64)
            .unwrap_or(36);
        let last_at = last_success.and_then(|e| e.get("startedAt").and_then(Value::as_str));
        let stale = match last_at {
            None => true,
            Some(s) => DateTime::parse_from_rfc3339(s)
                .map(|t| now - t.with_timezone(&Utc) > chrono::TimeDelta::hours(stale_hours))
                .unwrap_or(true),
        };
        if stale {
            warnings.push("backup.stale");
        }
        let latest_failed: Option<String> = sqlx::query_scalar(
            r#"select status from backup.run
               where trigger in ('scheduled', 'manual') and status <> 'running'
               order by started_at desc limit 1"#,
        )
        .fetch_optional(pool)
        .await?;
        if latest_failed.as_deref() == Some("failed") {
            warnings.push("backup.lastFailed");
        }
        if target.as_ref().and_then(|t| t.get("writable").and_then(Value::as_bool)) == Some(false) {
            warnings.push("backup.targetNotWritable");
        }
        match (&pg_dump, &server) {
            (None, _) => warnings.push("backup.toolsMissing"),
            (Some(client), Some(srv)) => {
                if pg::major_version(client).unwrap_or(0) < pg::major_version(srv).unwrap_or(0) {
                    warnings.push("backup.clientMismatch");
                }
            }
            _ => {}
        }
    }

    let old_databases = previous_databases(pool, &auth.config.database_url).await.unwrap_or_default();
    let real_data = real_data_status(pool, &auth.config.stage).await.unwrap_or(None);
    let events = overview_events(pool, &entries).await?;

    Ok(Json(json!({
        "configured": configured,
        "settingsSaved": settings_saved,
        "root": root,
        "settings": settings,
        "target": target,
        "lastSuccess": last_success.cloned().unwrap_or(Value::Null),
        "nextScheduled": next_scheduled,
        "backups": own.len(),
        "oldest": oldest,
        "warnings": warnings,
        "tools": tools,
        "restoreMethod": restore_method,
        "running": running,
        "events": events,
        "oldDatabases": old_databases,
        "realData": real_data,
    })))
}

/// Nest `BackupOverviewService.overview` events: backup runs plus latest rows from `backup.restore`.
async fn overview_events(pool: &sqlx::PgPool, entries: &[Value]) -> ApiResult<Vec<Value>> {
    let mut events = Vec::new();
    for entry in entries.iter().take(10) {
        if entry.get("trigger").and_then(Value::as_str) == Some("foreign") {
            continue;
        }
        let status = entry.get("status").and_then(Value::as_str);
        let started = entry.get("startedAt").cloned().unwrap_or(Value::Null);
        let user_name = entry.get("userName").cloned().unwrap_or(Value::Null);
        if status == Some("failed") {
            events.push(json!({
                "at": started,
                "kind": "failed",
                "entry": entry,
                "userName": user_name,
                "detail": entry.get("errorCode").cloned().unwrap_or(Value::Null),
            }));
        } else if status != Some("running") {
            events.push(json!({
                "at": started,
                "kind": "created",
                "entry": entry,
                "userName": user_name,
                "detail": Value::Null,
            }));
        }
        if let Some(verification) = entry.get("verification").filter(|v| !v.is_null()) {
            let ok = verification.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let tested = verification.get("restoreTested").and_then(Value::as_bool).unwrap_or(false);
            let kind = if !ok {
                "verifyFailed"
            } else if tested {
                "restoreTested"
            } else {
                "verified"
            };
            events.push(json!({
                "at": verification.get("checkedAt").cloned().unwrap_or(Value::Null),
                "kind": kind,
                "entry": entry,
                "userName": Value::Null,
                "detail": verification.get("error").cloned().unwrap_or(Value::Null),
            }));
        }
    }

    let restores = sqlx::query(
        r#"select run_id, file_name, backup_created_at, user_name, started_at, finished_at, phase, error_code
           from backup.restore
           order by started_at desc
           limit 5"#,
    )
    .fetch_all(pool)
    .await?;
    for row in restores {
        let phase: String = row.get("phase");
        let started: DateTime<Utc> = row.get("started_at");
        let finished: Option<DateTime<Utc>> = row.get("finished_at");
        let at = finished.unwrap_or(started);
        let run_id: Option<String> = row.get("run_id");
        let entry = entry_of(pool, entries, run_id.as_deref()).await?;
        let detail = if phase == "done" {
            row.get::<Option<DateTime<Utc>>, _>("backup_created_at")
                .map(|t| json!(t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)))
                .unwrap_or(Value::Null)
        } else {
            row.get::<Option<String>, _>("error_code")
                .map(|c| json!(c))
                .unwrap_or(Value::Null)
        };
        events.push(json!({
            "at": at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "kind": if phase == "done" { "restored" } else { "restoreFailed" },
            "entry": entry,
            "userName": row.get::<Option<String>, _>("user_name"),
            "detail": detail,
        }));
    }

    events.sort_by(|a, b| {
        let left = a.get("at").and_then(Value::as_str).unwrap_or("");
        let right = b.get("at").and_then(Value::as_str).unwrap_or("");
        right.cmp(left)
    });
    events.truncate(6);
    Ok(events)
}

/// Nest `RestoreService.entryOf`: backup entry for a restore's `run_id`, if still present.
async fn entry_of(pool: &sqlx::PgPool, entries: &[Value], run_id: Option<&str>) -> ApiResult<Value> {
    let Some(run_id) = run_id.filter(|s| !s.is_empty()) else {
        return Ok(Value::Null);
    };
    if let Some(entry) = entries.iter().find(|e| e.get("id").and_then(Value::as_str) == Some(run_id)) {
        return Ok(entry.clone());
    }
    let Ok(id) = Uuid::parse_str(run_id) else {
        return Ok(Value::Null);
    };
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "select {ENTRY_COLUMNS} from backup.run where id = $1"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| to_entry(&r)).unwrap_or(Value::Null))
}

async fn previous_databases(pool: &sqlx::PgPool, database_url: &str) -> ApiResult<Vec<String>> {
    let database = write::database_name(database_url);
    let names: Vec<String> = sqlx::query_scalar("select datname from pg_database order by datname desc")
        .fetch_all(pool)
        .await?;
    Ok(names
        .into_iter()
        .filter(|name| write::stamp_of(name, &database, "before").is_some())
        .collect())
}

async fn real_data_status(pool: &sqlx::PgPool, stage: &str) -> ApiResult<Option<Value>> {
    if stage != "test" {
        return Ok(None);
    }
    let row = sqlx::query(
        r#"select real_data_reason, real_data_until, user_name from backup.restore
           where real_data_until is not null and phase = 'done'
           order by real_data_until desc limit 1"#,
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| {
        let until: DateTime<Utc> = r.get("real_data_until");
        json!({
            "reason": r.get::<Option<String>, _>("real_data_reason").unwrap_or_default(),
            "deleteAt": until.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "userName": r.get::<Option<String>, _>("user_name"),
        })
    }))
}

#[cfg(test)]
mod router_tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use forga_core::auth::AuthState;
    use forga_core::{Config, Db};

    /// Building the router panics when two routes overlap (e.g. a read and a write handler of one path).
    #[tokio::test]
    async fn router_builds() {
        let pool = sqlx::PgPool::connect_lazy("postgres://forga:forga@127.0.0.1:1/forga").expect("lazy pool");
        let auth = AuthState {
            db: Db { pool },
            config: Arc::new(Config {
                database_url: String::new(),
                stage: "test".into(),
                public_url: None,
                trust_proxy: None,
                secure_cookies: false,
                secret_key: None,
                setup_token: None,
                listen: String::new(),
                rust_modules: HashSet::new(),
                login_lock: false,
            }),
        };
        let _ = super::routes(auth);
    }
}
