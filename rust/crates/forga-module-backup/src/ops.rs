//! Create / verify / read-list of `.forgabackup` archives (Nest `BackupsService.create` / `verify` / `readList`).

use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::auth::AuthState;
use forga_core::digest::Language;
use forga_core::history::HistoryActor;
use forga_core::notifications::{self, Notification};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::format::{
    self, begin_backup_file, finish_backup_file, open_backup_file, read_manifest, read_payload, BackupError, BufferSink,
    DiscardSink, EntrySink, HeaderFields, NewHeader, OpenedBackup, DEFAULT_SCRYPT,
};
use crate::pg::{self, PgEnv};
use crate::write::{audit, free_bytes_pub, instance_name, persist_settings, Loaded, APP_VERSION};

const BACKUP_NOTIFY: &str = "backup.notify";

const MODULE_IDS: &[&str] = &[
    "core",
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
    "info-terminal",
    "mp-feuer",
    "backup",
    "privacy",
    "personal",
];

const SECRET_FIELDS: &[(&str, &[&str])] = &[
    ("smtp", &["password"]),
    ("oidc", &["clientSecret"]),
    ("backup.general", &["passphraseEncrypted"]),
];

pub fn backup_file_name(instance: &str, at: DateTime<Utc>) -> String {
    let local = at.with_timezone(&Berlin);
    let slug = {
        // Every run of other characters becomes one `-` (Nest: `/[^a-z0-9]+/g`).
        let mut s = String::new();
        for c in instance.to_lowercase().chars() {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                s.push(c);
            } else if !s.ends_with('-') {
                s.push('-');
            }
        }
        let trimmed = s.trim_matches('-');
        if trimmed.is_empty() {
            "forga".into()
        } else {
            trimmed.to_string()
        }
    };
    format!(
        "forga-{}-{}_{}.forgabackup",
        slug,
        local.format("%Y-%m-%d"),
        local.format("%H%M")
    )
}

/// Nest `BackupSettingsService.instanceId`: first use writes via `SettingsService.set` (history on `core.setting`).
pub async fn ensure_instance_id(pool: &PgPool, loaded: &Loaded) -> Result<String, BackupError> {
    if let Some(id) = loaded.stored.get("instanceId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return Ok(id.to_string());
    }
    let id = Uuid::now_v7().to_string();
    let mut value = Value::Object(loaded.stored.clone());
    if let Some(obj) = value.as_object_mut() {
        for (k, v) in loaded.settings.as_object().into_iter().flatten() {
            obj.entry(k.clone()).or_insert_with(|| v.clone());
        }
        obj.insert("instanceId".into(), json!(id));
    }
    persist_settings(pool, &HistoryActor::system(), value)
        .await
        .map_err(|e| BackupError::new("backup.failed", Some(format!("{e:?}"))))?;
    Ok(id)
}

async fn build_manifest(
    pool: &PgPool,
    trigger: &str,
    at: DateTime<Utc>,
    loaded: &Loaded,
    instance_id: &str,
) -> Result<Value, BackupError> {
    // The record of the Nest server exists only on databases it migrated; the version table of the Rust migrator on all.
    let migrations: Vec<String> = if sqlx::query_scalar::<_, bool>("select to_regclass('public.forga_migrations') is not null")
        .fetch_one(pool)
        .await
        .unwrap_or(false)
    {
        sqlx::query_scalar("select name from public.forga_migrations order by id")
            .fetch_all(pool)
            .await
            .unwrap_or_else(forga_core::error::log_default)
    } else {
        Vec::new()
    };
    let schema_version: Option<i32> = sqlx::query_scalar("select max(version) from public.forga_schema_migrations")
        .fetch_one(pool)
        .await
        .ok()
        .flatten();
    let modules: Vec<Value> = MODULE_IDS
        .iter()
        .map(|id| json!({ "id": id, "version": APP_VERSION }))
        .collect();
    let includes_settings = loaded.settings["include"]["settingsCopy"].as_bool().unwrap_or(true);
    Ok(json!({
        "format": 1,
        "appVersion": APP_VERSION,
        "instance": instance_name(),
        "instanceId": instance_id,
        "stage": std::env::var("FORGA_STAGE").unwrap_or_else(|_| "production".into()),
        "createdAt": at.to_rfc3339_opts(SecondsFormat::Millis, true),
        "trigger": trigger,
        "modules": modules,
        "migrations": migrations,
        "schemaVersion": schema_version,
        "postgres": {
            "server": pg::server_version(pool).await,
            "dump": pg::client_version().await,
        },
        "counts": pg::current_counts(pool).await?,
        "includes": { "settings": includes_settings },
    }))
}

