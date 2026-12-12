//! Full restore (Nest `RestoreService` + `Maintenance`): maintenance file, safety backup, clean/swap restore,
//! status token, optional process exit (`FORGA_RESTORE_EXIT`).
//!
//! Global API `503 maintenance` middleware ([`maintenance_middleware`]) mirrors Nest `Maintenance.handle`:
//! while maintenance is active, every `/api/…` request except `GET /api/backup/restore/status` answers
//! `{ code: "maintenance", retryAfter: 15 }` with `Retry-After: 15`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use axum::extract::Request;
use axum::http::{header, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine;
use chrono::{DateTime, SecondsFormat, Utc};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use rand::TryRng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::format::BackupError;
use crate::ops;
use crate::pg::{self, PgEnv};
use crate::write::{audit, database_name, instance_name, is_running, load_settings, target_dir, APP_VERSION};

const STEPS: &[&str] = &["maintenance", "safetyBackup", "restore", "swap", "restart"];
const SAFETY_KEEP_DAYS: i64 = 30;
const REAL_DATA_DAYS: i64 = 7;
const REAL_DATA_REASON_MIN: usize = 10;
/// Seconds a client should wait before asking again during maintenance (Nest `RETRY_AFTER`).
pub const RETRY_AFTER_SECS: u64 = 15;

static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreState {
    pub restore_id: String,
    pub token_hash: String,
    pub run_id: Option<String>,
    pub file_name: String,
    pub safety_file_name: Option<String>,
    pub user_id: Option<String>,
    pub user_name: Option<String>,
    pub method: String,
    pub previous_database: Option<String>,
    pub real_data_reason: Option<String>,
    pub phase: String,
    pub steps: Vec<StepState>,
    pub backup_created_at: Option<String>,
    pub started_at: String,
    pub error: Option<String>,
    pub error_detail: Option<String>,
    pub console_commands: Option<String>,
    /// Schema version the backup was taken at (`schemaVersion` of its manifest); `None` for backups of the Nest server
    /// and of older Rust servers: they carry no version table, so the running one is dropped after a clean restore and
    /// the migrator takes the restored database over from the Nest record at the next start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepState {
    pub step: String,
    pub state: String,
    pub detail: Option<String>,
}

fn maintenance_file() -> PathBuf {
    std::env::var("FORGA_MAINTENANCE_FILE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("forga-maintenance"))
}

fn result_file() -> PathBuf {
    PathBuf::from(format!("{}.result", maintenance_file().display()))
}

fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn exit_after_restore() -> bool {
    std::env::var("FORGA_RESTORE_EXIT").ok().as_deref() != Some("off")
}

static STATE: Mutex<Option<RestoreState>> = Mutex::new(None);

fn read_file(path: &Path) -> Option<RestoreState> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_atomic(path: &Path, state: &RestoreState) {
    let temporary = path.with_extension("tmp");
    if let Ok(json) = serde_json::to_vec(state) {
        let _ = std::fs::write(&temporary, json);
        let _ = std::fs::rename(&temporary, path);
    }
}

/// Loads maintenance state from disk into memory (call once at startup).
pub fn load_maintenance() {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = read_file(&maintenance_file());
    }
}

pub fn maintenance_active() -> bool {
    load_maintenance();
    let guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(state) = guard.as_ref() else {
        return false;
    };
    state.phase != "done"
        && state.phase != "failed"
        && state
            .steps
            .iter()
            .any(|s| s.step == "maintenance" && s.state != "waiting")
}

fn restore_status_allowed(method: &Method, path: &str) -> bool {
    *method == Method::GET && path == "/api/backup/restore/status"
}

/// Nest `Maintenance.handle`: refuse `/api/…` traffic during restore maintenance (except restore status).
pub async fn maintenance_middleware(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    if !path.starts_with("/api/") {
        return next.run(req).await;
    }
    if maintenance_active() && restore_status_allowed(&method, &path) {
        // Answered here, without the inner layers: they read the database, which is renamed during the swap
        // (`database "x" does not exist`), and the status must keep working then.
        let token = req
            .uri()
            .query()
            .and_then(|q| q.split('&').find_map(|p| p.strip_prefix("token=")))
            .unwrap_or("");
        return match progress(token) {
            Some(value) => Json(value).into_response(),
            None => (StatusCode::NOT_FOUND, Json(json!({ "code": "backup.restoreNotFound" }))).into_response(),
        };
    }
    if maintenance_active() && !restore_status_allowed(&method, &path) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, RETRY_AFTER_SECS.to_string())],
            Json(json!({ "code": "maintenance", "retryAfter": RETRY_AFTER_SECS })),
        )
            .into_response();
    }
    IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
    let response = next.run(req).await;
    IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    response
}

