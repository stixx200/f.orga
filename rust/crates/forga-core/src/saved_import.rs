//! Saved calendar imports: a profile with column mapping, options and a calendar address, kept by name. A saved import
//! can run on a schedule (job `import-schedules`, hourly due check), can be previewed and run by hand, and can delete
//! the entries that disappeared from the calendar.
//!
//! - The address may carry a secret token: it is stored encrypted (`FORGA_SECRET_KEY`), never sent back (only
//!   scheme and host as `display`), never logged and never part of audit entries or error lists.
//! - The right to configure and to run is the right of the profile (`import_lookups::profile_permission`), held
//!   without a pending step-up when configuring. A scheduled run acts as the user who saved the import last and checks at
//!   every run that the user is active and still holds the right through a role (a step-up cannot be given unattended).
//! - Row errors (unknown or ambiguous person, invalid date) never stop the other rows; they are recorded with the run
//!   (`last_errors`, at most [`MAX_ERRORS`]) and shown to the administrators.
//! - Deletion of removed entries (`delete_missing`, off by default) only ever touches entries this saved import delivered
//!   itself (`core.saved_import_entry`), see [`plan_deletions`] for the safety rules.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Europe::Berlin;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::auth::{load_held_permissions, AuthState, AuthedUser};
use crate::config::Config;
use crate::crypto::{decrypt_secret, encrypt_secret, server_key};
use crate::db::Db;
use crate::error::{ApiResult, ForgaError};
use crate::events::EventContext;
use crate::guard;
use crate::import_lookups;
use crate::import_parse::{calendar_time, parse_ics, ICS_HEADERS};
use crate::import_run::{ImportRow, ImportRunInput, ImportRunners, ImportSource, SyncEntry};
use crate::import_suggest::suggest_mapping;
use crate::import_url_fetch::{calendar_url, display_url, fetch_calendar};

const PROFILES_JSON: &str = include_str!("import_profiles.json");
/// Row errors kept per run.
pub const MAX_ERRORS: usize = 50;
/// A failed run is tried again every hour for this long after its slot.
const RETRY_HOURS: i64 = 6;
/// Deletions that are always allowed in one run, however few entries there are.
pub const MIN_DELETE_LIMIT: usize = 5;
/// Share of the tracked entries (percent) a run may delete without confirmation.
pub const DELETE_SHARE_PERCENT: usize = 25;
/// Deleted UIDs listed in the audit entry.
const MAX_AUDITED_DELETIONS: usize = 50;

static RUNNERS: OnceLock<ImportRunners> = OnceLock::new();

/// The server registers its import runners once at start (the job and the routes use them).
pub fn register_runners(runners: ImportRunners) {
    let _ = RUNNERS.set(runners);
}

fn catalog() -> Vec<Value> {
    serde_json::from_str::<Value>(PROFILES_JSON).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default()
}

/// The default column mapping for a calendar table, if the profile's required fields are all covered by the calendar columns.
pub fn calendar_mapping(profile: &Value) -> Option<HashMap<String, Option<String>>> {
    let headers: Vec<String> = ICS_HEADERS.iter().map(|h| (*h).to_string()).collect();
    let suggested = suggest_mapping(profile, &headers);
    let mapping: HashMap<String, Option<String>> = suggested
        .as_object()?
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().map(str::to_string)))
        .collect();
    let covered = profile.get("fields")?.as_array()?.iter().all(|f| {
        let required = f.get("required").and_then(Value::as_bool).unwrap_or(false);
        let key = f.get("key").and_then(Value::as_str).unwrap_or("");
        !required || mapping.get(key).map(Option::is_some).unwrap_or(false)
    });
    covered.then_some(mapping)
}

/// Profiles a calendar can fill (derived from the catalog).
pub fn calendar_profiles() -> Vec<Value> {
    catalog().into_iter().filter(|p| calendar_mapping(p).is_some()).collect()
}

// ----- Deletion of entries removed from the calendar -----

/// Why a run does not delete although entries disappeared (or could not be judged).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// No event with a readable begin in the feed (empty, broken or not a calendar).
    EmptyFeed,
    /// The feed contains recurring events (`RRULE`, `RECURRENCE-ID`), which are not expanded: the UID list is incomplete.
    RecurringEvents,
    /// More entries would be deleted than allowed without confirmation.
    TooMany { count: usize, limit: usize },
}

impl Refusal {
    pub fn code(&self) -> &'static str {
        match self {
            Self::EmptyFeed => "imports.sync.emptyFeed",
            Self::RecurringEvents => "imports.sync.recurringEvents",
            Self::TooMany { .. } => "imports.sync.tooManyDeletions",
        }
    }

    pub fn params(&self) -> Value {
        match self {
            Self::TooMany { count, limit } => json!({ "count": count, "limit": limit }),
            _ => json!({}),
        }
    }
}

/// What a run would delete.
#[derive(Debug, Clone, Default)]
pub struct DeletionPlan {
    pub candidates: Vec<SyncEntry>,
    pub refusal: Option<Refusal>,
}

impl DeletionPlan {
    /// The entries to delete now (none when refused).
    pub fn to_delete(&self) -> &[SyncEntry] {
        if self.refusal.is_some() {
            &[]
        } else {
            &self.candidates
        }
    }
}

/// The deletion safety rules. `tracked` are the entries this saved import delivered earlier, still exist, are not claimed
/// by another saved import and have not been changed in f.orga since the import. `feed_uids` holds EVERY UID of the feed
/// (also of rows with errors, so a row problem never deletes). `earliest` is the earliest readable begin in the feed.
///
/// 1. No readable event in the feed: nothing is deleted (not overridable).
/// 2. Recurring events in the feed: nothing is deleted (not overridable).
/// 3. Only entries that begin in the future and not before the earliest event of the feed are considered (feeds omit
///    old events; past duties are history).
/// 4. At most max(5, 25 %) of those entries (and never all of them when there are several) are deleted; more is refused
///    unless `confirmed` (manual run after the preview).
pub fn plan_deletions(
    tracked: &[SyncEntry],
    feed_uids: &HashSet<String>,
    earliest: Option<DateTime<Utc>>,
    recurring: bool,
    now: DateTime<Utc>,
    confirmed: bool,
) -> DeletionPlan {
    let Some(earliest) = earliest.filter(|_| !feed_uids.is_empty()) else {
        return DeletionPlan { candidates: vec![], refusal: Some(Refusal::EmptyFeed) };
    };
    if recurring {
        return DeletionPlan { candidates: vec![], refusal: Some(Refusal::RecurringEvents) };
    }
    let floor = earliest.max(now);
    let in_window: Vec<&SyncEntry> = tracked.iter().filter(|e| e.from >= floor).collect();
    let candidates: Vec<SyncEntry> = in_window.iter().filter(|e| !feed_uids.contains(&e.uid)).map(|e| (*e).clone()).collect();
    let total = in_window.len();
    let mut limit = MIN_DELETE_LIMIT.max((total * DELETE_SHARE_PERCENT).div_ceil(100));
    if total > 1 {
        limit = limit.min(total - 1);
    }
    let refusal = (candidates.len() > limit && !confirmed).then(|| Refusal::TooMany { count: candidates.len(), limit });
    DeletionPlan { candidates, refusal }
}

/// Whether the feed has recurring events (the parser reads every VEVENT once and ignores the rules).
pub fn has_recurring_events(text: &str) -> bool {
    text.lines().any(|l| {
        let l = l.trim_start().to_uppercase();
        l.starts_with("RRULE") || l.starts_with("RECURRENCE-ID")
    })
}


// ----- Time slots -----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rhythm {
    Weekly,
    Daily,
}

