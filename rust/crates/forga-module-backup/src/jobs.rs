//! Scheduled backups (Nest `BackupScheduler.tick` / `runIfDue`): due check in Europe/Berlin, start a scheduled run
//! (real `.forgabackup` when `pg_dump` is available; otherwise `backup.toolsMissing`), once-per-Berlin-day cleanup of
//! restore databases older than 7 days (`_before_`) or 24 hours (`_restore_` / `_restoretest_`).
//!
//! Gate `FORGA_BACKUP_SCHEDULER=off` skips `runIfDue` and the restore cleanup; the job still runs in stage `test`
//! and wipes restored real data after 7 days (`deleteExpiredRealData`).

use std::sync::Mutex;

use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::auth::AuthState;
use forga_core::error::ForgaError;
use forga_core::jobs::{gate_enabled, register_job_body, JobContext};
use serde_json::json;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::pg;
use crate::write::{
    audit, backup_root, clean_up_restore_databases, instance_name, is_running, load_settings, settings_saved, target_dir,
    APP_VERSION,
};

/// A scheduled backup missed by more than this is skipped (Nest `CATCH_UP_MS`).
const CATCH_UP: chrono::TimeDelta = chrono::TimeDelta::hours(12);

/// Registers the body of `backup-scheduled` (call once at startup, like Nest `onApplicationBootstrap`).
pub fn register_jobs() {
    register_job_body("backup-scheduled", |ctx| async move { run(ctx).await });
}

fn api_error(error: ForgaError) -> anyhow::Error {
    anyhow::anyhow!("{}", error.body.code)
}

/// Nest `BackupScheduler.tick`.
pub async fn run(ctx: JobContext) -> anyhow::Result<String> {
    let now = Utc::now();
    let scheduled = gate_enabled("FORGA_BACKUP_SCHEDULER");
    let mut parts = Vec::new();
    if scheduled {
        parts.push(match run_if_due(&ctx, now).await? {
            Some(line) => line,
            None => "no backup due".into(),
        });
    } else {
        parts.push("scheduler off (cleanup only in test)".into());
    }
    parts.push(maybe_cleanup(&ctx, now, scheduled).await?);
    Ok(parts.join("; "))
}

/// Nest `runIfDue`: returns a summary when a scheduled backup was started, or `None`.
async fn run_if_due(ctx: &JobContext, now: DateTime<Utc>) -> anyhow::Result<Option<String>> {
    if backup_root().is_none() || is_running(&ctx.db.pool).await.map_err(api_error)? {
        return Ok(None);
    }
    if !settings_saved(&ctx.db.pool).await.map_err(api_error)? {
        return Ok(None);
    }
    let loaded = load_settings(&ctx.db.pool).await.map_err(api_error)?;
    let last = last_scheduled(&ctx.db.pool).await.map_err(api_error)?;
    if !is_due(now, loaded.schedule_mode(), loaded.schedule_time(), last) {
        return Ok(None);
    }

    let auth = AuthState {
        db: ctx.db.clone(),
        config: ctx.config.clone(),
    };
    match start_scheduled(&auth, &loaded).await {
        Ok(id) => Ok(Some(format!("scheduled backup {id} finished"))),
        Err(error) => {
            let code = error.body.code.clone();
            let id = record_failure(&auth, &loaded, &code, None)
                .await
                .map_err(api_error)?;
            Ok(Some(format!("scheduled backup {id} failed to start ({code})")))
        }
    }
}

/// Nest `BackupsService.start('scheduled')` then create (awaits completion in the job).
async fn start_scheduled(auth: &AuthState, loaded: &crate::write::Loaded) -> Result<Uuid, ForgaError> {
    let pool = &auth.db.pool;
    if is_running(pool).await? {
        return Err(ForgaError::conflict("backup.running"));
    }
    let target = target_dir(loaded).await?;
    let passphrase = if loaded.encryption() {
        loaded.passphrase(auth)
    } else {
        None
    };
    if loaded.encryption() && passphrase.is_none() {
        return Err(ForgaError::bad_request("backup.noPassphrase"));
    }
    let verify = loaded.verify_after_backup();
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into backup.run (id, trigger, user_id, user_name, started_at, status, target_path, encrypted, instance, app_version)
           values ($1, 'scheduled', null, null, now(), 'running', $2, $3, $4, $5)"#,
    )
    .bind(id)
    .bind(loaded.target_path())
    .bind(passphrase.is_some())
    .bind(instance_name())
    .bind(APP_VERSION)
    .execute(pool)
    .await?;

    let _ = crate::ops::run_create(auth, id, target, loaded, passphrase, verify, "scheduled", None).await;
    Ok(id)
}