/// Waits until no other request is running, at most `timeout_ms` (Nest `Maintenance.drain`).
pub async fn drain(timeout_ms: u64) {
    let until = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    while IN_FLIGHT.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < until {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

fn current() -> Option<RestoreState> {
    load_maintenance();
    STATE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn save(state: RestoreState) {
    write_atomic(&maintenance_file(), &state);
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);
}

fn finish(state: RestoreState) {
    write_atomic(&result_file(), &state);
    let _ = std::fs::remove_file(maintenance_file());
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn with_step(mut state: RestoreState, step: &str, value: &str, detail: Option<Option<String>>) -> RestoreState {
    for s in &mut state.steps {
        if s.step == step {
            s.state = value.into();
            if let Some(d) = detail {
                s.detail = d;
            }
            break;
        }
    }
    state
}

/// Progress for the holder of the status token (Nest `Maintenance.progress`).
pub fn progress(token: &str) -> Option<Value> {
    load_maintenance();
    let hash = hash_token(token);
    for state in [current(), read_file(&result_file())].into_iter().flatten() {
        if state.token_hash == hash {
            return Some(json!({
                "phase": state.phase,
                "steps": state.steps,
                "backupCreatedAt": state.backup_created_at,
                "startedAt": state.started_at,
                "error": state.error,
                "errorDetail": state.error_detail,
                "consoleCommands": state.console_commands,
            }));
        }
    }
    None
}

/// After restart: finish a restore that reached `restarting`, or mark interrupted ones failed.
pub async fn bootstrap(auth: &AuthState) -> ApiResult<()> {
    load_maintenance();
    // A backup that was running when the process ended (or whose row is inside a restored dump) cannot continue: its
    // row would block every further backup and restore.
    let _ = sqlx::query(
        "update backup.run set status = 'failed', error_code = 'backup.interrupted', finished_at = now() where status = 'running'",
    )
    .execute(&auth.db.pool)
    .await;
    let Some(state) = current() else {
        return Ok(());
    };
    if state.phase == "swapFailed" {
        tracing::error!("database swap failed during restore; maintenance mode stays on");
        return Ok(());
    }
    let pool = &auth.db.pool;
    if state.phase == "restarting" {
        let marker = take_marker(pool, &database_name(&auth.config.database_url)).await?;
        if marker.as_deref() == Some(state.restore_id.as_str()) {
            let finished = with_step(
                RestoreState {
                    phase: "done".into(),
                    ..state.clone()
                },
                "restart",
                "done",
                None,
            );
            let _ = sqlx::query("delete from core.session").execute(pool).await;
            // The backup holds the personal access tokens of its time: they end with the restore (service tokens stay).
            let revoked = sqlx::query("update core.api_token set revoked_at = now() where kind = 'personal' and revoked_at is null")
                .execute(pool)
                .await
                .map(|r| r.rows_affected())
                .unwrap_or(0);
            insert_restore_record(pool, &finished).await?;
            let mut details = json!({
                "fileName": finished.file_name,
                "backupCreatedAt": finished.backup_created_at,
                "safetyFileName": finished.safety_file_name,
                "previousDatabase": finished.previous_database,
                "method": finished.method,
                "personalTokensRevoked": revoked,
            });
            if let (Some(reason), Some(obj)) = (&finished.real_data_reason, details.as_object_mut()) {
                obj.insert("realDataReason".into(), json!(reason));
            }
            let _ = audit(pool, finished.user_id.as_deref(), None, "backup.restored", details).await;
            finish(finished);
            tracing::info!(file = %state.file_name, "restored backup finished after restart");
            return Ok(());
        }
        let failed = RestoreState {
            phase: "failed".into(),
            error: Some("backup.restoreRolledBack".into()),
            ..with_step(state.clone(), "restart", "failed", None)
        };
        insert_restore_record(pool, &failed).await?;
        let _ = audit(
            pool,
            failed.user_id.as_deref(),
            None,
            "backup.restore-failed",
            json!({ "fileName": failed.file_name, "code": failed.error }),
        )
        .await;
        finish(failed);
        return Ok(());
    }
    let failed = RestoreState {
        phase: "failed".into(),
        error: Some(state.error.clone().unwrap_or_else(|| "backup.restoreInterrupted".into())),
        ..state
    };
    insert_restore_record(pool, &failed).await?;
    let _ = audit(
        pool,
        failed.user_id.as_deref(),
        None,
        "backup.restore-failed",
        json!({ "fileName": failed.file_name, "code": failed.error }),
    )
    .await;
    finish(failed);
    Ok(())
}

async fn take_marker(pool: &PgPool, database: &str) -> ApiResult<Option<String>> {
    let comment: Option<String> = sqlx::query_scalar(
        "select shobj_description(oid, 'pg_database') from pg_database where datname = current_database()",
    )
    .fetch_optional(pool)
    .await?
    .flatten();
    let Some(comment) = comment.filter(|c| c.starts_with("forga-restore:")) else {
        return Ok(None);
    };
    let id = comment.trim_start_matches("forga-restore:").to_string();
    let _ = sqlx::query(sqlx::AssertSqlSafe(format!("comment on database {} is null", pg::quote_ident(database))))
        .execute(pool)
        .await;
    Ok(Some(id))
}

async fn set_marker(env: &PgEnv, database: &str, restore_id: &str) -> Result<(), BackupError> {
    let sql = format!(
        "comment on database {} is {}",
        pg::quote_ident(database),
        pg::quote_literal(&format!("forga-restore:{restore_id}"))
    );
    pg::run_sql(env, "postgres", &[&sql], "backup.restoreFailed").await?;
    Ok(())
}

async fn insert_restore_record(pool: &PgPool, state: &RestoreState) -> ApiResult<()> {
    let backup_created_at = state
        .backup_created_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc));
    let started_at = DateTime::parse_from_rfc3339(&state.started_at)
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());
    let real_data_until = if state.phase == "done" && state.real_data_reason.is_some() {
        Some(Utc::now() + chrono::TimeDelta::days(REAL_DATA_DAYS))
    } else {
        None
    };
    let steps = serde_json::to_value(&state.steps).unwrap_or(json!([]));
    sqlx::query(
        r#"insert into backup.restore (
             id, run_id, file_name, backup_created_at, safety_file_name, user_id, user_name,
             started_at, finished_at, method, phase, steps, error_code, error_detail,
             previous_database, real_data_reason, real_data_until
           ) values ($1,$2,$3,$4,$5,$6,$7,$8,now(),$9,$10,$11,$12,$13,$14,$15,$16)"#,
    )
    .bind(Uuid::now_v7())
    .bind(state.run_id.as_deref())
    .bind(&state.file_name)
    .bind(backup_created_at)
    .bind(state.safety_file_name.as_deref())
    .bind(state.user_id.as_deref())
    .bind(state.user_name.as_deref())
    .bind(started_at)
    .bind(&state.method)
    .bind(&state.phase)
    .bind(&steps)
    .bind(state.error.as_deref())
    .bind(state.error_detail.as_deref())
    .bind(state.previous_database.as_deref())
    .bind(state.real_data_reason.as_deref())
    .bind(real_data_until)
    .execute(pool)
    .await?;
    Ok(())
}