impl Rhythm {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "weekly" => Some(Self::Weekly),
            "daily" => Some(Self::Daily),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Weekly => "weekly",
            Self::Daily => "daily",
        }
    }
}

fn slot_on(date: NaiveDate, hour: u32) -> Option<DateTime<Utc>> {
    let naive = date.and_time(NaiveTime::from_hms_opt(hour, 0, 0)?);
    // In the gap of the switch to summer time the slot is the first valid time after it.
    let local = Berlin
        .from_local_datetime(&naive)
        .earliest()
        .or_else(|| Berlin.from_local_datetime(&(naive + Duration::hours(1))).earliest())?;
    Some(local.with_timezone(&Utc))
}

/// The most recent slot (weekday and hour in Europe/Berlin; every day for `Daily`) at or before `now`.
pub fn latest_slot(now: DateTime<Utc>, rhythm: Rhythm, weekday: u32, hour: u32) -> DateTime<Utc> {
    let mut date = now.with_timezone(&Berlin).date_naive();
    for _ in 0..9 {
        if rhythm == Rhythm::Daily || date.weekday().number_from_monday() == weekday {
            if let Some(slot) = slot_on(date, hour) {
                if slot <= now {
                    return slot;
                }
            }
        }
        date = date.pred_opt().unwrap_or(date);
    }
    now
}

/// The next slot after `now`.
pub fn next_slot(now: DateTime<Utc>, rhythm: Rhythm, weekday: u32, hour: u32) -> DateTime<Utc> {
    let mut date = now.with_timezone(&Berlin).date_naive();
    for _ in 0..9 {
        if rhythm == Rhythm::Daily || date.weekday().number_from_monday() == weekday {
            if let Some(slot) = slot_on(date, hour) {
                if slot > now {
                    return slot;
                }
            }
        }
        date = date.succ_opt().unwrap_or(date);
    }
    now
}

/// What the due check needs to know about a stored schedule.
#[derive(Debug, Clone)]
pub struct DueState {
    pub enabled: bool,
    pub rhythm: Rhythm,
    pub weekday: u32,
    pub hour: u32,
    pub updated_at: DateTime<Utc>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub last_status: Option<String>,
    pub last_trigger: Option<String>,
}

/// A run is due when the latest slot is newer than the last run and the last change of the schedule. A scheduled run that
/// failed is repeated hourly for [`RETRY_HOURS`] after its slot (e.g. the calendar server was unreachable).
pub fn is_due(state: &DueState, now: DateTime<Utc>) -> bool {
    if !state.enabled {
        return false;
    }
    let slot = latest_slot(now, state.rhythm, state.weekday, state.hour);
    let baseline = state.last_run_at.map_or(state.updated_at, |run| run.max(state.updated_at));
    if slot > baseline {
        return true;
    }
    let failed = state.last_status.as_deref() == Some("failed") && state.last_trigger.as_deref() == Some("schedule");
    match state.last_run_at {
        Some(run) if failed && run >= slot && run > state.updated_at => {
            now < slot + Duration::hours(RETRY_HOURS) && now - run >= Duration::minutes(50)
        }
        _ => false,
    }
}


// ----- Run -----

/// Result of one run, as stored (and, for a preview or a manual run, shown).
#[derive(Debug, Clone)]
pub struct Outcome {
    /// `ok`, `partial` (row errors, refused deletion) or `failed` (nothing imported).
    pub status: &'static str,
    pub counts: Value,
    pub errors: Vec<Value>,
    /// The import result with rows (`ImportResult`), plus `sample` and `sync`; `None` when the run failed.
    pub result: Option<Value>,
}

impl Outcome {
    fn failed(code: &str) -> Self {
        Self { status: "failed", counts: json!({}), errors: vec![json!({ "code": code })], result: None }
    }
}

/// A saved import as loaded for a run.
#[derive(Debug, Clone)]
pub struct Saved {
    pub id: Uuid,
    pub profile: String,
    pub mapping: HashMap<String, Option<String>>,
    pub options: HashMap<String, bool>,
    pub url: String,
    pub delete_missing: bool,
}

/// How a run is done.
#[derive(Debug, Clone, Copy)]
pub struct RunFlags {
    pub dry_run: bool,
    /// Delete the entries removed from the calendar (the saved setting or the choice of a manual run).
    pub delete_missing: bool,
    /// A manual run confirms a deletion above the limit; a scheduled run never does.
    pub confirm: bool,
    pub scheduled: bool,
}

fn map_of<T: serde::de::DeserializeOwned>(value: Value) -> HashMap<String, T> {
    serde_json::from_value(value).unwrap_or_default()
}

fn saved_of(row: &sqlx::postgres::PgRow) -> Saved {
    Saved {
        id: row.get("id"),
        profile: row.get("profile"),
        mapping: map_of(row.get::<Value, _>("mapping")),
        options: map_of(row.get::<Value, _>("options")),
        url: row.get("url"),
        delete_missing: row.get("delete_missing"),
    }
}