async fn settings_copy(pool: &PgPool) -> Result<Value, BackupError> {
    let rows = sqlx::query("select section, value from core.setting order by section")
        .fetch_all(pool)
        .await
        .map_err(|e| BackupError::new("backup.failed", Some(e.to_string())))?;
    let mut out = serde_json::Map::new();
    for row in rows {
        let section: String = row.get("section");
        let mut value: Value = row.get("value");
        if let Some(obj) = value.as_object_mut() {
            for (sec, fields) in SECRET_FIELDS {
                if section == *sec {
                    for f in *fields {
                        obj.remove(*f);
                    }
                }
            }
        }
        out.insert(section, value);
    }
    Ok(Value::Object(out))
}

/// Runs the backup after the `running` row exists. Updates the row to `ok` or `failed`.
pub async fn run_create(
    auth: &AuthState,
    run_id: Uuid,
    target: PathBuf,
    loaded: &Loaded,
    passphrase: Option<String>,
    verify: bool,
    trigger: &str,
    user_id: Option<&str>,
) -> Result<(), BackupError> {
    let pool = &auth.db.pool;
    let env = PgEnv::from_url(&auth.config.database_url)?;
    if pg::pg_tool("pg_dump").await.is_none() {
        return fail_run(
            auth,
            loaded,
            run_id,
            trigger,
            user_id,
            BackupError::coded("backup.toolsMissing"),
        )
        .await;
    }

    let started: DateTime<Utc> = sqlx::query_scalar("select started_at from backup.run where id = $1")
        .bind(run_id)
        .fetch_one(pool)
        .await
        .map_err(|e| BackupError::new("backup.failed", Some(e.to_string())))?;

    match create_inner(
        auth,
        run_id,
        &target,
        loaded,
        passphrase.as_deref(),
        verify,
        trigger,
        user_id,
        started,
        &env,
    )
    .await
    {
        Ok(()) => Ok(()),
        Err(error) => fail_run(auth, loaded, run_id, trigger, user_id, error).await,
    }
}