/// Nest `recordFailure`: a scheduled run that could not even start (e.g. no passphrase, target missing).
async fn record_failure(
    auth: &AuthState,
    loaded: &crate::write::Loaded,
    code: &str,
    detail: Option<&str>,
) -> Result<Uuid, ForgaError> {
    let pool = &auth.db.pool;
    let id = Uuid::now_v7();
    let started = Utc::now();
    sqlx::query(
        r#"insert into backup.run (id, trigger, started_at, finished_at, status, target_path, instance, app_version, error_code, error_detail)
           values ($1, 'scheduled', $2, $2, 'failed', $3, $4, $5, $6, $7)"#,
    )
    .bind(id)
    .bind(started)
    .bind(loaded.target_path())
    .bind(instance_name())
    .bind(APP_VERSION)
    .bind(code)
    .bind(detail.map(|s| s.chars().take(4000).collect::<String>()))
    .execute(pool)
    .await?;
    let _ = audit(pool, None, None, "backup.failed", json!({ "backupId": id.to_string(), "trigger": "scheduled", "code": code })).await;
    if crate::ops::notify_on_failure(loaded) {
        crate::ops::notify_failure(auth, id, code, started).await;
    }
    Ok(id)
}

async fn last_scheduled(pool: &PgPool) -> Result<Option<DateTime<Utc>>, ForgaError> {
    Ok(sqlx::query_scalar(
        "select started_at from backup.run where trigger = 'scheduled' order by started_at desc limit 1",
    )
    .fetch_optional(pool)
    .await?)
}

/// Nest `isDue` (`modules/backup/.../rules.ts`).
fn is_due(now: DateTime<Utc>, mode: &str, time: &str, last_scheduled: Option<DateTime<Utc>>) -> bool {
    if mode == "off" {
        return false;
    }
    let (date, _, weekday) = berlin_parts(now);
    if !runs_on(mode, weekday) {
        return false;
    }
    let Some(at) = berlin_at(&date, time) else {
        return false;
    };
    now >= at && now - at < CATCH_UP && last_scheduled.map(|last| last < at).unwrap_or(true)
}

fn runs_on(mode: &str, weekday: u32) -> bool {
    mode == "daily" || (mode == "weekdays" && weekday <= 5)
}

fn runs_on_date(mode: &str, date: &str) -> bool {
    let Some(day) = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok() else {
        return false;
    };
    // Nest: `berlinParts(new Date(\`${date}T12:00:00Z\`)).weekday`.
    let Some(noon) = day.and_hms_opt(12, 0, 0) else {
        return false;
    };
    let weekday = Utc.from_utc_datetime(&noon).with_timezone(&Berlin).weekday().number_from_monday();
    runs_on(mode, weekday)
}

fn add_days(date: &str, days: i64) -> Option<String> {
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    Some((day + chrono::TimeDelta::days(days)).format("%Y-%m-%d").to_string())
}

/// Nest `nextScheduled` – next run after `now`, or `now` when due in the catch-up window.
pub fn next_scheduled(now: DateTime<Utc>, mode: &str, time: &str, last_scheduled: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    if mode == "off" {
        return None;
    }
    if is_due(now, mode, time, last_scheduled) {
        return Some(now);
    }
    let today = berlin_parts(now).0;
    for day in 0..8 {
        let date = add_days(&today, day)?;
        if !runs_on_date(mode, &date) {
            continue;
        }
        let at = berlin_at(&date, time)?;
        if at > now {
            return Some(at);
        }
    }
    None
}

/// Local date (`YYYY-MM-DD`), time (`HH:MM`) and ISO weekday (1 = Monday) in Europe/Berlin.
fn berlin_parts(now: DateTime<Utc>) -> (String, String, u32) {
    let local = now.with_timezone(&Berlin);
    (
        local.format("%Y-%m-%d").to_string(),
        local.format("%H:%M").to_string(),
        local.weekday().number_from_monday(),
    )
}