/// Loads the calendar and runs the saved import acting as `actor`.
pub async fn execute(db: &Db, config: &Config, runners: &ImportRunners, saved: &Saved, flags: RunFlags, actor: AuthedUser) -> Outcome {
    let profile_id = saved.profile.as_str();
    let Some(profile) = catalog().into_iter().find(|p| p.get("id").and_then(Value::as_str) == Some(profile_id)) else {
        return Outcome::failed("imports.unknownProfile");
    };
    let permission = import_lookups::profile_permission(profile_id);
    if permission.map(|p| !actor.permissions.contains_key(p)).unwrap_or(true) {
        return Outcome::failed("imports.schedule.permissionLost");
    }
    if profile.get("lockedInTestStage").and_then(Value::as_bool).unwrap_or(false) && config.stage == "test" {
        return Outcome::failed("imports.lockedInTestStage");
    }
    let Some(runner) = runners.get(profile_id) else {
        return Outcome::failed("imports.unknownProfile");
    };
    let Some(address) = server_key(config.secret_key.as_deref()).and_then(|key| decrypt_secret(&saved.url, &key)) else {
        return Outcome::failed("imports.schedule.addressUnreadable");
    };
    // Runs of one saved import never interleave (manual and scheduled runs, several instances): the lock lives as long as this transaction.
    let _lock = if flags.dry_run {
        None
    } else {
        let Ok(mut tx) = db.pool.begin().await else { return Outcome::failed("imports.schedule.failed") };
        match sqlx::query_scalar::<_, bool>("select pg_try_advisory_xact_lock(hashtextextended($1, 0))").bind(saved.id.to_string()).fetch_one(&mut *tx).await {
            Ok(true) => {}
            Ok(false) => return Outcome::failed("imports.schedule.running"),
            Err(_) => return Outcome::failed("imports.schedule.failed"),
        }
        Some(tx)
    };
    // Of a fetch error only the code and the host or status are kept: nothing of the path or query (the token).
    let fetched = match fetch_calendar(&address).await {
        Ok(f) => f,
        Err(e) => {
            let mut outcome = Outcome::failed(e.code);
            if let Some(params) = e.params.as_ref().and_then(Value::as_object) {
                let kept: serde_json::Map<String, Value> =
                    params.iter().filter(|(k, _)| matches!(k.as_str(), "host" | "status")).map(|(k, v)| (k.clone(), v.clone())).collect();
                if !kept.is_empty() {
                    outcome.errors[0]["params"] = Value::Object(kept);
                }
            }
            return outcome;
        }
    };
    let table = parse_ics(&fetched.text);
    let recurring = has_recurring_events(&fetched.text);
    let columns: Vec<(String, usize)> = saved
        .mapping
        .iter()
        .filter_map(|(key, column)| {
            let column = column.as_ref()?;
            Some((key.clone(), table.headers.iter().position(|h| h == column)?))
        })
        .collect();
    let rows: Vec<ImportRow> = table
        .rows
        .iter()
        .enumerate()
        .map(|(index, cells)| ImportRow {
            row: index as u32 + 2,
            values: columns.iter().map(|(key, i)| (key.clone(), cells.get(*i).cloned().unwrap_or_default())).collect(),
        })
        .collect();
    let sample: Vec<Value> = table
        .rows
        .iter()
        .take(3)
        .map(|cells| Value::Object(table.headers.iter().zip(cells).map(|(h, c)| (h.clone(), json!(c))).collect()))
        .collect();
    let uid_of = |row: &ImportRow| row.values.get("uid").map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
    let feed_uids: HashSet<String> = rows.iter().filter_map(uid_of).collect();
    let uid_by_row: HashMap<u32, String> = rows.iter().filter_map(|r| uid_of(r).map(|u| (r.row, u))).collect();
    let earliest = rows.iter().filter_map(|r| calendar_time(r.values.get("from")?)).min();

    let remembered = match import_lookups::active_remembered(&db.pool, "core.import_mapping").await {
        Ok(r) => r,
        Err(_) => return Outcome::failed("imports.schedule.failed"),
    };
    let input = ImportRunInput {
        dry_run: flags.dry_run,
        options: saved.options.clone(),
        mappings: HashMap::new(),
        demo_data: false,
        user: actor.clone(),
        source: ImportSource::core(),
        remembered: Some(remembered),
        events: EventContext::new(db.clone(), std::sync::Arc::new(config.clone())),
    };
    let mut result = match runner.run(&db.pool, rows, input.clone()).await {
        Ok(result) => result,
        Err((_, code)) => return Outcome::failed(code),
    };
    let mut errors = errors_of(&result.rows);
    let mut error_count = result.counts.get("error").copied().unwrap_or(0);
    let mut sync = json!({ "supported": runner.supports_sync(), "enabled": false, "refused": null, "candidates": [] });
    let mut deleted_uids: Vec<String> = Vec::new();

    if runner.supports_sync() {
        let imported: Vec<String> = result
            .rows
            .iter()
            .filter(|r| matches!(r.get("action").and_then(Value::as_str), Some("create" | "update" | "unchanged")))
            .filter_map(|r| uid_by_row.get(&(r.get("row").and_then(Value::as_u64).unwrap_or(0) as u32)).cloned())
            .collect();
        let changed: HashSet<String> = result
            .rows
            .iter()
            .filter(|r| matches!(r.get("action").and_then(Value::as_str), Some("create" | "update")))
            .filter_map(|r| uid_by_row.get(&(r.get("row").and_then(Value::as_u64).unwrap_or(0) as u32)).cloned())
            .collect();
        let sync_result: Result<(), &'static str> = async {
            let tracked_before = tracked_versions(&db.pool, saved.id).await.map_err(|_| "imports.schedule.failed")?;
            // Remember what this run delivered, also while deleting is off, so that switching it on later works.
            if !flags.dry_run && !imported.is_empty() {
                let entries = runner.sync_entries(&db.pool, imported).await.map_err(|(_, c)| c)?;
                track(&db.pool, saved.id, &entries, &changed).await.map_err(|_| "imports.schedule.failed")?;
            }
            if flags.delete_missing {
                sync["enabled"] = json!(true);
                let uids: Vec<String> = tracked_before.keys().cloned().collect();
                let claimed = claimed_by_others(&db.pool, saved, &uids).await.map_err(|_| "imports.schedule.failed")?;
                let existing = runner.sync_entries(&db.pool, uids).await.map_err(|(_, c)| c)?;
                let existing_uids: HashSet<&str> = existing.iter().map(|e| e.uid.as_str()).collect();
                if !flags.dry_run {
                    // Entries that no longer exist need no tracking.
                    let gone: Vec<String> = tracked_before.keys().filter(|u| !existing_uids.contains(u.as_str())).cloned().collect();
                    untrack(&db.pool, saved.id, &gone).await.map_err(|_| "imports.schedule.failed")?;
                }
                let tracked: Vec<SyncEntry> = existing
                    .into_iter()
                    .filter(|e| !claimed.contains(&e.uid) && tracked_before.get(&e.uid) == Some(&Some(e.version)))
                    .collect();
                let plan = plan_deletions(&tracked, &feed_uids, earliest, recurring, Utc::now(), flags.confirm);
                sync["candidates"] = json!(plan
                    .candidates
                    .iter()
                    .map(|e| json!({ "uid": e.uid, "label": e.label, "from": iso(e.from) }))
                    .collect::<Vec<_>>());
                if let Some(refusal) = &plan.refusal {
                    sync["refused"] = json!({ "code": refusal.code(), "params": refusal.params() });
                    errors.push(json!({ "code": refusal.code(), "params": refusal.params() }));
                    error_count += 1;
                }
                let doomed = plan.to_delete();
                if !doomed.is_empty() {
                    if !flags.dry_run {
                        let entries: Vec<(String, i32)> = doomed.iter().map(|e| (e.uid.clone(), e.version)).collect();
                        deleted_uids = runner.delete_entries(&db.pool, entries, input.clone()).await.map_err(|(_, c)| c)?;
                        untrack(&db.pool, saved.id, &deleted_uids).await.map_err(|_| "imports.schedule.failed")?;
                    }
                    let shown: Vec<&SyncEntry> =
                        doomed.iter().filter(|e| flags.dry_run || deleted_uids.contains(&e.uid)).collect();
                    for e in &shown {
                        result.rows.push(json!({ "row": 0, "action": "delete", "label": e.label, "messages": [] }));
                    }
                    result.counts.insert("delete".into(), shown.len() as i64);
                }
            }
            Ok(())
        }
        .await;
        if let Err(code) = sync_result {
            errors.push(json!({ "code": code }));
            error_count += 1;
        }
    }

    let mut json = result.to_json();
    let counts = json.get("counts").cloned().unwrap_or(json!({}));
    json["sync"] = sync;
    json["sample"] = json!(sample);
    json["eventCount"] = json!(table.rows.len());
    if !flags.dry_run {
        let listed: Vec<&String> = deleted_uids.iter().take(MAX_AUDITED_DELETIONS).collect();
        let _ = sqlx::query(
            r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
               values ($1, now(), $2, $3, 'imports.applied', $4)"#,
        )
        .bind(Uuid::now_v7())
        .bind(actor.id.to_string())
        .bind(actor.impersonator_id())
        .bind(json!({ "profile": profile_id, "source": { "module": "core" }, "scheduled": flags.scheduled, "savedImport": saved.id.to_string(), "counts": counts, "deleted": listed }))
        .execute(&db.pool)
        .await;
    }
    Outcome { status: status_of(error_count), counts, errors, result: Some(json) }
}

/// UID -> version the entry had right after the import (`None`: unknown, never deleted).
async fn tracked_versions(pool: &PgPool, id: Uuid) -> Result<HashMap<String, Option<i32>>, sqlx::Error> {
    let rows = sqlx::query("select uid, entry_version from core.saved_import_entry where saved_import_id = $1").bind(id).fetch_all(pool).await?;
    Ok(rows.into_iter().map(|r| (r.get::<String, _>("uid"), r.get::<Option<i32>, _>("entry_version"))).collect())
}