async fn fail_run(
    auth: &AuthState,
    loaded: &Loaded,
    run_id: Uuid,
    trigger: &str,
    user_id: Option<&str>,
    error: BackupError,
) -> Result<(), BackupError> {
    let pool = &auth.db.pool;
    let started: Option<DateTime<Utc>> = sqlx::query_scalar("select started_at from backup.run where id = $1")
        .bind(run_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    let _ = sqlx::query(
        "update backup.run set status = 'failed', file_name = null, finished_at = now(), error_code = $2, error_detail = $3 where id = $1",
    )
    .bind(run_id)
    .bind(&error.code)
    .bind(error.detail.as_deref().map(|s| s.chars().take(4000).collect::<String>()))
    .execute(pool)
    .await;
    let _ = audit(
        pool,
        user_id,
        None,
        "backup.failed",
        json!({ "backupId": run_id.to_string(), "trigger": trigger, "code": error.code }),
    )
    .await;
    if notify_on_failure(loaded) {
        notify_failure(auth, run_id, &error.code, started.unwrap_or_else(Utc::now)).await;
    }
    Err(error)
}

/// Nest `settings.notify.onFailure` (default true).
pub(crate) fn notify_on_failure(loaded: &Loaded) -> bool {
    loaded.settings["notify"]["onFailure"].as_bool().unwrap_or(true)
}

/// Nest `BackupsService.notifyFailure`: mail to `backup.notify` + audit `backup.failure-notified`.
pub(crate) async fn notify_failure(auth: &AuthState, run_id: Uuid, code: &str, started_at: DateTime<Utc>) {
    let code_owned = code.to_string();
    let compose = move |language: Language, display_name: &str| {
        let when = started_at.with_timezone(&Berlin);
        match language {
            Language::De => (
                "f.orga: Datensicherung fehlgeschlagen".into(),
                format!(
                    "Hallo {display_name},\n\ndie Datensicherung vom {} ist fehlgeschlagen ({code_owned}). Bitte prüfen Sie die Datensicherung in f.orga.",
                    when.format("%d.%m.%Y, %H:%M:%S")
                ),
            ),
            Language::En => (
                "f.orga: backup failed".into(),
                format!(
                    "Hello {display_name},\n\nthe backup of {} failed ({code_owned}). Please check the backup in f.orga.",
                    when.format("%d/%m/%Y, %H:%M:%S")
                ),
            ),
        }
    };
    let _ = notifications::notify(
        auth,
        &Notification {
            permission: BACKUP_NOTIFY,
            department_id: None,
            action: "backup.failure-notified",
            details: json!({ "backupId": run_id.to_string(), "code": code }),
            path: Some("/backup"),
            compose: &compose,
        },
    )
    .await;
}

async fn create_inner(
    auth: &AuthState,
    run_id: Uuid,
    target: &Path,
    loaded: &Loaded,
    passphrase: Option<&str>,
    verify: bool,
    trigger: &str,
    user_id: Option<&str>,
    started: DateTime<Utc>,
    env: &PgEnv,
) -> Result<(), BackupError> {
    let pool = &auth.db.pool;
    if let Some(free) = free_bytes_pub(target) {
        let latest: Option<i64> = sqlx::query_scalar(
            "select size from backup.run where status = 'ok' and size is not null order by started_at desc limit 1",
        )
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        if let Some(size) = latest {
            if free < ((size as f64) * 1.2) as i64 {
                return Err(BackupError::new("backup.diskFull", Some(format!("{free} bytes free"))));
            }
        }
    }

    // The advisory lock belongs to a session: lock and unlock on the same (held) connection, not on any pooled one.
    let mut lock_conn = pool.acquire().await.map_err(|e| BackupError::new("backup.failed", Some(e.to_string())))?;
    let locked: bool = sqlx::query_scalar("select pg_try_advisory_lock(hashtext('forga.backup'))")
        .fetch_one(&mut *lock_conn)
        .await
        .map_err(|e| BackupError::new("backup.failed", Some(e.to_string())))?;
    if !locked {
        return Err(BackupError::coded("backup.running"));
    }

    let outcome = async {
        let instance_id = ensure_instance_id(pool, loaded).await?;
        let manifest = build_manifest(pool, trigger, started, loaded, &instance_id).await?;
        let stored_passphrase_id = loaded.stored.get("passphraseId").and_then(Value::as_str);
        let NewHeader { mut header, key } = format::new_header(
            HeaderFields {
                app_version: APP_VERSION,
                instance: &instance_name(),
                instance_id: &instance_id,
                created_at: &started.to_rfc3339_opts(SecondsFormat::Millis, true),
                trigger,
                passphrase_id: stored_passphrase_id,
            },
            passphrase,
            DEFAULT_SCRYPT,
        )?;
        if let Some(p) = passphrase {
            if loaded.passphrase(auth).as_deref() != Some(p) {
                header.passphrase_id = None;
            }
        }

        let mut name = backup_file_name(&instance_name(), started);
        let mut n = 2u32;
        while tokio::fs::metadata(target.join(&name)).await.is_ok() {
            let base = backup_file_name(&instance_name(), started);
            name = base.replace(".forgabackup", &format!("-{n}.forgabackup"));
            n += 1;
            if n > 1000 {
                return Err(BackupError::new("backup.failed", Some("unique file name".into())));
            }
        }

        let path = target.join(&name);
        let settings_json = if manifest["includes"]["settings"].as_bool() == Some(true) {
            Some(serde_json::to_vec_pretty(&settings_copy(pool).await?).map_err(|e| BackupError::corrupt(e.to_string()))?)
        } else {
            None
        };
        let manifest_bytes = serde_json::to_vec(&manifest).map_err(|e| BackupError::corrupt(e.to_string()))?;

        let mut dump = pg::spawn_tool(env, "pg_dump", &["--format=custom", "--no-password"], &env.database).await?;
        let stdout = dump.child.stdout.take().ok_or_else(|| BackupError::coded("backup.dumpFailed"))?;
        drop(dump.stdin.take());

        let (part, mut writer) = begin_backup_file(&path, &header, key).await?;
        let write = async {
            writer.entry_bytes("manifest.json", &manifest_bytes).await?;
            writer.entry_reader("database.dump", stdout).await?;
            if let Some(settings) = settings_json {
                writer.entry_bytes("settings.json", &settings).await?;
            }
            finish_backup_file(&path, part.clone(), writer).await
        };
        let dump_wait = pg::wait_tool(dump.child, "backup.dumpFailed");
        let (size, dump_result) = tokio::join!(write, dump_wait);
        if size.is_err() {
            let _ = tokio::fs::remove_file(&part).await;
        }
        let size = size?;
        dump_result?;

        sqlx::query(
            r#"update backup.run set file_name = $2, passphrase_id = $3, size = $4, manifest = $5 where id = $1"#,
        )
        .bind(run_id)
        .bind(&name)
        .bind(header.passphrase_id.as_deref())
        .bind(size as i64)
        .bind(&manifest)
        .execute(pool)
        .await
        .map_err(|e| BackupError::new("backup.failed", Some(e.to_string())))?;

        let verification = if verify {
            Some(verify_file(&path, passphrase, false, auth, &manifest).await)
        } else {
            None
        };

        sqlx::query("update backup.run set status = 'ok', finished_at = now(), verification = $2 where id = $1")
            .bind(run_id)
            .bind(verification.as_ref())
            .execute(pool)
            .await
            .map_err(|e| BackupError::new("backup.failed", Some(e.to_string())))?;

        // Nest `audit.log('backup.created', …, run.userId ?? null)`.
        let _ = audit(
            pool,
            user_id,
            None,
            "backup.created",
            json!({
                "backupId": run_id.to_string(),
                "fileName": name,
                "trigger": trigger,
                "size": size as i64,
                "verified": verification.as_ref().and_then(|v| v.get("ok").cloned()),
            }),
        )
        .await;

        let _ = prune(pool, loaded, target).await;
        Ok(())
    }
    .await;

    let _ = sqlx::query_scalar::<_, bool>("select pg_advisory_unlock(hashtext('forga.backup'))")
        .fetch_one(&mut *lock_conn)
        .await;
    outcome
}

/// Backups to delete (indexes into `candidates`: start and `keep_until`): all except the newest `keep_count`, those of
/// the last `keep_days` days and those whose `keep_until` has not passed yet (Nest `selectForPruning`).
fn select_for_pruning(candidates: &[(DateTime<Utc>, Option<DateTime<Utc>>)], now: DateTime<Utc>, keep_count: i64, keep_days: i64) -> Vec<usize> {
    let limit = now - chrono::TimeDelta::days(keep_days);
    let mut newest_first: Vec<usize> = (0..candidates.len()).collect();
    newest_first.sort_by(|a, b| candidates[*b].0.cmp(&candidates[*a].0));
    newest_first
        .into_iter()
        .enumerate()
        .filter(|(rank, index)| {
            let (started, keep_until) = candidates[*index];
            (*rank as i64) >= keep_count && started < limit && !keep_until.is_some_and(|k| k > now)
        })
        .map(|(_, index)| index)
        .collect()
}

async fn prune(pool: &PgPool, loaded: &Loaded, target: &Path) -> Result<(), BackupError> {
    let keep_count = loaded.settings["keepCount"].as_i64().unwrap_or(14);
    let keep_days = loaded.settings["keepDays"].as_i64().unwrap_or(30);
    let target_path = loaded.target_path();
    let now = Utc::now();
    let rows = sqlx::query(
        r#"select id, file_name, started_at, keep_until from backup.run
           where status = 'ok' and trigger in ('scheduled', 'manual', 'safety')
             and file_name is not null and target_path = $1
           order by started_at desc"#,
    )
    .bind(&target_path)
    .fetch_all(pool)
    .await
    .map_err(|e| BackupError::new("backup.failed", Some(e.to_string())))?;

    let candidates: Vec<(DateTime<Utc>, Option<DateTime<Utc>>)> = rows.iter().map(|row| (row.get("started_at"), row.get("keep_until"))).collect();
    let mut pruned_names = Vec::new();
    for index in select_for_pruning(&candidates, now, keep_count, keep_days) {
        let row = &rows[index];
        let id: Uuid = row.get("id");
        let file_name: String = row.get("file_name");
        let _ = tokio::fs::remove_file(target.join(&file_name)).await;
        let _ = sqlx::query("update backup.run set status = 'deleted', deleted_at = now() where id = $1")
            .bind(id)
            .execute(pool)
            .await;
        pruned_names.push(file_name);
    }
    if !pruned_names.is_empty() {
        let _ = audit(pool, None, None, "backup.pruned", json!({ "files": pruned_names })).await;
    }
    Ok(())
}

pub async fn verify_file(
    path: &Path,
    passphrase: Option<&str>,
    restore_test: bool,
    auth: &AuthState,
    _known_manifest: &Value,
) -> Value {
    let checked_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut result = json!({
        "ok": false,
        "checkedAt": checked_at,
        "error": null,
        "objects": null,
        "schemas": null,
        "compatible": null,
        "missingModules": [],
        "restoreTested": false,
        "restoredCounts": null,
    });
    match read_list(path, passphrase, auth).await {
        Ok((list, manifest)) => {
            let (objects, schemas) = pg::summarize_list(&list);
            result["objects"] = json!(objects);
            result["schemas"] = json!(schemas);
            let (compatible, missing) = compatibility(&manifest);
            result["compatible"] = json!(compatible);
            result["missingModules"] = json!(missing);
            if restore_test {
                match run_restore_test(path, passphrase, auth, &manifest).await {
                    Ok(counts) => {
                        result["restoredCounts"] = counts;
                        result["restoreTested"] = json!(true);
                        result["ok"] = json!(true);
                    }
                    Err(error) => {
                        result["error"] = json!(error.code);
                    }
                }
            } else {
                result["ok"] = json!(true);
            }
        }
        Err(error) => {
            result["error"] = json!(error.code);
        }
    }
    result
}

/// Nest `verify` restore-test: temp DB ← `pg_restore`, COUNT_SQL, compare to manifest, drop temp DB.
async fn run_restore_test(
    path: &Path,
    passphrase: Option<&str>,
    auth: &AuthState,
    manifest: &Value,
) -> Result<Value, BackupError> {
    let env = PgEnv::from_url(&auth.config.database_url)?;
    let database = pg::stamped_database(&env.database, "restoretest", Utc::now());
    let create = format!(
        "create database {} template template0",
        pg::quote_ident(&database)
    );
    let drop = format!(
        "drop database if exists {} with (force)",
        pg::quote_ident(&database)
    );
    let outcome = async {
        pg::run_sql(&env, "postgres", &[&create], "backup.restoreTestFailed").await?;
        restore_into(path, passphrase, &env, &database, false).await.map_err(|e| {
            if e.code == "backup.restoreFailed" || e.code == "backup.toolsMissing" || e.code == "backup.corrupt" {
                BackupError::new("backup.restoreTestFailed", e.detail)
            } else {
                e
            }
        })?;
        let restored = pg::counts_on(&env, &database, "backup.restoreTestFailed").await?;
        let expected = pg::normalize_counts(manifest.get("counts").unwrap_or(&Value::Null));
        if restored != expected {
            return Err(BackupError::coded("backup.restoreTestMismatch"));
        }
        Ok(restored)
    }
    .await;
    if let Err(error) = pg::run_sql(&env, "postgres", &[&drop], "backup.restoreTestFailed").await {
        tracing::error!(database = %database, detail = ?error.detail, "dropping restore-test database failed");
    }
    outcome
}

/// Restores `database.dump` from a backup into `database` (Nest `BackupsService.restoreInto`).
/// `clean`: `--clean --if-exists --single-transaction` into the running database.
pub async fn restore_into(
    path: &Path,
    passphrase: Option<&str>,
    env: &PgEnv,
    database: &str,
    clean: bool,
) -> Result<(), BackupError> {
    if pg::pg_tool("pg_restore").await.is_none() {
        return Err(BackupError::coded("backup.toolsMissing"));
    }
    let mut args = vec![
        "--no-owner".to_string(),
        "--no-privileges".to_string(),
        "--exit-on-error".to_string(),
        "--dbname".to_string(),
        database.to_string(),
    ];
    if clean {
        args.extend([
            "--clean".into(),
            "--if-exists".into(),
            "--single-transaction".into(),
        ]);
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut restore = pg::spawn_tool(env, "pg_restore", &arg_refs, database).await?;
    let mut stdin = restore
        .stdin
        .take()
        .ok_or_else(|| BackupError::coded("backup.restoreFailed"))?;

    let mut opened = open_backup_file(path, passphrase).await?;
    let mut dump_seen = false;
    loop {
        let Some(head) = opened_read_n(&mut opened, 2).await? else {
            break;
        };
        let name_len = u16::from_be_bytes([head[0], head[1]]) as usize;
        if name_len == 0 {
            break;
        }
        let name_bytes = opened_read_n(&mut opened, name_len)
            .await?
            .ok_or_else(|| BackupError::corrupt("payload truncated"))?;
        let name = String::from_utf8(name_bytes).map_err(|_| BackupError::corrupt("entry name"))?;
        loop {
            let len_bytes = opened_read_n(&mut opened, 4)
                .await?
                .ok_or_else(|| BackupError::corrupt("payload truncated"))?;
            let length = u32::from_be_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]) as usize;
            if length == 0 {
                break;
            }
            let data = opened_read_n(&mut opened, length)
                .await?
                .ok_or_else(|| BackupError::corrupt("payload truncated"))?;
            if name == "database.dump" {
                dump_seen = true;
                pg::write_stdin(&mut stdin, &data, false)
                    .await
                    .map_err(|e| BackupError::new("backup.restoreFailed", e.detail))?;
            }
        }
        if name == "database.dump" {
            let _ = stdin.shutdown().await;
        }
    }
    if !dump_seen {
        let _ = stdin.shutdown().await;
    }
    drop(stdin);
    pg::wait_tool(restore.child, "backup.restoreFailed").await?;
    if !dump_seen {
        return Err(BackupError::corrupt("no database dump"));
    }
    Ok(())
}