/// Instant of a local date and time in Europe/Berlin (Nest `berlinTime`). Two rounds settle the offset also around the
/// change of summer time, so a time that does not exist (02:30 on the day the clocks go forward) or exists twice
/// still gives one instant and the backup is not skipped that day.
fn berlin_at(date: &str, time: &str) -> Option<DateTime<Utc>> {
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let clock = NaiveTime::parse_from_str(time, "%H:%M").ok()?;
    let wanted = day.and_time(clock);
    let mut guess = Utc.from_utc_datetime(&wanted);
    for _ in 0..2 {
        let local = guess.with_timezone(&Berlin).naive_local();
        guess += wanted - local;
    }
    Some(guess)
}

/// Once per Berlin calendar day: real-data wipe on test stage; restore-DB cleanup when the scheduler is on.
async fn maybe_cleanup(ctx: &JobContext, now: DateTime<Utc>, scheduled: bool) -> anyhow::Result<String> {
    static CLEANED_ON: Mutex<Option<String>> = Mutex::new(None);
    let today = berlin_parts(now).0;
    {
        let mut guard = CLEANED_ON.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_deref() == Some(today.as_str()) {
            return Ok("cleanup already done today".into());
        }
        *guard = Some(today);
    }
    if ctx.config.stage == "test" {
        if delete_expired_real_data(ctx, now).await? {
            return Ok("deleted expired real data (test stage)".into());
        }
    }
    if !scheduled {
        return Ok("cleanup skipped (scheduler off)".into());
    }
    let dropped = clean_up_restore_databases(&ctx.db.pool, &ctx.config.database_url, now)
        .await
        .map_err(api_error)?;
    Ok(format!("restore cleanup: {dropped} old databases dropped"))
}

const MODULE_SCHEMAS: &[&str] = &[
    "core",
    "masterdata",
    "incidents",
    "training",
    "respiratory_protection",
    "compensation",
    "equipment",
    "cost_recovery",
    "promotions",
    "clothing",
    "duty_officer",
    "info_terminal",
    "mp_feuer",
    "backup",
    "privacy",
    "personal",
];