/// `refresh`: the run created or changed the entry, so its version is the new baseline. For an unchanged entry the version
/// is only recorded when missing: an edit of fields the import does not compare must keep the entry protected.
async fn track(pool: &PgPool, id: Uuid, entries: &[SyncEntry], refresh: &HashSet<String>) -> Result<(), sqlx::Error> {
    for e in entries {
        let update = if refresh.contains(&e.uid) { "entry_version = $3" } else { "entry_version = coalesce(core.saved_import_entry.entry_version, $3)" };
        sqlx::query(&format!(
            r#"insert into core.saved_import_entry (saved_import_id, uid, seen_at, entry_version) values ($1, $2, now(), $3)
               on conflict (saved_import_id, uid) do update set seen_at = now(), {update}"#,
        ))
        .bind(id)
        .bind(&e.uid)
        .bind(e.version)
        .execute(pool)
        .await?;
    }
    Ok(())
}

async fn untrack(pool: &PgPool, id: Uuid, uids: &[String]) -> Result<(), sqlx::Error> {
    if uids.is_empty() {
        return Ok(());
    }
    sqlx::query("delete from core.saved_import_entry where saved_import_id = $1 and uid = any($2)").bind(id).bind(uids).execute(pool).await?;
    Ok(())
}

/// UIDs that another saved import of the same profile has delivered too: their source is ambiguous, they are never deleted.
async fn claimed_by_others(pool: &PgPool, saved: &Saved, uids: &[String]) -> Result<HashSet<String>, sqlx::Error> {
    let rows = sqlx::query(
        r#"select e.uid from core.saved_import_entry e join core.saved_import s on s.id = e.saved_import_id
           where s.profile = $1 and s.id <> $2 and e.uid = any($3)"#,
    )
    .bind(&saved.profile)
    .bind(saved.id)
    .bind(uids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| r.get("uid")).collect())
}

async fn store_outcome(pool: &PgPool, id: Uuid, trigger: &str, outcome: &Outcome) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"update core.saved_import
           set last_run_at = now(), last_trigger = $2, last_status = $3, last_counts = $4, last_errors = $5
           where id = $1"#,
    )
    .bind(id)
    .bind(trigger)
    .bind(outcome.status)
    .bind(&outcome.counts)
    .bind(Value::Array(outcome.errors.clone()))
    .execute(pool)
    .await?;
    Ok(())
}

/// The job body: every due schedule, one after the other; a saved import that fails does not stop the others.
pub async fn run_due(db: &Db, config: &Config) -> anyhow::Result<String> {
    let Some(runners) = RUNNERS.get() else {
        return Ok("import schedules: no runners registered".into());
    };
    let rows = sqlx::query(
        r#"select id, profile, mapping, options, url, delete_missing, schedule_enabled, rhythm, weekday, hour, configured_by,
                  updated_at, last_run_at, last_status, last_trigger
           from core.saved_import where schedule_enabled"#,
    )
    .fetch_all(&db.pool)
    .await?;
    let now = Utc::now();
    let (mut ran, mut failed) = (0, 0);
    for row in rows {
        let saved = saved_of(&row);
        let state = DueState {
            enabled: true,
            rhythm: Rhythm::parse(&row.get::<String, _>("rhythm")).unwrap_or(Rhythm::Weekly),
            weekday: row.get::<i16, _>("weekday") as u32,
            hour: row.get::<i16, _>("hour") as u32,
            updated_at: row.get("updated_at"),
            last_run_at: row.get("last_run_at"),
            last_status: row.get("last_status"),
            last_trigger: row.get("last_trigger"),
        };
        if !is_due(&state, now) {
            continue;
        }
        let Some(_guard) = RunGuard::acquire(&saved.id.to_string()) else { continue };
        let configured_by: String = row.get("configured_by");
        let flags = RunFlags { dry_run: false, delete_missing: saved.delete_missing, confirm: false, scheduled: true };
        let outcome = match load_actor(&db.pool, &configured_by).await {
            Some(actor) => execute(db, config, runners, &saved, flags, actor).await,
            None => Outcome::failed("imports.schedule.permissionLost"),
        };
        if let Err(e) = store_outcome(&db.pool, saved.id, "schedule", &outcome).await {
            tracing::error!(saved_import = %saved.id, error = %e, "could not store the result of a scheduled import");
        }
        ran += 1;
        if outcome.status == "failed" {
            failed += 1;
        }
        tracing::info!(saved_import = %saved.id, profile = %saved.profile, status = outcome.status, counts = %outcome.counts, "scheduled import");
    }
    Ok(format!("import schedules: {ran} run, {failed} failed"))
}

fn limit_text(text: &str) -> String {
    text.chars().take(200).collect()
}

/// Row errors of a run result (code, row, label); no free text of the calendar beyond the label, capped.
pub fn errors_of(rows: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for row in rows.iter().filter(|r| r.get("action").and_then(Value::as_str) == Some("error")) {
        let label = limit_text(row.get("label").and_then(Value::as_str).unwrap_or(""));
        let number = row.get("row").cloned().unwrap_or(Value::Null);
        let messages = row.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
        for message in messages.iter().take(1) {
            let code = message.get("code").and_then(Value::as_str).unwrap_or("imports.schedule.failed");
            let mut entry = json!({ "code": code, "row": number, "label": label });
            if let Some(params) = message.get("params").and_then(Value::as_object) {
                let short: serde_json::Map<String, Value> = params
                    .iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), json!(limit_text(s)))))
                    .collect();
                if !short.is_empty() {
                    entry["params"] = Value::Object(short);
                }
            }
            out.push(entry);
        }
        if out.len() >= MAX_ERRORS {
            out.truncate(MAX_ERRORS);
            break;
        }
    }
    out
}

pub fn status_of(error_count: i64) -> &'static str {
    if error_count > 0 {
        "partial"
    } else {
        "ok"
    }
}

fn running() -> &'static Mutex<HashSet<String>> {
    static RUNNING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    RUNNING.get_or_init(Default::default)
}

struct RunGuard(String);

impl RunGuard {
    fn acquire(profile: &str) -> Option<Self> {
        let mut set = running().lock().ok()?;
        set.insert(profile.to_string()).then(|| Self(profile.to_string()))
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = running().lock() {
            set.remove(&self.0);
        }
    }
}