fn is_newer(a: &str, b: &str) -> bool {
    let parse = |s: &str| -> Vec<u32> { s.split(['.', '-']).map(|p| p.parse().unwrap_or(0)).collect() };
    let left = parse(a);
    let right = parse(b);
    let len = left.len().max(right.len());
    for i in 0..len {
        let l = left.get(i).copied().unwrap_or(0);
        let r = right.get(i).copied().unwrap_or(0);
        if l != r {
            return l > r;
        }
    }
    false
}

pub fn compatibility(manifest: &Value) -> (bool, Vec<String>) {
    let app_version = manifest.get("appVersion").and_then(Value::as_str).unwrap_or("");
    let newer = is_newer(app_version, APP_VERSION);
    let installed: std::collections::HashSet<&str> = MODULE_IDS.iter().copied().collect();
    let missing: Vec<String> = manifest
        .get("modules")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m.get("id").and_then(Value::as_str)?;
            if !installed.contains(id) {
                Some(id.to_string())
            } else {
                None
            }
        })
        .collect();
    (!newer && missing.is_empty(), missing)
}

pub async fn read_list(path: &Path, passphrase: Option<&str>, auth: &AuthState) -> Result<(String, Value), BackupError> {
    if pg::pg_tool("pg_restore").await.is_none() {
        return Err(BackupError::coded("backup.toolsMissing"));
    }
    // Full checksum pass first (Nest verifies frames + checksums while streaming; we do a dedicated pass).
    {
        let mut opened = open_backup_file(path, passphrase).await?;
        read_payload(&mut opened, |_| Ok(Box::new(DiscardSink))).await?;
    }

    let env = PgEnv::from_url(&auth.config.database_url)?;
    let mut opened = open_backup_file(path, passphrase).await?;
    let mut listing = pg::spawn_tool(&env, "pg_restore", &["--list"], &env.database).await?;
    let mut stdin = listing
        .stdin
        .take()
        .ok_or_else(|| BackupError::coded("backup.dumpUnreadable"))?;
    let mut manifest_data = BufferSink::new(1024 * 1024);
    let mut dump_seen = false;

    loop {
        let Some(head) = opened_read_n(&mut opened, 2).await? else {
            break;
        };
        let name_len = u16::from_be_bytes([head[0], head[1]]) as usize;
        if name_len == 0 {
            break;
        }
        let name_bytes = opened_read_n(&mut opened, name_len)
            .await?
            .ok_or_else(|| BackupError::corrupt("payload truncated"))?;
        let name = String::from_utf8(name_bytes).map_err(|_| BackupError::corrupt("entry name"))?;
        loop {
            let len_bytes = opened_read_n(&mut opened, 4)
                .await?
                .ok_or_else(|| BackupError::corrupt("payload truncated"))?;
            let length = u32::from_be_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]) as usize;
            if length == 0 {
                break;
            }
            let data = opened_read_n(&mut opened, length)
                .await?
                .ok_or_else(|| BackupError::corrupt("payload truncated"))?;
            if name == "manifest.json" {
                EntrySink::write(&mut manifest_data, &data)?;
            } else if name == "database.dump" {
                dump_seen = true;
                pg::write_stdin(&mut stdin, &data, true).await?;
            }
        }
        if name == "manifest.json" {
            EntrySink::end(&mut manifest_data)?;
        }
        if name == "database.dump" {
            let _ = stdin.shutdown().await;
        }
    }
    if !dump_seen {
        let _ = stdin.shutdown().await;
    }
    // Closing the pipe is what ends pg_restore's input (shutdown alone does not close a child's stdin).
    drop(stdin);
    let list_bytes = pg::wait_tool(listing.child, "backup.dumpUnreadable").await?;
    if !dump_seen {
        return Err(BackupError::corrupt("no database dump"));
    }
    let list = String::from_utf8_lossy(&list_bytes).into_owned();
    let manifest: Value = serde_json::from_slice(manifest_data.data()).map_err(|_| BackupError::corrupt("manifest"))?;
    let forbidden = pg::forbidden_entries(&list);
    if !forbidden.is_empty() {
        return Err(BackupError::new("backup.dumpForbidden", Some(forbidden.join("\n"))));
    }
    Ok((list, manifest))
}