/// Starts a restore in the background; returns the status token.
pub async fn start(
    auth: &AuthState,
    user: &AuthedUser,
    path: &Path,
    file_name: &str,
    run_id: Uuid,
    passphrase: Option<&str>,
    safety_passphrase: Option<&str>,
    manifest: &Value,
    real_data: bool,
    real_data_reason: Option<&str>,
) -> ApiResult<String> {
    if current().is_some_and(|s| !matches!(s.phase.as_str(), "done" | "failed")) {
        return Err(ForgaError::conflict("backup.restoreRunning"));
    }
    if is_running(&auth.db.pool).await? {
        return Err(ForgaError::conflict("backup.running"));
    }
    let reason = if real_data {
        let r = real_data_reason.unwrap_or("").trim();
        if r.chars().count() < REAL_DATA_REASON_MIN {
            return Err(ForgaError::bad_request("backup.realDataReasonRequired"));
        }
        Some(r.to_string())
    } else {
        None
    };
    let method = if pg::can_create_database(&auth.db.pool).await {
        "swap"
    } else {
        "clean"
    };
    let mut bytes = [0u8; 32];
    rand::rngs::SysRng.try_fill_bytes(&mut bytes).expect("OS random source unavailable");
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let state = RestoreState {
        restore_id: run_id.to_string(),
        token_hash: hash_token(&token),
        run_id: Some(run_id.to_string()),
        file_name: file_name.to_string(),
        safety_file_name: None,
        user_id: Some(user.id.to_string()),
        user_name: Some(user.display_name.clone()),
        method: method.into(),
        previous_database: None,
        real_data_reason: reason.clone(),
        phase: "running".into(),
        steps: STEPS
            .iter()
            .map(|step| StepState {
                step: (*step).into(),
                state: "waiting".into(),
                detail: None,
            })
            .collect(),
        backup_created_at: manifest.get("createdAt").and_then(Value::as_str).map(str::to_string),
        started_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        error: None,
        error_detail: None,
        console_commands: None,
        schema_version: manifest.get("schemaVersion").and_then(Value::as_i64),
    };
    save(state.clone());
    let mut details = json!({
        "backupId": run_id.to_string(),
        "fileName": file_name,
        "backupCreatedAt": state.backup_created_at,
        "method": method,
    });
    if let (Some(reason), Some(obj)) = (&reason, details.as_object_mut()) {
        obj.insert("realDataReason".into(), json!(reason));
    }
    let _ = audit(&auth.db.pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "backup.restore-started", details).await;

    let auth = auth.clone();
    let path = path.to_path_buf();
    let passphrase = passphrase.map(str::to_string);
    let safety_passphrase = safety_passphrase.map(str::to_string);
    tokio::spawn(async move {
        if let Err(error) = run_restore(auth, state, path, passphrase, safety_passphrase).await {
            tracing::error!(?error, "restore background task failed");
        }
    });
    Ok(token)
}