/// The user a run acts as: loaded from the database; `None` when the account is gone or inactive.
async fn load_actor(pool: &PgPool, user_id: &str) -> Option<AuthedUser> {
    let id = Uuid::parse_str(user_id).ok()?;
    let row = sqlx::query(
        r#"select username, display_name, person_id, language, email, receive_digest, hidden_tasks
           from core."user" where id = $1 and active = true"#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .ok()??;
    let permissions = load_held_permissions(pool, id).await.ok()?;
    Some(AuthedUser {
        id,
        username: row.get("username"),
        display_name: row.get("display_name"),
        person_id: row.get("person_id"),
        language: row.get("language"),
        email: row.get("email"),
        receive_digest: row.get("receive_digest"),
        hidden_tasks: row.get("hidden_tasks"),
        permissions,
        elevated_until: None,
        session_persistent: false,
        mfa_enrolled: false,
        password_hash_present: false,
        oidc_subject: None,
        locked_permissions: HashMap::new(),
        session_id: None,
        idle_minutes: None,
        impersonator: None,
        via_token: false,
    })
}


// ----- Routes -----

#[derive(Clone)]
struct State_ {
    auth: AuthState,
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/imports/saved", get(list).post(create))
        .route("/api/core/imports/saved/{id}", axum::routing::put(update).delete(remove))
        .route("/api/core/imports/saved/{id}/preview", post(preview))
        .route("/api/core/imports/saved/{id}/run", post(run_now))
        .with_state(State_ { auth })
}

fn unknown() -> ForgaError {
    ForgaError::new(StatusCode::NOT_FOUND, "imports.unknownProfile")
}

/// The profile (calendar capable) and the permission; the right must be held without a pending step-up.
fn check_profile(user: &AuthedUser, profile_id: &str) -> ApiResult<Value> {
    let profile = calendar_profiles()
        .into_iter()
        .find(|p| p.get("id").and_then(Value::as_str) == Some(profile_id))
        .ok_or_else(unknown)?;
    let permission = import_lookups::profile_permission(profile_id).ok_or_else(unknown)?;
    if !import_lookups::holds(user, permission) {
        return Err(unknown());
    }
    if !user.permissions.contains_key(permission) {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired"));
    }
    Ok(profile)
}

fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

const SELECT: &str = r#"select s.id, s.name, s.profile, s.mapping, s.options, s.url, s.display, s.delete_missing, s.schedule_enabled,
       s.rhythm, s.weekday, s.hour, s.created_at, s.updated_at, s.last_run_at, s.last_trigger, s.last_status, s.last_counts,
       s.last_errors, u.display_name as configured_by,
       (select count(*) from core.saved_import_entry e where e.saved_import_id = s.id) as tracked
       from core.saved_import s left join core."user" u on u.id::text = s.configured_by"#;

fn supports_sync(profile: &str) -> bool {
    RUNNERS.get().and_then(|r| r.get(profile)).map(|r| r.supports_sync()).unwrap_or(false)
}

fn item(row: &sqlx::postgres::PgRow, test_stage: bool) -> Value {
    let id: String = row.get("profile");
    let profile = catalog().into_iter().find(|p| p.get("id").and_then(Value::as_str) == Some(id.as_str()));
    let locked = profile.as_ref().and_then(|p| p.get("lockedInTestStage").and_then(Value::as_bool)).unwrap_or(false) && test_stage;
    let rhythm = Rhythm::parse(&row.get::<String, _>("rhythm")).unwrap_or(Rhythm::Weekly);
    let (weekday, hour) = (row.get::<i16, _>("weekday") as u32, row.get::<i16, _>("hour") as u32);
    let enabled: bool = row.get("schedule_enabled");
    let mut out = json!({
        "id": row.get::<Uuid, _>("id").to_string(),
        "name": row.get::<String, _>("name"),
        "profile": id,
        "profileName": profile.as_ref().and_then(|p| p.get("name").cloned()).unwrap_or(Value::Null),
        "lockedInTestStage": locked,
        "supportsDeletion": supports_sync(&row.get::<String, _>("profile")),
        "mapping": row.get::<Value, _>("mapping"),
        "options": row.get::<Value, _>("options"),
        "deleteMissing": row.get::<bool, _>("delete_missing"),
        // Scheme and host only: the full address may contain a secret token.
        "display": row.get::<String, _>("display"),
        "configuredBy": row.get::<Option<String>, _>("configured_by"),
        "createdAt": iso(row.get("created_at")),
        "updatedAt": iso(row.get("updated_at")),
        "trackedEntries": row.get::<i64, _>("tracked"),
        "schedule": { "enabled": enabled, "rhythm": rhythm.as_str(), "weekday": weekday, "hour": hour,
                      "nextRunAt": enabled.then(|| iso(next_slot(Utc::now(), rhythm, weekday, hour))) },
        "lastRun": null,
    });
    if let Some(at) = row.get::<Option<DateTime<Utc>>, _>("last_run_at") {
        out["lastRun"] = json!({
            "at": iso(at),
            "trigger": row.get::<Option<String>, _>("last_trigger"),
            "status": row.get::<Option<String>, _>("last_status"),
            "counts": row.get::<Option<Value>, _>("last_counts").unwrap_or(json!({})),
            "errors": row.get::<Value, _>("last_errors"),
        });
    }
    out
}

async fn load_item(pool: &PgPool, id: Uuid, test_stage: bool) -> ApiResult<Value> {
    let row = sqlx::query(&format!("{SELECT} where s.id = $1")).bind(id).fetch_optional(pool).await?;
    row.map(|r| item(&r, test_stage)).ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "imports.saved.notFound"))
}

/// A saved import the user may manage (its profile right is held), or 404.
async fn load_owned(state: &State_, user: &AuthedUser, id: Uuid) -> ApiResult<(sqlx::postgres::PgRow, Value)> {
    let row = sqlx::query(&format!("{SELECT} where s.id = $1"))
        .bind(id)
        .fetch_optional(&state.auth.db.pool)
        .await?
        .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "imports.saved.notFound"))?;
    let profile = check_profile(user, &row.get::<String, _>("profile")).map_err(|e| if e.status == StatusCode::NOT_FOUND { ForgaError::new(StatusCode::NOT_FOUND, "imports.saved.notFound") } else { e })?;
    Ok((row, profile))
}