async fn opened_read_n<R: tokio::io::AsyncRead + Unpin>(
    opened: &mut OpenedBackup<R>,
    n: usize,
) -> Result<Option<Vec<u8>>, BackupError> {
    opened.read_payload_bytes(n).await
}

pub async fn read_manifest_value(path: &Path, passphrase: Option<&str>) -> Result<Value, BackupError> {
    read_manifest(path, passphrase).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-10-28T12:00:00Z").unwrap().with_timezone(&Utc)
    }

    fn day(n: i64) -> DateTime<Utc> {
        now() - chrono::TimeDelta::days(n)
    }

    #[test]
    fn names_files_by_instance_and_local_time() {
        let at = DateTime::parse_from_rfc3339("2026-07-15T00:30:00Z").unwrap().with_timezone(&Utc);
        assert_eq!(backup_file_name("Real", at), "forga-real-2026-07-15_0230.forgabackup");
        assert_eq!(backup_file_name("Meine  Wehr (Test)", at), "forga-meine-wehr-test-2026-07-15_0230.forgabackup");
        assert_eq!(backup_file_name("!!!", at), "forga-forga-2026-07-15_0230.forgabackup");
    }

    #[test]
    fn retention_keeps_the_newest_n_and_all_of_the_last_d_days() {
        let candidates: Vec<_> = (0..10).map(|i| (day(i * 2), None)).collect();
        // Newest 3 (0, 2, 4 days old) and all younger than 7 days (also 6 days old) stay.
        assert_eq!(select_for_pruning(&candidates, now(), 3, 7), vec![4, 5, 6, 7, 8, 9]);
        assert!(select_for_pruning(&candidates, now(), 10, 0).is_empty());
        assert_eq!(select_for_pruning(&candidates, now(), 1, 0).len(), 9);
    }

    #[test]
    fn retention_keeps_safety_backups_until_their_date() {
        let candidates = vec![(day(1), None), (day(20), Some(day(-10))), (day(40), Some(day(10)))];
        // Index 2 ("expired") is the only one to delete.
        assert_eq!(select_for_pruning(&candidates, now(), 1, 7), vec![2]);
    }
}