/// Nest `RestoreService.deleteExpiredRealData` – only on stage `test`, after `real_data_until`.
/// Drops every f.orga schema, the Nest record `forga_migrations` and the version table of the migrator (the next start
/// builds an empty database from the baseline), then exits when `FORGA_RESTORE_EXIT` is not `off`.
async fn delete_expired_real_data(ctx: &JobContext, now: DateTime<Utc>) -> anyhow::Result<bool> {
    if crate::restore::maintenance_active() {
        return Ok(false);
    }
    let pool = &ctx.db.pool;
    let expired = sqlx::query(
        r#"select id, file_name from backup.restore
           where real_data_until is not null and real_data_until <= $1 and phase = 'done'"#,
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    if expired.is_empty() {
        return Ok(false);
    }
    if let Ok(loaded) = load_settings(pool).await {
        if let Ok(target) = target_dir(&loaded).await {
            for row in &expired {
                let file_name: String = row.get("file_name");
                if !file_name.contains('/') && !file_name.contains('\\') {
                    let _ = tokio::fs::remove_file(target.join(&file_name)).await;
                }
            }
        }
    }
    let names: Vec<String> = expired.iter().map(|r| r.get::<String, _>("file_name")).collect();
    tracing::warn!(
        files = ?names,
        "test stage: deleting all data 7 days after real data was restored"
    );
    let list = MODULE_SCHEMAS
        .iter()
        .map(|s| pg::quote_ident(s))
        .collect::<Vec<_>>()
        .join(", ");
    // One statement per call (a prepared statement takes no several commands), in one transaction: the schemas and the
    // version table go together.
    let mut tx = pool.begin().await?;
    for sql in [
        format!("drop schema if exists {list} cascade"),
        "drop table if exists public.forga_migrations".to_string(),
        "drop table if exists public.forga_schema_migrations".to_string(),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    if std::env::var("FORGA_RESTORE_EXIT").ok().as_deref() != Some("off") {
        tracing::warn!("real-data wipe done: process exits so migrations recreate an empty database");
        tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            std::process::exit(0);
        });
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use chrono::Timelike;

    use super::*;

    #[test]
    fn due_daily_within_catch_up_window() {
        // 2026-11-25 01:35 UTC = 02:35 Berlin (CET).
        let now = Utc.with_ymd_and_hms(2026, 11, 25, 1, 35, 0).unwrap();
        assert!(is_due(now, "daily", "02:30", None));
        let before = Utc.with_ymd_and_hms(2026, 11, 25, 1, 20, 0).unwrap();
        assert!(is_due(now, "daily", "02:30", Some(before)));
        let after_slot = Utc.with_ymd_and_hms(2026, 11, 25, 1, 31, 0).unwrap();
        assert!(!is_due(now, "daily", "02:30", Some(after_slot)));
        assert!(!is_due(now, "off", "02:30", None));
    }

    #[test]
    fn weekdays_skips_sunday() {
        // 2026-11-22 is Sunday; 01:35 UTC = 02:35 Berlin.
        let sunday = Utc.with_ymd_and_hms(2026, 11, 22, 1, 35, 0).unwrap();
        assert!(!is_due(sunday, "weekdays", "02:30", None));
        let monday = Utc.with_ymd_and_hms(2026, 11, 23, 1, 35, 0).unwrap();
        assert!(is_due(monday, "weekdays", "02:30", None));
    }

    fn utc(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn converts_berlin_local_time_also_in_summer_time() {
        assert_eq!(berlin_at("2026-01-15", "02:30").unwrap(), utc("2026-01-15T01:30:00Z"));
        assert_eq!(berlin_at("2026-07-15", "02:30").unwrap(), utc("2026-07-15T00:30:00Z"));
    }

    #[test]
    fn a_time_inside_the_change_of_summer_time_still_gives_an_instant() {
        // 2026-03-29: 02:30 does not exist (clocks go from 02:00 to 03:00); 2026-10-25: 02:30 exists twice.
        assert_eq!(berlin_at("2026-03-29", "02:30").unwrap(), utc("2026-03-29T01:30:00Z"));
        assert!(berlin_at("2026-10-25", "02:30").is_some());
        let sunday = utc("2026-03-29T01:45:00Z");
        assert!(is_due(sunday, "daily", "02:30", None));
        assert_eq!(next_scheduled(utc("2026-03-28T20:00:00Z"), "daily", "02:30", None), Some(utc("2026-03-29T01:30:00Z")));
    }

    #[test]
    fn is_due_once_per_day_after_the_time() {
        let at = utc("2026-01-15T01:30:00Z");
        assert!(!is_due(utc("2026-01-15T01:29:00Z"), "daily", "02:30", None));
        assert!(is_due(utc("2026-01-15T01:31:00Z"), "daily", "02:30", None));
        assert!(!is_due(utc("2026-01-15T01:45:00Z"), "daily", "02:30", Some(at)));
        assert!(is_due(utc("2026-01-15T01:45:00Z"), "daily", "02:30", Some(utc("2026-01-14T01:30:00Z"))));
        // Missed by more than 12 hours: wait for the next day.
        assert!(!is_due(utc("2026-01-15T14:00:00Z"), "daily", "02:30", None));
        assert!(!is_due(utc("2026-01-15T01:31:00Z"), "off", "02:30", None));
    }

    #[test]
    fn the_weekday_schedule_skips_weekends() {
        // 2026-01-17 is a Saturday.
        assert!(!is_due(utc("2026-01-17T01:31:00Z"), "weekdays", "02:30", None));
        assert_eq!(next_scheduled(utc("2026-01-17T01:31:00Z"), "weekdays", "02:30", None), Some(utc("2026-01-19T01:30:00Z")));
        assert_eq!(
            next_scheduled(utc("2026-01-15T01:45:00Z"), "daily", "02:30", Some(utc("2026-01-15T01:30:00Z"))),
            Some(utc("2026-01-16T01:30:00Z"))
        );
        assert_eq!(next_scheduled(utc("2026-01-15T01:45:00Z"), "off", "02:30", None), None);
    }

    #[test]
    fn berlin_at_matches_schedule_time() {
        let at = berlin_at("2026-11-25", "02:30").unwrap();
        let local = at.with_timezone(&Berlin);
        assert_eq!(local.hour(), 2);
        assert_eq!(local.minute(), 30);
    }
}