async fn list(State(state): State<State_>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = guard::require_user(&state.auth, &jar, &headers).await?;
    let test_stage = state.auth.config.stage == "test";
    let held: Vec<Value> = calendar_profiles()
        .into_iter()
        .filter(|p| {
            let id = p.get("id").and_then(Value::as_str).unwrap_or("");
            import_lookups::profile_permission(id).map(|perm| import_lookups::holds(&user, perm)).unwrap_or(false)
        })
        .collect();
    if held.is_empty() {
        return Err(unknown());
    }
    let ids: Vec<String> = held.iter().filter_map(|p| p.get("id").and_then(Value::as_str).map(str::to_string)).collect();
    let rows = sqlx::query(&format!("{SELECT} where s.profile = any($1) order by lower(s.name)")).bind(&ids).fetch_all(&state.auth.db.pool).await?;
    let profiles: Vec<Value> = held
        .iter()
        .map(|p| {
            let id = p.get("id").and_then(Value::as_str).unwrap_or("");
            json!({ "profile": id, "defaultMapping": calendar_mapping(p), "supportsDeletion": supports_sync(id) })
        })
        .collect();
    Ok(Json(json!({
        "canStore": server_key(state.auth.config.secret_key.as_deref()).is_some(),
        "calendarColumns": ICS_HEADERS,
        "profiles": profiles,
        "items": rows.iter().map(|r| item(r, test_stage)).collect::<Vec<_>>(),
    })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleBody {
    enabled: bool,
    rhythm: String,
    weekday: i16,
    hour: i16,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedBody {
    name: String,
    /// Only when creating.
    profile: Option<String>,
    mapping: HashMap<String, Option<String>>,
    #[serde(default)]
    options: HashMap<String, bool>,
    /// A new address; without one the stored address stays (required when creating, unless `remembered_address`).
    url: Option<String>,
    /// Take the address the user remembered for the table import.
    #[serde(default)]
    remembered_address: bool,
    #[serde(default)]
    delete_missing: bool,
    schedule: Option<ScheduleBody>,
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

/// The mapping (only fields of the profile, only calendar columns, required fields mapped) and the options (only known).
fn clean_definition(profile: &Value, body: &SavedBody) -> ApiResult<(HashMap<String, Option<String>>, HashMap<String, bool>)> {
    let fields = profile.get("fields").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut mapping = HashMap::new();
    for field in &fields {
        let key = field.get("key").and_then(Value::as_str).unwrap_or("");
        let column = body.mapping.get(key).cloned().flatten().filter(|c| !c.is_empty());
        if let Some(column) = &column {
            if !ICS_HEADERS.contains(&column.as_str()) {
                return Err(ForgaError::bad_request("imports.unknownColumn"));
            }
        } else if field.get("required").and_then(Value::as_bool).unwrap_or(false) {
            return Err(ForgaError::bad_request("imports.requiredFieldUnmapped"));
        }
        mapping.insert(key.to_string(), column);
    }
    let known: HashSet<&str> = profile.get("options").and_then(Value::as_array).into_iter().flatten().filter_map(|o| o.get("key").and_then(Value::as_str)).collect();
    let options = body.options.iter().filter(|(k, _)| known.contains(k.as_str())).map(|(k, v)| (k.clone(), *v)).collect();
    Ok((mapping, options))
}

fn clean_schedule(body: &SavedBody) -> ApiResult<(bool, Rhythm, i16, i16)> {
    let Some(s) = &body.schedule else { return Ok((false, Rhythm::Weekly, 1, 6)) };
    let rhythm = Rhythm::parse(&s.rhythm).ok_or_else(|| ForgaError::bad_request("imports.schedule.invalid"))?;
    if !(1..=7).contains(&s.weekday) || !(0..=23).contains(&s.hour) {
        return Err(ForgaError::bad_request("imports.schedule.invalid"));
    }
    Ok((s.enabled, rhythm, s.weekday, s.hour))
}

fn clean_name(body: &SavedBody) -> ApiResult<String> {
    let name = body.name.trim().to_string();
    if name.is_empty() || name.chars().count() > 120 {
        return Err(ForgaError::bad_request("imports.saved.invalidName"));
    }
    Ok(name)
}

/// New address (encrypted, display) from the body, from the remembered address of the user, or `None` to keep the stored one.
async fn address_of(state: &State_, user: &AuthedUser, body: &SavedBody) -> ApiResult<Option<(String, String)>> {
    let key = || server_key(state.auth.config.secret_key.as_deref()).ok_or_else(|| ForgaError::bad_request("imports.schedule.cannotStore"));
    if let Some(address) = body.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        let display = display_url(address).map_err(|e| ForgaError::bad_request(e.code))?;
        calendar_url(address).map_err(|e| ForgaError::bad_request(e.code))?;
        let encrypted = encrypt_secret(address, &key()?).ok_or_else(|| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?;
        return Ok(Some((encrypted, display)));
    }
    if body.remembered_address {
        key()?;
        let row = sqlx::query("select url, display from core.import_url where user_id = $1")
            .bind(user.id.to_string())
            .fetch_optional(&state.auth.db.pool)
            .await?
            .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "imports.urlNotRemembered"))?;
        return Ok(Some((row.get("url"), row.get("display"))));
    }
    Ok(None)
}

async fn name_taken(pool: &PgPool, name: &str, except: Option<Uuid>) -> ApiResult<bool> {
    Ok(sqlx::query_scalar::<_, bool>("select exists (select 1 from core.saved_import where lower(name) = lower($1) and ($2::uuid is null or id <> $2))")
        .bind(name)
        .bind(except)
        .fetch_one(pool)
        .await?)
}

fn check_deletion_allowed(profile: &str, delete_missing: bool) -> ApiResult<()> {
    if delete_missing && !supports_sync(profile) {
        return Err(ForgaError::bad_request("imports.saved.deletionUnsupported"));
    }
    Ok(())
}

async fn create(State(state): State<State_>, jar: CookieJar, headers: HeaderMap, Json(body): Json<SavedBody>) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = guard::require_user(&state.auth, &jar, &headers).await?;
    guard::require_csrf_for(&user, &headers)?;
    let profile_id = body.profile.clone().ok_or_else(unknown)?;
    let profile = check_profile(&user, &profile_id)?;
    let name = clean_name(&body)?;
    let (mapping, options) = clean_definition(&profile, &body)?;
    let (enabled, rhythm, weekday, hour) = clean_schedule(&body)?;
    check_deletion_allowed(&profile_id, body.delete_missing)?;
    let (encrypted, display) = address_of(&state, &user, &body).await?.ok_or_else(|| ForgaError::bad_request("imports.schedule.addressRequired"))?;
    let pool = &state.auth.db.pool;
    if name_taken(pool, &name, None).await? {
        return Err(ForgaError::new(StatusCode::CONFLICT, "imports.saved.nameTaken"));
    }
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into core.saved_import (id, name, profile, mapping, options, url, display, delete_missing, schedule_enabled,
                                          rhythm, weekday, hour, configured_by, created_at, updated_at)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, now(), now())"#,
    )
    .bind(id)
    .bind(&name)
    .bind(&profile_id)
    .bind(json!(mapping))
    .bind(json!(options))
    .bind(encrypted)
    .bind(display)
    .bind(body.delete_missing)
    .bind(enabled)
    .bind(rhythm.as_str())
    .bind(weekday)
    .bind(hour)
    .bind(user.id.to_string())
    .execute(pool)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => ForgaError::new(StatusCode::CONFLICT, "imports.saved.nameTaken"),
        _ => ForgaError::from(e),
    })?;
    audit(
        pool,
        &user,
        "imports.saved-import-created",
        json!({ "id": id.to_string(), "name": name, "profile": profile_id, "deleteMissing": body.delete_missing, "scheduleEnabled": enabled, "rhythm": rhythm.as_str(), "weekday": weekday, "hour": hour }),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(load_item(pool, id, state.auth.config.stage == "test").await?)))
}

