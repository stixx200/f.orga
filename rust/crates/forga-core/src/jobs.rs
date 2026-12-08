//! Background jobs (Phase 5 scaffolding): in-process schedulers with the same env gates as Nest.
//!
//! Nest uses plain `setInterval`/`setTimeout` (not `@nestjs/schedule`), gated by `FORGA_*_SCHEDULER=off`.
//! Reference: `local/rust-port/background-jobs.json`. Each job is a [`JobSpec`]: static metadata, a schedule and an
//! async handler. Handlers are either real SQL ports or stubs that log and cite the Nest source to fill in.
//!
//! Dual-run caution: while Nest still runs against the same database, run only one side's schedulers
//! (set the `FORGA_*_SCHEDULER=off` gates on one of them), otherwise jobs run twice.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Datelike, TimeZone, Utc};
use chrono_tz::Europe::Berlin;
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::config::Config;
use crate::db::Db;

type JobFuture = Pin<Box<dyn Future<Output = anyhow::Result<String>> + Send>>;
type JobHandler = fn(JobContext) -> JobFuture;

/// Job bodies that live in module crates (forga-core cannot depend on them): the module registers its body at
/// startup with [`register_job_body`], the core handler of the same job id calls it.
type JobBody = Arc<dyn Fn(JobContext) -> JobFuture + Send + Sync>;

fn bodies() -> &'static std::sync::RwLock<HashMap<&'static str, JobBody>> {
    static BODIES: std::sync::OnceLock<std::sync::RwLock<HashMap<&'static str, JobBody>>> = std::sync::OnceLock::new();
    BODIES.get_or_init(Default::default)
}