async fn run_restore(
    auth: AuthState,
    mut state: RestoreState,
    path: PathBuf,
    passphrase: Option<String>,
    safety_passphrase: Option<String>,
) -> anyhow::Result<()> {
    let pool = auth.db.pool.clone();
    let step = |state: &mut RestoreState, name: &str, value: &str, detail: Option<Option<String>>| {
        *state = with_step(state.clone(), name, value, detail);
        save(state.clone());
    };
    let fail = |state: &mut RestoreState, name: &str, error: BackupError, keep: bool| {
        let detail = error.detail.as_deref().map(|d| {
            if d.len() > 2000 {
                d[d.len() - 2000..].to_string()
            } else {
                d.to_string()
            }
        });
        *state = RestoreState {
            phase: if keep { "swapFailed".into() } else { "failed".into() },
            error: Some(error.code.clone()),
            error_detail: detail,
            ..with_step(state.clone(), name, "failed", None)
        };
        save(state.clone());
    };

    // 1. Maintenance mode: other requests get 503; wait for in-flight ones (Nest `Maintenance.drain`).
    step(&mut state, "maintenance", "running", None);
    drain(30_000).await;
    step(&mut state, "maintenance", "done", None);

    // 2. Safety backup
    step(&mut state, "safetyBackup", "running", None);
    match create_safety(&auth, safety_passphrase.as_deref()).await {
        Ok(file_name) => {
            state.safety_file_name = file_name.clone();
            step(&mut state, "safetyBackup", "done", Some(file_name));
        }
        Err(error) => {
            tracing::warn!(code = %error.code, detail = ?error.detail, "safety backup before restore failed");
            fail(
                &mut state,
                "safetyBackup",
                BackupError::new("backup.safetyBackupFailed", Some(error.code)),
                false,
            );
            let _ = insert_restore_record(&pool, &state).await;
            let _ = audit(
                &pool,
                state.user_id.as_deref(),
                None,
                "backup.restore-failed",
                json!({ "fileName": state.file_name, "step": "safetyBackup", "code": state.error }),
            )
            .await;
            finish(state);
            return Ok(());
        }
    }

    // The table of contents is read before anything is restored: an unreadable dump stops here (Nest `RestoreService`).
    if let Err(error) = ops::read_list(&path, passphrase.as_deref(), &auth).await {
        fail(&mut state, "restore", error, false);
        let _ = insert_restore_record(&pool, &state).await;
        let _ = audit(
            &pool,
            state.user_id.as_deref(),
            None,
            "backup.restore-failed",
            json!({ "fileName": state.file_name, "step": "restore", "code": state.error }),
        )
        .await;
        finish(state);
        return Ok(());
    }

    let env = PgEnv::from_url(&auth.config.database_url)?;
    let database = env.database.clone();

    if state.method == "swap" {
        let target = pg::stamped_database(&database, "restore", Utc::now());
        step(&mut state, "restore", "running", Some(Some(target.clone())));
        let create = format!("create database {} template template0", pg::quote_ident(&target));
        if let Err(error) = async {
            pg::run_sql(&env, "postgres", &[&create], "backup.restoreFailed").await?;
            ops::restore_into(&path, passphrase.as_deref(), &env, &target, false).await?;
            set_marker(&env, &target, &state.restore_id).await?;
            Ok::<_, BackupError>(())
        }
        .await
        {
            let drop = format!("drop database if exists {} with (force)", pg::quote_ident(&target));
            let _ = pg::run_sql(&env, "postgres", &[&drop], "backup.restoreFailed").await;
            fail(&mut state, "restore", error, false);
            let _ = insert_restore_record(&pool, &state).await;
            let _ = audit(
                &pool,
                state.user_id.as_deref(),
                None,
                "backup.restore-failed",
                json!({ "fileName": state.file_name, "step": "restore", "code": state.error }),
            )
            .await;
            finish(state);
            return Ok(());
        }
        step(&mut state, "restore", "done", None);

        step(&mut state, "swap", "running", None);
        let previous = pg::stamped_database(&database, "before", Utc::now());
        let swap = [
            format!("alter database {} allow_connections false", pg::quote_ident(&database)),
            format!(
                "select count(pg_terminate_backend(pid)) from pg_stat_activity where datname = {} and pid <> pg_backend_pid()",
                pg::quote_literal(&database)
            ),
            format!(
                "alter database {} rename to {}",
                pg::quote_ident(&database),
                pg::quote_ident(&previous)
            ),
            format!(
                "alter database {} rename to {}",
                pg::quote_ident(&target),
                pg::quote_ident(&database)
            ),
            format!("alter database {} allow_connections true", pg::quote_ident(&previous)),
        ];
        let swap_refs: Vec<&str> = swap.iter().map(String::as_str).collect();
        let mut swapped = false;
        for attempt in 1..=3 {
            match pg::run_sql(&env, "postgres", &swap_refs, "backup.restoreFailed").await {
                Ok(_) => {
                    swapped = true;
                    break;
                }
                Err(error) if attempt == 3 => {
                    let back = [
                        format!(
                            "do $$ begin if exists (select 1 from pg_database where datname = {prev}) and not exists (select 1 from pg_database where datname = {db}) then execute {rename}; end if; end $$",
                            prev = pg::quote_literal(&previous),
                            db = pg::quote_literal(&database),
                            rename = pg::quote_literal(&format!(
                                "alter database {} rename to {}",
                                pg::quote_ident(&previous),
                                pg::quote_ident(&database)
                            )),
                        ),
                        format!("alter database {} allow_connections true", pg::quote_ident(&database)),
                    ];
                    let back_refs: Vec<&str> = back.iter().map(String::as_str).collect();
                    match pg::run_sql(&env, "postgres", &back_refs, "backup.restoreFailed").await {
                        Ok(_) => {
                            let drop = format!("drop database if exists {} with (force)", pg::quote_ident(&target));
                            let _ = pg::run_sql(&env, "postgres", &[&drop], "backup.restoreFailed").await;
                            fail(&mut state, "swap", error, false);
                            let _ = insert_restore_record(&pool, &state).await;
                            let _ = audit(
                                &pool,
                                state.user_id.as_deref(),
                                None,
                                "backup.restore-failed",
                                json!({ "fileName": state.file_name, "step": "swap", "code": state.error }),
                            )
                            .await;
                            finish(state);
                            return Ok(());
                        }
                        Err(_) => {
                            let commands = format!(
                                "{}\n{}",
                                back.iter()
                                    .map(|s| format!("psql -d postgres -c {}", serde_json::to_string(s).unwrap_or_default()))
                                    .collect::<Vec<_>>()
                                    .join("\n"),
                                format!(
                                    "psql -d postgres -c {}",
                                    serde_json::to_string(&format!("drop database if exists {};", target)).unwrap_or_default()
                                )
                            );
                            state.console_commands = Some(commands);
                            fail(&mut state, "swap", error, true);
                            return Ok(());
                        }
                    }
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_secs(1)).await,
            }
        }
        if swapped {
            state.previous_database = Some(previous.clone());
            step(&mut state, "swap", "done", Some(Some(previous)));
        }
    } else {
        // Clean: restore into the running database in one transaction.
        step(&mut state, "restore", "running", None);
        if let Err(error) = ops::restore_into(&path, passphrase.as_deref(), &env, &database, true).await {
            fail(&mut state, "restore", error, false);
            let _ = insert_restore_record(&pool, &state).await;
            let _ = audit(
                &pool,
                state.user_id.as_deref(),
                None,
                "backup.restore-failed",
                json!({ "fileName": state.file_name, "step": "restore", "code": state.error }),
            )
            .await;
            finish(state);
            return Ok(());
        }
        if let Err(error) = set_marker(&env, &database, &state.restore_id).await {
            tracing::warn!(?error, "setting restore marker failed");
        }
        // A backup without its own version table leaves the version table of the running database behind (a clean
        // restore only replaces what the dump contains): drop it, the migrator takes the database over at the next start.
        if state.schema_version.is_none() {
            if let Err(error) = sqlx::query("drop table if exists public.forga_schema_migrations").execute(&pool).await {
                tracing::warn!(?error, "dropping the version table after the restore failed");
            }
        }
        step(&mut state, "restore", "done", None);
        step(&mut state, "swap", "done", Some(None));
    }

    state = with_step(
        RestoreState {
            phase: "restarting".into(),
            ..state
        },
        "restart",
        "running",
        None,
    );
    save(state.clone());

    if !exit_after_restore() {
        // Development / tests (`FORGA_RESTORE_EXIT=off`): like Nest, the process stays in "restarting" until it is
        // restarted by hand; the next start finishes the restore (`bootstrap`).
        tracing::info!("restore done; waiting for the restart (FORGA_RESTORE_EXIT=off)");
        return Ok(());
    }

    tracing::warn!("restore done: process exits; migrations run at the next start");
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        std::process::exit(0);
    });
    Ok(())
}