async fn update(
    State(state): State<State_>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<SavedBody>,
) -> ApiResult<Json<Value>> {
    let user = guard::require_user(&state.auth, &jar, &headers).await?;
    guard::require_csrf_for(&user, &headers)?;
    let (row, profile) = load_owned(&state, &user, id).await?;
    let _guard = RunGuard::acquire(&id.to_string()).ok_or_else(|| ForgaError::new(StatusCode::CONFLICT, "imports.schedule.running"))?;
    let profile_id: String = row.get("profile");
    let name = clean_name(&body)?;
    let (mapping, options) = clean_definition(&profile, &body)?;
    let (enabled, rhythm, weekday, hour) = clean_schedule(&body)?;
    check_deletion_allowed(&profile_id, body.delete_missing)?;
    let address = address_of(&state, &user, &body).await?;
    let pool = &state.auth.db.pool;
    if name_taken(pool, &name, Some(id)).await? {
        return Err(ForgaError::new(StatusCode::CONFLICT, "imports.saved.nameTaken"));
    }
    // A changed mapping or address means another calendar view: what was delivered before no longer says what is gone now.
    let reset = address.is_some() || row.get::<Value, _>("mapping") != json!(mapping);
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"update core.saved_import set name = $2, mapping = $3, options = $4, delete_missing = $5, schedule_enabled = $6,
               rhythm = $7, weekday = $8, hour = $9, configured_by = $10, updated_at = now() where id = $1"#,
    )
    .bind(id)
    .bind(&name)
    .bind(json!(mapping))
    .bind(json!(options))
    .bind(body.delete_missing)
    .bind(enabled)
    .bind(rhythm.as_str())
    .bind(weekday)
    .bind(hour)
    .bind(user.id.to_string())
    .execute(&mut *tx)
    .await?;
    let changed = address.is_some();
    if let Some((encrypted, display)) = address {
        sqlx::query("update core.saved_import set url = $2, display = $3 where id = $1").bind(id).bind(encrypted).bind(display).execute(&mut *tx).await?;
    }
    if reset {
        sqlx::query("delete from core.saved_import_entry where saved_import_id = $1").bind(id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    audit(
        pool,
        &user,
        "imports.saved-import-updated",
        json!({ "id": id.to_string(), "name": name, "profile": profile_id, "deleteMissing": body.delete_missing, "scheduleEnabled": enabled, "rhythm": rhythm.as_str(), "weekday": weekday, "hour": hour, "addressChanged": changed, "mappingChanged": reset }),
    )
    .await?;
    Ok(Json(load_item(pool, id, state.auth.config.stage == "test").await?))
}

async fn remove(State(state): State<State_>, jar: CookieJar, headers: HeaderMap, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    let user = guard::require_user(&state.auth, &jar, &headers).await?;
    guard::require_csrf_for(&user, &headers)?;
    let (row, _) = load_owned(&state, &user, id).await?;
    let _guard = RunGuard::acquire(&id.to_string()).ok_or_else(|| ForgaError::new(StatusCode::CONFLICT, "imports.schedule.running"))?;
    sqlx::query("delete from core.saved_import where id = $1").bind(id).execute(&state.auth.db.pool).await?;
    audit(&state.auth.db.pool, &user, "imports.saved-import-removed", json!({ "id": id.to_string(), "name": row.get::<String, _>("name"), "profile": row.get::<String, _>("profile") })).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunBody {
    /// Delete removed entries in this run, whatever the saved setting says.
    delete_missing: Option<bool>,
    /// Confirm a deletion above the limit (only after the preview showed it).
    #[serde(default)]
    confirm_deletions: bool,
}

async fn preview(
    State(state): State<State_>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    body: Option<Json<RunBody>>,
) -> ApiResult<Json<Value>> {
    let user = guard::require_user(&state.auth, &jar, &headers).await?;
    guard::require_csrf_for(&user, &headers)?;
    let (row, _) = load_owned(&state, &user, id).await?;
    let outcome = run_manual(&state, &user, &row, body.map(|b| b.0).unwrap_or_default(), true).await?;
    outcome.result.clone().map(Json).ok_or_else(|| failure(&outcome))
}

fn failure(outcome: &Outcome) -> ForgaError {
    let first = outcome.errors.first();
    let code = first.and_then(|e| e.get("code")).and_then(Value::as_str).unwrap_or("imports.schedule.failed").to_string();
    let error = ForgaError::bad_request(&code);
    match first.and_then(|e| e.get("params")) {
        Some(params) => error.with_params(params.clone()),
        None => error,
    }
}

async fn run_manual(state: &State_, user: &AuthedUser, row: &sqlx::postgres::PgRow, body: RunBody, dry_run: bool) -> ApiResult<Outcome> {
    let saved = saved_of(row);
    let runners = RUNNERS.get().ok_or_else(unknown)?;
    let delete_missing = body.delete_missing.unwrap_or(saved.delete_missing);
    check_deletion_allowed(&saved.profile, delete_missing)?;
    let _guard = RunGuard::acquire(&saved.id.to_string()).ok_or_else(|| ForgaError::new(StatusCode::CONFLICT, "imports.schedule.running"))?;
    let flags = RunFlags { dry_run, delete_missing, confirm: body.confirm_deletions, scheduled: false };
    let outcome = execute(&state.auth.db, &state.auth.config, runners, &saved, flags, user.clone()).await;
    if !dry_run {
        if let Err(e) = store_outcome(&state.auth.db.pool, saved.id, "manual", &outcome).await {
            tracing::error!(saved_import = %saved.id, error = %e, "could not store the result of a manual import run");
        }
    }
    Ok(outcome)
}

async fn run_now(
    State(state): State<State_>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    body: Option<Json<RunBody>>,
) -> ApiResult<Json<Value>> {
    let user = guard::require_user(&state.auth, &jar, &headers).await?;
    guard::require_csrf_for(&user, &headers)?;
    let (row, _) = load_owned(&state, &user, id).await?;
    run_manual(&state, &user, &row, body.map(|b| b.0).unwrap_or_default(), false).await?;
    Ok(Json(load_item(&state.auth.db.pool, id, state.auth.config.stage == "test").await?))
}


#[cfg(test)]
mod tests {
    use super::*;

    fn at(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
    }

    fn state(updated: DateTime<Utc>, last: Option<DateTime<Utc>>) -> DueState {
        DueState { enabled: true, rhythm: Rhythm::Weekly, weekday: 1, hour: 6, updated_at: updated, last_run_at: last, last_status: None, last_trigger: None }
    }

    #[test]
    fn duty_officer_roster_is_calendar_capable_and_others_are_not() {
        let ids: Vec<String> = calendar_profiles().iter().filter_map(|p| p["id"].as_str().map(str::to_string)).collect();
        assert_eq!(ids, vec!["duty-officer.roster".to_string()]);
        let profile = &calendar_profiles()[0];
        let mapping = calendar_mapping(profile).unwrap();
        assert_eq!(mapping["uid"].as_deref(), Some("UID"));
        assert_eq!(mapping["title"].as_deref(), Some("SUMMARY"));
    }

    #[test]
    fn latest_slot_weekly_is_the_last_monday_at_the_hour_in_berlin() {
        // Wednesday 2026-12-09 12:00 UTC; Monday 2026-12-07 06:00 Berlin = 05:00 UTC.
        assert_eq!(latest_slot(at(2026, 12, 9, 12, 0), Rhythm::Weekly, 1, 6), at(2026, 12, 7, 5, 0));
        // Monday before the hour: the week before.
        assert_eq!(latest_slot(at(2026, 12, 7, 4, 0), Rhythm::Weekly, 1, 6), at(2026, 11, 30, 5, 0));
        // Exactly at the slot.
        assert_eq!(latest_slot(at(2026, 12, 7, 5, 0), Rhythm::Weekly, 1, 6), at(2026, 12, 7, 5, 0));
    }

    #[test]
    fn daily_slots_follow_summer_time() {
        assert_eq!(latest_slot(at(2027, 7, 1, 12, 0), Rhythm::Daily, 1, 6), at(2027, 7, 1, 4, 0));
        assert_eq!(next_slot(at(2027, 7, 1, 12, 0), Rhythm::Daily, 1, 6), at(2027, 7, 2, 4, 0));
    }

    #[test]
    fn the_hour_skipped_by_the_switch_to_summer_time_runs_an_hour_later() {
        // 2027-03-28 02:00 Berlin does not exist; 03:00 CEST = 01:00 UTC.
        assert_eq!(latest_slot(at(2027, 3, 28, 6, 0), Rhythm::Daily, 1, 2), at(2027, 3, 28, 1, 0));
    }

    #[test]
    fn the_repeated_hour_in_autumn_gives_one_slot() {
        // 2027-10-31 02:00 Berlin occurs twice; the first (CEST, 00:00 UTC) counts.
        assert_eq!(latest_slot(at(2027, 10, 31, 6, 0), Rhythm::Daily, 1, 2), at(2027, 10, 31, 0, 0));
        let ran = state(at(2027, 10, 1, 0, 0), Some(at(2027, 10, 31, 0, 5)));
        let mut daily = ran.clone();
        daily.rhythm = Rhythm::Daily;
        daily.hour = 2;
        assert!(!is_due(&daily, at(2027, 10, 31, 1, 30)));
    }

    #[test]
    fn due_only_for_a_slot_after_the_last_run_and_the_last_change() {
        let monday_slot = at(2026, 12, 7, 5, 0);
        // Never ran, changed before the slot: due after the slot.
        assert!(is_due(&state(at(2026, 12, 1, 0, 0), None), monday_slot + Duration::minutes(1)));
        // Changed after the slot: the slot is not made up for.
        assert!(!is_due(&state(at(2026, 12, 8, 9, 0), None), at(2026, 12, 9, 12, 0)));
        // Ran after the slot: not due until the next one.
        assert!(!is_due(&state(at(2026, 12, 1, 0, 0), Some(monday_slot + Duration::minutes(2))), at(2026, 12, 9, 12, 0)));
        assert!(is_due(&state(at(2026, 12, 1, 0, 0), Some(monday_slot + Duration::minutes(2))), at(2026, 12, 14, 6, 0)));
        // Disabled.
        let mut off = state(at(2026, 12, 1, 0, 0), None);
        off.enabled = false;
        assert!(!is_due(&off, at(2026, 12, 9, 12, 0)));
    }

    #[test]
    fn a_failed_scheduled_run_is_repeated_hourly_for_six_hours() {
        let slot = at(2026, 12, 7, 5, 0);
        let mut failed = state(at(2026, 12, 1, 0, 0), Some(slot + Duration::minutes(1)));
        failed.last_status = Some("failed".into());
        failed.last_trigger = Some("schedule".into());
        assert!(!is_due(&failed, slot + Duration::minutes(30)));
        assert!(is_due(&failed, slot + Duration::hours(1) + Duration::minutes(2)));
        assert!(!is_due(&failed, slot + Duration::hours(7)));
        // A manual failure is not retried.
        failed.last_trigger = Some("manual".into());
        assert!(!is_due(&failed, slot + Duration::hours(2)));
    }

    #[test]
    fn row_errors_are_capped_and_carry_only_code_row_label_and_short_params() {
        let rows: Vec<Value> = (0..80)
            .map(|i| json!({ "row": i + 2, "action": "error", "label": "x".repeat(300), "messages": [{ "code": "duty-officer.unknownPerson", "params": { "title": "y".repeat(300) } }] }))
            .chain([json!({ "row": 1, "action": "create", "label": "ok", "messages": [] })])
            .collect();
        let errors = errors_of(&rows);
        assert_eq!(errors.len(), MAX_ERRORS);
        assert_eq!(errors[0]["code"], "duty-officer.unknownPerson");
        assert_eq!(errors[0]["label"].as_str().unwrap().chars().count(), 200);
        assert_eq!(errors[0]["params"]["title"].as_str().unwrap().chars().count(), 200);
        assert_eq!(status_of(3), "partial");
        assert_eq!(status_of(0), "ok");
    }

    fn entry(uid: &str, from: DateTime<Utc>) -> SyncEntry {
        SyncEntry { uid: uid.into(), from, label: uid.into(), version: 1 }
    }

    fn uids(list: &[&str]) -> HashSet<String> {
        list.iter().map(|u| u.to_string()).collect()
    }

    const NOW: fn() -> DateTime<Utc> = || Utc.with_ymd_and_hms(2026, 12, 9, 12, 0, 0).unwrap();

    fn future(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2027, 1, day, 6, 0, 0).unwrap()
    }

    fn tracked(n: u32) -> Vec<SyncEntry> {
        (1..=n).map(|i| entry(&format!("e{i}"), future(i))).collect()
    }

    fn all_but(n: u32, missing: &[u32]) -> HashSet<String> {
        (1..=n).filter(|i| !missing.contains(i)).map(|i| format!("e{i}")).collect()
    }

    #[test]
    fn deletes_what_the_tracked_entries_lack_in_the_feed() {
        let plan = plan_deletions(&tracked(20), &all_but(20, &[3]), Some(future(1)), false, NOW(), false);
        assert_eq!(plan.refusal, None);
        assert_eq!(plan.to_delete().iter().map(|e| e.uid.as_str()).collect::<Vec<_>>(), vec!["e3"]);
    }

    #[test]
    fn an_empty_or_unreadable_feed_never_deletes_not_even_with_confirmation() {
        for confirmed in [false, true] {
            let plan = plan_deletions(&tracked(20), &HashSet::new(), None, false, NOW(), confirmed);
            assert_eq!(plan.refusal, Some(Refusal::EmptyFeed));
            assert!(plan.to_delete().is_empty());
            // Events without a readable begin: no window.
            let plan = plan_deletions(&tracked(20), &uids(&["e1"]), None, false, NOW(), confirmed);
            assert_eq!(plan.refusal, Some(Refusal::EmptyFeed));
        }
    }

    #[test]
    fn recurring_events_in_the_feed_stop_the_deletion() {
        let plan = plan_deletions(&tracked(20), &all_but(20, &[3]), Some(future(1)), true, NOW(), true);
        assert_eq!(plan.refusal, Some(Refusal::RecurringEvents));
        assert!(plan.to_delete().is_empty());
        assert!(has_recurring_events("BEGIN:VEVENT\r\nRRULE:FREQ=WEEKLY\r\nEND:VEVENT"));
        assert!(has_recurring_events("RECURRENCE-ID:20270101T060000Z"));
        assert!(!has_recurring_events("BEGIN:VEVENT\r\nSUMMARY:Probe RRULE\r\nEND:VEVENT"));
    }

    #[test]
    fn entries_before_the_earliest_event_of_the_feed_and_past_entries_stay() {
        let mut list = tracked(20);
        list.push(entry("old", Utc.with_ymd_and_hms(2026, 6, 1, 6, 0, 0).unwrap()));
        list.push(entry("before-feed", future(1) - Duration::days(30)));
        // The feed starts on 2027-01-05: e1..e4 are before it and are kept although missing.
        let feed: HashSet<String> = (5..=20).map(|i| format!("e{i}")).collect();
        let plan = plan_deletions(&list, &feed, Some(future(5)), false, NOW(), false);
        assert_eq!(plan.refusal, None);
        assert!(plan.candidates.is_empty());
        // A feed that starts long ago does not make past entries deletable.
        let plan = plan_deletions(&list, &feed, Some(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()), false, NOW(), false);
        assert!(plan.candidates.iter().all(|e| e.uid != "old" && e.uid != "before-feed"));
    }

    #[test]
    fn a_feed_that_drops_too_many_is_refused_unless_a_person_confirms() {
        // 20 tracked: limit max(5, 25 % = 5) = 5; six missing is too many.
        let feed = all_but(20, &[1, 2, 3, 4, 5, 6]);
        let plan = plan_deletions(&tracked(20), &feed, Some(future(7)), false, NOW(), false);
        // e1..e6 begin before the earliest feed event (2027-01-07), so nothing is a candidate.
        assert!(plan.candidates.is_empty());
        let plan = plan_deletions(&tracked(20), &feed, Some(future(1)), false, NOW(), false);
        assert_eq!(plan.refusal, Some(Refusal::TooMany { count: 6, limit: 5 }));
        assert!(plan.to_delete().is_empty());
        assert_eq!(plan.candidates.len(), 6);
        let plan = plan_deletions(&tracked(20), &feed, Some(future(1)), false, NOW(), true);
        assert_eq!(plan.refusal, None);
        assert_eq!(plan.to_delete().len(), 6);
    }

    #[test]
    fn a_small_roster_is_never_deleted_completely_without_confirmation() {
        // 8 entries: limit min(max(5, 2), 7) = 5; a feed with a single survivor would delete 7.
        let plan = plan_deletions(&tracked(8), &all_but(8, &[1, 2, 3, 4, 5, 6, 7]), Some(future(1)), false, NOW(), false);
        assert_eq!(plan.refusal, Some(Refusal::TooMany { count: 7, limit: 5 }));
        // Two entries: at most one.
        let plan = plan_deletions(&tracked(2), &uids(&["x"]), Some(future(1)), false, NOW(), false);
        assert_eq!(plan.refusal, Some(Refusal::TooMany { count: 2, limit: 1 }));
        // A single entry may go.
        let plan = plan_deletions(&tracked(1), &uids(&["x"]), Some(future(1)), false, NOW(), false);
        assert_eq!(plan.refusal, None);
        assert_eq!(plan.to_delete().len(), 1);
    }

    #[test]
    fn uids_of_rows_with_errors_are_in_the_feed_set_and_keep_their_entries() {
        // The caller puts every UID of the feed into the set, whatever happened to the row.
        let plan = plan_deletions(&tracked(20), &all_but(20, &[]), Some(future(1)), false, NOW(), false);
        assert!(plan.candidates.is_empty());
    }
}