/// Registers the body of job `id` (the id of a [`JobSpec`]); a second registration replaces the first.
pub fn register_job_body<F, Fut>(id: &'static str, body: F)
where
    F: Fn(JobContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<String>> + Send + 'static,
{
    if let Ok(mut map) = bodies().write() {
        map.insert(id, Arc::new(move |ctx| Box::pin(body(ctx))));
    }
}

fn job_body(id: &str) -> Option<JobBody> {
    bodies().read().ok().and_then(|m| m.get(id).cloned())
}

/// What a handler gets: the shared pool and the process configuration.
#[derive(Clone)]
pub struct JobContext {
    pub db: Db,
    pub config: Arc<Config>,
}

/// How much of the Nest behaviour is ported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    /// Nest logic ported with real SQL.
    Real,
    /// Body mostly ported; host tools or dual-run caveats remain (e.g. backup `pg_dump`).
    Partial,
    /// Only logs; structure is ready to fill.
    Stub,
}

impl JobKind {
    fn as_str(self) -> &'static str {
        match self {
            JobKind::Real => "real",
            JobKind::Partial => "partial",
            JobKind::Stub => "stub",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Schedule {
    /// `delay` before the first run (zero = immediately), then every `every`.
    Interval { delay: Duration, every: Duration },
    /// First run after `startup_delay`, then daily at `hour` (Europe/Berlin).
    DailyAtBerlin { hour: u32, startup_delay: Duration },
}

struct JobSpec {
    id: &'static str,
    module: &'static str,
    env_gate: &'static str,
    cadence: &'static str,
    nest_file: &'static str,
    kind: JobKind,
    schedule: Schedule,
    handler: JobHandler,
    /// Registered even if the gate is `off` (Nest: backup runs in the test stage regardless).
    force_when: fn(&Config) -> bool,
}

#[derive(Debug, Default, Clone)]
struct JobState {
    runs: u64,
    last_started_at: Option<DateTime<Utc>>,
    last_finished_at: Option<DateTime<Utc>>,
    last_result: Option<String>,
    last_error: Option<String>,
}

struct JobEntry {
    id: &'static str,
    module: &'static str,
    env_gate: &'static str,
    cadence: &'static str,
    nest_file: &'static str,
    kind: JobKind,
    enabled: bool,
    state: Arc<Mutex<JobState>>,
}

/// Registered jobs and their last-run state; cheap to clone, shared with the health route.
#[derive(Clone)]
pub struct JobRegistry {
    entries: Arc<Vec<JobEntry>>,
    started_at: DateTime<Utc>,
    handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl JobRegistry {
    /// Ids of jobs whose scheduler is running (gate not `off`).
    pub fn enabled_ids(&self) -> Vec<&'static str> {
        self.entries.iter().filter(|e| e.enabled).map(|e| e.id).collect()
    }

    pub fn to_json(&self) -> Value {
        Value::Array(
            self.entries
                .iter()
                .map(|e| {
                    let s = e.state.lock().map(|s| s.clone()).unwrap_or_default();
                    json!({
                        "id": e.id,
                        "module": e.module,
                        "envGate": e.env_gate,
                        "cadence": e.cadence,
                        "nestSource": e.nest_file,
                        "implementation": e.kind.as_str(),
                        "enabled": e.enabled,
                        "runs": s.runs,
                        "lastStartedAt": s.last_started_at.map(iso),
                        "lastFinishedAt": s.last_finished_at.map(iso),
                        "lastResult": s.last_result,
                        "lastError": s.last_error,
                    })
                })
                .collect(),
        )
    }

    /// Stops all scheduler tasks (tests / orderly shutdown).
    pub fn abort_all(&self) {
        if let Ok(handles) = self.handles.lock() {
            for h in handles.iter() {
                h.abort();
            }
        }
    }
}

fn iso(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Nest: a scheduler is on unless its variable is exactly `off`.
pub fn gate_enabled(var: &str) -> bool {
    std::env::var(var).map(|v| v != "off").unwrap_or(true)
}

fn never(_: &Config) -> bool {
    false
}

/// Tick of the backup scheduler: one minute; tests shorten it with `FORGA_BACKUP_SCHEDULER_TICK_MS` (not in production).
fn backup_tick() -> Duration {
    let production = std::env::var("FORGA_STAGE").map(|s| s == "production").unwrap_or(false);
    let tick = std::env::var("FORGA_BACKUP_SCHEDULER_TICK_MS").ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|ms| *ms >= 50);
    match tick {
        Some(ms) if !production => Duration::from_millis(ms),
        _ => MINUTE,
    }
}

fn is_test_stage(c: &Config) -> bool {
    c.stage == "test"
}

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);
const DAY: Duration = Duration::from_secs(24 * 3600);

fn specs() -> Vec<JobSpec> {
    vec![
        JobSpec {
            id: "retention-daily",
            module: "core",
            env_gate: "FORGA_RETENTION_SCHEDULER",
            cadence: "1 min after start, then every 24h",
            nest_file: "libs/core/core-api/src/lib/retention/retention.service.ts",
            // All Nest registry categories are ported (`retention::UNPORTED_CATEGORIES` is empty).
            kind: JobKind::Real,
            schedule: Schedule::Interval { delay: MINUTE, every: DAY },
            handler: |c| Box::pin(retention_daily(c)),
            force_when: never,
        },
        JobSpec {
            id: "digest-weekly",
            module: "core",
            env_gate: "FORGA_DIGEST_SCHEDULER",
            cadence: "hourly check; sends on configured weekday/hour (Europe/Berlin)",
            nest_file: "libs/core/core-api/src/lib/tasks/digest.service.ts",
            kind: JobKind::Real,
            schedule: Schedule::Interval { delay: HOUR, every: HOUR },
            handler: |c| Box::pin(digest_weekly(c)),
            force_when: never,
        },
        JobSpec {
            id: "import-schedules",
            module: "core",
            env_gate: "FORGA_IMPORT_SCHEDULER",
            cadence: "1 min after start, then hourly; runs the calendar imports due by their weekday/hour (Europe/Berlin)",
            nest_file: "(Rust only, no Nest counterpart)",
            kind: JobKind::Real,
            schedule: Schedule::Interval { delay: MINUTE, every: HOUR },
            handler: |c| Box::pin(import_schedules(c)),
            force_when: never,
        },
        JobSpec {
            id: "respiratory-status-daily",
            module: "respiratory-protection",
            env_gate: "FORGA_STATUS_SCHEDULER",
            cadence: "1 min after start, then daily at 04:00 Europe/Berlin",
            nest_file: "modules/respiratory-protection/respiratory-protection-api/src/lib/evidence/evidence.service.ts",
            kind: JobKind::Real,
            schedule: Schedule::DailyAtBerlin { hour: 4, startup_delay: MINUTE },
            handler: |c| Box::pin(respiratory_status_daily(c)),
            force_when: never,
        },
        JobSpec {
            id: "privacy-access-report-cleanup",
            module: "privacy",
            env_gate: "FORGA_PRIVACY_SCHEDULER",
            cadence: "immediately at start, then every hour",
            nest_file: "modules/privacy/privacy-api/src/lib/access-report/access-report.service.ts",
            kind: JobKind::Real,
            schedule: Schedule::Interval { delay: Duration::ZERO, every: HOUR },
            handler: |c| Box::pin(privacy_access_report_cleanup(c)),
            force_when: never,
        },
        JobSpec {
            id: "backup-scheduled",
            module: "backup",
            env_gate: "FORGA_BACKUP_SCHEDULER",
            cadence: "every minute (due check + daily restore-DB cleanup)",
            nest_file: "modules/backup/backup-api/src/lib/backups/scheduler.ts",
            kind: JobKind::Partial,
            schedule: Schedule::Interval { delay: backup_tick(), every: backup_tick() },
            handler: |c| Box::pin(backup_scheduled(c)),
            // Nest also ticks in the test stage (real-data restore cleanup) when the gate is off.
            force_when: is_test_stage,
        },
    ]
}

/// Nest `AccessReportService.onApplicationBootstrap`: mark interrupted pending reports failed.
///
/// Runs even when `FORGA_PRIVACY_SCHEDULER=off` (Nest still recovers, then skips the hourly purge).
/// Only when this process owns privacy (`FORGA_RUST_MODULES` empty = all, or contains `privacy`).
pub async fn recover_interrupted_privacy_reports(db: &Db, config: &Config) -> anyhow::Result<u64> {
    if !(config.rust_modules.is_empty() || config.rust_modules.contains("privacy")) {
        return Ok(0);
    }
    let interrupted = sqlx::query(
        "update privacy.document set status = 'failed', error = 'privacy.generationInterrupted' where status = 'pending'",
    )
    .execute(&db.pool)
    .await?
    .rows_affected();
    if interrupted > 0 {
        tracing::info!(interrupted, "privacy access reports interrupted by restart marked failed");
    }
    Ok(interrupted)
}

/// Starts a tokio task per job whose gate is not `off`. Call once AppState (db + config) is ready.
pub fn spawn_all(db: Db, config: Arc<Config>) -> JobRegistry {
    let ctx = JobContext { db, config };
    let mut entries = Vec::new();
    let mut handles = Vec::new();
    for spec in specs() {
        let enabled = gate_enabled(spec.env_gate) || (spec.force_when)(&ctx.config);
        let state = Arc::new(Mutex::new(JobState::default()));
        if enabled {
            tracing::info!(job = spec.id, gate = spec.env_gate, kind = spec.kind.as_str(), "background job scheduled");
            handles.push(tokio::spawn(run_loop(
                spec.id,
                spec.schedule,
                spec.handler,
                ctx.clone(),
                state.clone(),
            )));
        } else {
            tracing::info!(job = spec.id, gate = spec.env_gate, "background job disabled ({}=off)", spec.env_gate);
        }
        entries.push(JobEntry {
            id: spec.id,
            module: spec.module,
            env_gate: spec.env_gate,
            cadence: spec.cadence,
            nest_file: spec.nest_file,
            kind: spec.kind,
            enabled,
            state,
        });
    }
    JobRegistry {
        entries: Arc::new(entries),
        started_at: Utc::now(),
        handles: Arc::new(Mutex::new(handles)),
    }
}

/// Next `hour`:00 Europe/Berlin strictly after `now`.
pub fn next_daily_berlin(now: DateTime<Utc>, hour: u32) -> DateTime<Utc> {
    let local = now.with_timezone(&Berlin);
    let mut date = local.date_naive();
    loop {
        if let Some(t) = Berlin
            .with_ymd_and_hms(date.year(), date.month(), date.day(), hour, 0, 0)
            .earliest()
        {
            let t = t.with_timezone(&Utc);
            if t > now {
                return t;
            }
        }
        date = date.succ_opt().expect("date overflow");
    }
}

async fn run_loop(id: &'static str, schedule: Schedule, handler: JobHandler, ctx: JobContext, state: Arc<Mutex<JobState>>) {
    match schedule {
        Schedule::Interval { delay, every } => {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let mut ticker = tokio::time::interval(every);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                // The first tick completes immediately, the next ones wait `every`.
                ticker.tick().await;
                execute(id, handler, &ctx, &state).await;
            }
        }
        Schedule::DailyAtBerlin { hour, startup_delay } => {
            tokio::time::sleep(startup_delay).await;
            loop {
                execute(id, handler, &ctx, &state).await;
                let now = Utc::now();
                let wait = (next_daily_berlin(now, hour) - now)
                    .to_std()
                    .unwrap_or(Duration::from_secs(60));
                tokio::time::sleep(wait).await;
            }
        }
    }
}

async fn execute(id: &'static str, handler: JobHandler, ctx: &JobContext, state: &Arc<Mutex<JobState>>) {
    if let Ok(mut s) = state.lock() {
        s.last_started_at = Some(Utc::now());
    }
    // Run in its own task so a panic cannot end the scheduler loop (Nest: errors never escape the timer).
    let result = tokio::spawn(handler(ctx.clone())).await;
    let outcome = match result {
        Ok(r) => r,
        Err(e) => Err(anyhow::anyhow!("job panicked: {e}")),
    };
    if let Ok(mut s) = state.lock() {
        s.runs += 1;
        s.last_finished_at = Some(Utc::now());
        match &outcome {
            Ok(msg) => {
                s.last_result = Some(msg.clone());
                s.last_error = None;
            }
            Err(e) => s.last_error = Some(e.to_string()),
        }
    }
    match outcome {
        Ok(msg) => tracing::info!(job = id, "{msg}"),
        Err(e) => tracing::error!(job = id, "background job failed: {e:#}"),
    }
}

// ----- Handlers -----

/// Nest: `RetentionService.run(false)`.
///
/// Body in [`crate::retention`]. Real: expired import uploads (1 day), the technical rules (`core.rate-limits`,
/// `mp-feuer.rows`, `mp-feuer.messages`), ported categories by the stored rules (section `retention`) or their defaults:
/// direct rules in bulk, the others as cases in `core.retention_case` (with history), stale due cases removed, audit
/// entry `retention.retention-applied`. All Nest registry categories are ported (see `retention::UNPORTED_CATEGORIES`).
async fn retention_daily(ctx: JobContext) -> anyhow::Result<String> {
    Ok(crate::retention::run(&ctx.db.pool, false, None).await.map_err(|e| anyhow::anyhow!("{e}"))?.summary())
}

/// Nest: `DigestService.sendIfScheduled` (body in [`crate::digest`]).
///
/// Real: schedule (`core.setting` `reminders`), once-per-week guard (`reminders.digest-sent` audit, shared with Nest),
/// recipients, mail text and delivery through [`crate::mail`]. Without SMTP settings the run logs and skips
/// (`mail.notConfigured`). Deadlines come from `digest::register_deadline_provider` (Nest-complete when the server
/// links the modules); with none registered the run skips so Nest can still own a dual-run digest.
async fn digest_weekly(ctx: JobContext) -> anyhow::Result<String> {
    crate::digest::run(ctx).await
}

/// Scheduled calendar imports (body in [`crate::import_schedule`]): every schedule whose slot has passed loads its
/// address and applies the import; results and row errors are stored with the schedule.
async fn import_schedules(ctx: JobContext) -> anyhow::Result<String> {
    crate::import_schedule::run_due(&ctx.db, &ctx.config).await
}

/// Nest: `EvidenceService.refresh()` without person IDs (traffic lights for fitness/status of all wearers).
///
/// The body lives in `forga-module-respiratory` (`status_job::run`, registered with [`register_job_body`] at startup).
/// Real there: wearers' traffic lights are recomputed, `respiratory_protection.status` is updated, a change to red
/// sets `notify_pending`, and pending mails go to `respiratory-protection.notify` holders via
/// [`crate::notifications`] (names gated by `security.mailHealthWithoutNames`).
/// Without a registered body (module crate not linked) the job only logs.
async fn respiratory_status_daily(ctx: JobContext) -> anyhow::Result<String> {
    match job_body("respiratory-status-daily") {
        Some(body) => body(ctx).await,
        None => {
            tracing::info!(
                job = "respiratory-status-daily",
                "no body registered (see modules/respiratory-protection/.../evidence/evidence.service.ts)"
            );
            Ok("stub".into())
        }
    }
}

/// Nest: `AccessReportService.purgeExpired` (hourly). Interrupted pending recovery runs at process
/// start via [`recover_interrupted_privacy_reports`] (also when this scheduler gate is off).
async fn privacy_access_report_cleanup(ctx: JobContext) -> anyhow::Result<String> {
    let purged = sqlx::query(
        "update privacy.document set content = null, deleted_at = now() where expires_at <= now() and deleted_at is null",
    )
    .execute(&ctx.db.pool)
    .await?
    .rows_affected();
    Ok(format!("access reports: {purged} expired files deleted"))
}

/// Nest: `BackupScheduler.tick`.
///
/// The body lives in `forga-module-backup` (`runIfDue` + once-per-Berlin-day restore-DB cleanup, registered with
/// [`register_job_body`] at startup). Real there: schedule/`isDue`, Nest-compatible `.forgabackup` when `pg_dump` is
/// available (else `backup.toolsMissing`), drop `_before_` DBs older than 7 days and leftover `_restore_`/
/// `_restoretest_` DBs older than 24h, plus `deleteExpiredRealData` on stage `test`. Without a registered body the
/// job only logs.
async fn backup_scheduled(ctx: JobContext) -> anyhow::Result<String> {
    match job_body("backup-scheduled") {
        Some(body) => body(ctx).await,
        None => {
            tracing::info!(
                job = "backup-scheduled",
                "no body registered (see modules/backup/backup-api/src/lib/backups/scheduler.ts)"
            );
            Ok("stub".into())
        }
    }
}

// ----- MP-Feuer runs (on demand, no timer) -----

/// Hook for API-triggered MP-Feuer runs (`POST /api/mp-feuer/runs/:id/dry-run|apply|cancel`).
///
/// Mirrors Nest `RunsService` (`modules/mp-feuer/mp-feuer-api/src/lib/runs/runs.service.ts`): at most one run works at a
/// time (DB lock `mp_feuer.run.lock`), cancellation is a flag (`cancel_requested`) the worker checks between parts.
#[derive(Clone, Default)]
pub struct MpFeuerRuns {
    working: Arc<Mutex<HashMap<Uuid, JoinHandle<()>>>>,
}

impl MpFeuerRuns {
    pub fn new() -> Self {
        Self::default()
    }

    /// Tracks an in-flight MP-Feuer worker task. Status/`lock`/`started_at` and dataset processing live in the
    /// caller's `work` future (`forga-module-mp-feuer` dry-run/apply), mirroring Nest `RunsService.start`.
    pub fn start_background<F>(&self, run_id: Uuid, work: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let working = self.working.clone();
        let handle = tokio::spawn(async move {
            work.await;
            if let Ok(mut w) = working.lock() {
                w.remove(&run_id);
            }
        });
        if let Ok(mut w) = self.working.lock() {
            w.insert(run_id, handle);
        }
    }

    /// Real: `cancel_requested = true` for a working run; returns whether a row was affected.
    /// The worker stops after its current part (Nest `cancel`).
    pub async fn request_cancel(&self, db: &Db, run_id: Uuid) -> anyhow::Result<bool> {
        let n = sqlx::query(
            "update mp_feuer.run set cancel_requested = true where id = $1 and status in ('dry-running', 'applying')",
        )
        .bind(run_id)
        .execute(&db.pool)
        .await?
        .rows_affected();
        Ok(n > 0)
    }

    /// Real: runs that were working when the server stopped fail as interrupted (Nest `recoverInterrupted`).
    pub async fn recover_interrupted(&self, db: &Db) -> anyhow::Result<u64> {
        Ok(sqlx::query(
            "update mp_feuer.run set status = 'failed', error = 'mp-feuer.interrupted', lock = null, finished_at = now() \
             where status in ('dry-running', 'applying')",
        )
        .execute(&db.pool)
        .await?
        .rows_affected())
    }

    pub fn working_ids(&self) -> Vec<Uuid> {
        self.working.lock().map(|w| w.keys().copied().collect()).unwrap_or_default()
    }
}

/// Nest `MpFeuerRuns.onApplicationBootstrap` / `recoverInterrupted`.
///
/// Only when this process owns mp-feuer (`FORGA_RUST_MODULES` empty = all, or contains `mp-feuer`),
/// so a dual-run Nest host can keep an in-flight worker.
pub async fn recover_interrupted_mp_feuer_runs(db: &Db, config: &Config) -> anyhow::Result<u64> {
    if !(config.rust_modules.is_empty() || config.rust_modules.contains("mp-feuer")) {
        return Ok(0);
    }
    let interrupted = MpFeuerRuns::new().recover_interrupted(db).await?;
    if interrupted > 0 {
        tracing::info!(interrupted, "mp-feuer runs interrupted by restart marked failed");
    }
    Ok(interrupted)
}

// ----- Health -----

#[derive(Clone)]
struct HealthState {
    db: Db,
    jobs: JobRegistry,
}

/// `GET /api/core/health`: process up, database reachable, registered jobs with last-run state.
pub fn health_routes(db: Db, jobs: JobRegistry) -> Router {
    Router::new()
        .route("/api/core/health", get(health))
        .with_state(HealthState { db, jobs })
}

async fn health(State(state): State<HealthState>) -> Json<Value> {
    let database = sqlx::query_scalar::<_, i32>("select 1")
        .fetch_one(&state.db.pool)
        .await
        .is_ok();
    Json(json!({
        "ok": true,
        "service": "forga-server",
        "database": if database { "up" } else { "down" },
        "startedAt": iso(state.jobs.started_at),
        "uptimeSeconds": (Utc::now() - state.jobs.started_at).num_seconds().max(0),
        "jobs": state.jobs.to_json(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_daily_is_after_now_and_at_hour_berlin() {
        let now = Utc.with_ymd_and_hms(2026, 7, 1, 10, 0, 0).unwrap();
        let next = next_daily_berlin(now, 4);
        assert!(next > now);
        assert_eq!(next.with_timezone(&Berlin).format("%H:%M").to_string(), "04:00");
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 7, 2, 2, 0, 0).unwrap());
    }

    #[test]
    fn next_daily_same_day_when_before_hour() {
        let now = Utc.with_ymd_and_hms(2026, 1, 10, 1, 0, 0).unwrap();
        assert_eq!(next_daily_berlin(now, 4), Utc.with_ymd_and_hms(2026, 1, 10, 3, 0, 0).unwrap());
    }

    #[test]
    fn next_refresh_runs_today_at_4_berlin_time_or_tomorrow_once_that_has_passed() {
        // 2026-10-25 is the end of summer time: 4:00 is 03:00 UTC.
        let at = |y, m, d, h, min| Utc.with_ymd_and_hms(y, m, d, h, min, 0).unwrap();
        assert_eq!(next_daily_berlin(at(2026, 10, 25, 1, 30), 4), at(2026, 10, 25, 3, 0));
        assert_eq!(next_daily_berlin(at(2026, 10, 25, 3, 0), 4), at(2026, 10, 26, 3, 0));
        // Summer time: 4:00 is 02:00 UTC.
        assert_eq!(next_daily_berlin(at(2026, 7, 1, 12, 0), 4), at(2026, 7, 2, 2, 0));
    }
}