async fn create_safety(auth: &AuthState, passphrase: Option<&str>) -> Result<Option<String>, BackupError> {
    let pool = &auth.db.pool;
    let loaded = load_settings(pool)
        .await
        .map_err(|e| BackupError::new("backup.safetyBackupFailed", Some(e.body.code.clone())))?;
    let target = target_dir(&loaded)
        .await
        .map_err(|e| BackupError::new("backup.safetyBackupFailed", Some(e.body.code.clone())))?;
    let id = Uuid::now_v7();
    let keep_until = Utc::now() + chrono::TimeDelta::days(SAFETY_KEEP_DAYS);
    sqlx::query(
        r#"insert into backup.run (id, trigger, user_id, user_name, started_at, status, target_path, encrypted, instance, app_version, keep_until)
           values ($1, 'safety', null, null, now(), 'running', $2, $3, $4, $5, $6)"#,
    )
    .bind(id)
    .bind(loaded.target_path())
    .bind(passphrase.is_some())
    .bind(instance_name())
    .bind(APP_VERSION)
    .bind(keep_until)
    .execute(pool)
    .await
    .map_err(|e| BackupError::new("backup.safetyBackupFailed", Some(e.to_string())))?;

    ops::run_create(
        auth,
        id,
        target,
        &loaded,
        passphrase.map(str::to_string),
        true,
        "safety",
        None,
    )
    .await
    .map_err(|e| BackupError::new("backup.safetyBackupFailed", Some(e.code)))?;

    let row = sqlx::query("select file_name, verification from backup.run where id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(|e| BackupError::new("backup.safetyBackupFailed", Some(e.to_string())))?;
    let Some(row) = row else {
        return Err(BackupError::coded("backup.safetyBackupFailed"));
    };
    use sqlx::Row;
    let file_name: Option<String> = row.get("file_name");
    let verification: Option<Value> = row.get("verification");
    if verification.as_ref().and_then(|v| v.get("ok").and_then(Value::as_bool)) != Some(true) {
        let code = verification
            .as_ref()
            .and_then(|v| v.get("error").and_then(Value::as_str))
            .unwrap_or("backup.verifyFailed");
        return Err(BackupError::new("backup.safetyBackupFailed", Some(code.into())));
    }
    Ok(file_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::routing::get;
    use axum::Router;
    use tower::ServiceExt;

    fn clear_state() {
        *STATE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn sample_state(phase: &str, maintenance_step: &str) -> RestoreState {
        RestoreState {
            restore_id: "r1".into(),
            token_hash: "abc".into(),
            run_id: None,
            file_name: "x.forgabackup".into(),
            safety_file_name: None,
            user_id: None,
            user_name: None,
            method: "clean".into(),
            previous_database: None,
            real_data_reason: None,
            phase: phase.into(),
            steps: STEPS
                .iter()
                .map(|step| StepState {
                    step: (*step).into(),
                    state: if *step == "maintenance" {
                        maintenance_step.into()
                    } else {
                        "waiting".into()
                    },
                    detail: None,
                })
                .collect(),
            backup_created_at: None,
            started_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            error: None,
            error_detail: None,
            console_commands: None,
            schema_version: None,
        }
    }

    #[test]
    fn restore_status_is_allowed_during_maintenance() {
        assert!(restore_status_allowed(&Method::GET, "/api/backup/restore/status"));
        assert!(!restore_status_allowed(&Method::POST, "/api/backup/restore/status"));
        assert!(!restore_status_allowed(&Method::GET, "/api/backup/status"));
    }

    #[tokio::test]
    async fn middleware_returns_nest_503_shape() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("forga-maintenance");
        std::env::set_var("FORGA_MAINTENANCE_FILE", &file);
        clear_state();
        let mut state = sample_state("running", "done");
        state.token_hash = hash_token("x");
        save(state);
        assert!(maintenance_active());

        let app = Router::new()
            .route("/api/backup/status", get(|| async { "ok" }))
            .route("/api/backup/restore/status", get(|| async { "status-ok" }))
            .layer(axum::middleware::from_fn(maintenance_middleware));

        let blocked = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/backup/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(blocked.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            blocked.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()),
            Some("15")
        );
        let body = to_bytes(blocked.into_body(), usize::MAX).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["code"], "maintenance");
        assert_eq!(json["retryAfter"], 15);

        // The status is answered by the middleware itself (the routes behind it need the database, which is renamed
        // during the swap): the handler "status-ok" is never reached.
        let status = |token: &'static str| Request::builder().method("GET").uri(format!("/api/backup/restore/status?token={token}")).body(Body::empty()).unwrap();
        let allowed = app.clone().oneshot(status("x")).await.unwrap();
        assert_eq!(allowed.status(), StatusCode::OK);
        let body = to_bytes(allowed.into_body(), usize::MAX).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["phase"], "running");
        let unknown = app.oneshot(status("other")).await.unwrap();
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
        let body = to_bytes(unknown.into_body(), usize::MAX).await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["code"], "backup.restoreNotFound");

        clear_state();
        let _ = std::fs::remove_file(&file);
        std::env::remove_var("FORGA_MAINTENANCE_FILE");
    }
}
