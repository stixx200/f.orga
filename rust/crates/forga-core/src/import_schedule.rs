//! Scheduled calendar imports: per import profile that a calendar (.ics) can fill, an address is loaded at a regular
//! time and the import is applied (job `import-schedules`, hourly due check).
//!
//! - The address may carry a secret token: it is stored encrypted (`FORGA_SECRET_KEY`), never sent back (only
//!   scheme and host as `display`), never logged and never part of audit entries or error lists.
//! - The right to configure and to run is the right of the profile (`import_lookups::profile_permission`), held
//!   without a pending step-up when configuring. A scheduled run acts as the user who saved the schedule last and checks at
//!   every run that the user is active and still holds the right through a role (a step-up cannot be given unattended).
//! - Row errors (unknown or ambiguous person, invalid date) never stop the other rows; they are recorded with the run
//!   (`last_errors`, at most [`MAX_ERRORS`]) and shown to the administrators. The import only creates and updates; events
//!   removed from the calendar stay in f.orga.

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
use crate::import_parse::{parse_ics, ICS_HEADERS};
use crate::import_run::{ImportRow, ImportRunInput, ImportRunners, ImportSource};
use crate::import_suggest::suggest_mapping;
use crate::import_url_fetch::{display_url, fetch_calendar};

const PROFILES_JSON: &str = include_str!("import_profiles.json");
/// Row errors kept per run.
pub const MAX_ERRORS: usize = 50;
/// A failed run is tried again every hour for this long after its slot.
const RETRY_HOURS: i64 = 6;

static RUNNERS: OnceLock<ImportRunners> = OnceLock::new();

/// The server registers its import runners once at start (the job and the "run now" route use them).
pub fn register_runners(runners: ImportRunners) {
    let _ = RUNNERS.set(runners);
}

fn catalog() -> Vec<Value> {
    serde_json::from_str::<Value>(PROFILES_JSON).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default()
}

/// The column mapping for a calendar table, if the profile's required fields are all covered by the calendar columns.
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

/// Result of one run, as stored.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// `ok`, `partial` (row errors) or `failed` (nothing imported).
    pub status: &'static str,
    pub counts: Value,
    pub errors: Vec<Value>,
}

impl Outcome {
    fn failed(code: &str) -> Self {
        Self { status: "failed", counts: json!({}), errors: vec![json!({ "code": code })] }
    }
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

/// Loads the calendar and applies the import for the stored schedule of `profile`, acting as `actor`.
async fn run_import(db: &Db, config: &Config, runners: &ImportRunners, profile_id: &str, encrypted: &str, actor: AuthedUser) -> Outcome {
    let Some(profile) = catalog().into_iter().find(|p| p.get("id").and_then(Value::as_str) == Some(profile_id)) else {
        return Outcome::failed("imports.unknownProfile");
    };
    let Some(mapping) = calendar_mapping(&profile) else {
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
    let Some(address) = server_key(config.secret_key.as_deref()).and_then(|key| decrypt_secret(encrypted, &key)) else {
        return Outcome::failed("imports.schedule.addressUnreadable");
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
    let columns: Vec<(String, usize)> = mapping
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
    let remembered = match import_lookups::active_remembered(&db.pool, "core.import_mapping").await {
        Ok(r) => r,
        Err(_) => return Outcome::failed("imports.schedule.failed"),
    };
    let input = ImportRunInput {
        dry_run: false,
        options: HashMap::new(),
        mappings: HashMap::new(),
        demo_data: false,
        user: actor.clone(),
        source: ImportSource::core(),
        remembered: Some(remembered),
        events: EventContext::new(db.clone(), std::sync::Arc::new(config.clone())),
    };
    match runner.run(&db.pool, rows, input).await {
        Ok(result) => {
            let json = result.to_json();
            let errors = errors_of(&result.rows);
            let error_count = result.counts.get("error").copied().unwrap_or(0);
            let counts = json.get("counts").cloned().unwrap_or(json!({}));
            let _ = sqlx::query(
                r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
                   values ($1, now(), $2, null, 'imports.applied', $3)"#,
            )
            .bind(Uuid::now_v7())
            .bind(actor.id.to_string())
            .bind(json!({ "profile": profile_id, "source": { "module": "core" }, "scheduled": true, "counts": counts }))
            .execute(&db.pool)
            .await;
            Outcome { status: status_of(error_count), counts, errors }
        }
        Err((_, code)) => Outcome::failed(code),
    }
}

async fn store_outcome(pool: &PgPool, profile: &str, trigger: &str, outcome: &Outcome) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"update core.import_schedule
           set last_run_at = now(), last_trigger = $2, last_status = $3, last_counts = $4, last_errors = $5
           where profile = $1"#,
    )
    .bind(profile)
    .bind(trigger)
    .bind(outcome.status)
    .bind(&outcome.counts)
    .bind(Value::Array(outcome.errors.clone()))
    .execute(pool)
    .await?;
    Ok(())
}

/// The job body: every due schedule, one after the other; a schedule that fails does not stop the others.
pub async fn run_due(db: &Db, config: &Config) -> anyhow::Result<String> {
    let Some(runners) = RUNNERS.get() else {
        return Ok("import schedules: no runners registered".into());
    };
    let rows = sqlx::query(
        r#"select profile, enabled, rhythm, weekday, hour, url, configured_by, updated_at, last_run_at, last_status, last_trigger
           from core.import_schedule where enabled"#,
    )
    .fetch_all(&db.pool)
    .await?;
    let now = Utc::now();
    let (mut ran, mut failed) = (0, 0);
    for row in rows {
        let profile: String = row.get("profile");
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
        let Some(_guard) = RunGuard::acquire(&profile) else { continue };
        let url: String = row.get("url");
        let configured_by: String = row.get("configured_by");
        let outcome = match load_actor(&db.pool, &configured_by).await {
            Some(actor) => run_import(db, config, runners, &profile, &url, actor).await,
            None => Outcome::failed("imports.schedule.permissionLost"),
        };
        if let Err(e) = store_outcome(&db.pool, &profile, "schedule", &outcome).await {
            tracing::error!(profile = %profile, error = %e, "could not store the result of a scheduled import");
        }
        ran += 1;
        if outcome.status == "failed" {
            failed += 1;
        }
        tracing::info!(profile = %profile, status = outcome.status, counts = %outcome.counts, "scheduled import");
    }
    Ok(format!("import schedules: {ran} run, {failed} failed"))
}

// ----- Routes -----

#[derive(Clone)]
struct State_ {
    auth: AuthState,
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/imports/schedules", get(list))
        .route("/api/core/imports/schedules/{profile}", axum::routing::put(save).delete(remove))
        .route("/api/core/imports/schedules/{profile}/run", post(run_now))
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

async fn item(pool: &PgPool, profile: &Value, test_stage: bool) -> ApiResult<Value> {
    let id = profile.get("id").and_then(Value::as_str).unwrap_or("");
    let locked = profile.get("lockedInTestStage").and_then(Value::as_bool).unwrap_or(false) && test_stage;
    let row = sqlx::query(
        r#"select s.enabled, s.rhythm, s.weekday, s.hour, s.display, s.updated_at, s.last_run_at, s.last_trigger,
                  s.last_status, s.last_counts, s.last_errors, u.display_name as configured_by
           from core.import_schedule s left join core."user" u on u.id::text = s.configured_by
           where s.profile = $1"#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let mut out = json!({ "profile": id, "name": profile.get("name").cloned().unwrap_or(Value::Null), "lockedInTestStage": locked, "schedule": null, "lastRun": null });
    let Some(row) = row else { return Ok(out) };
    let rhythm = Rhythm::parse(&row.get::<String, _>("rhythm")).unwrap_or(Rhythm::Weekly);
    let (weekday, hour) = (row.get::<i16, _>("weekday") as u32, row.get::<i16, _>("hour") as u32);
    let enabled: bool = row.get("enabled");
    out["schedule"] = json!({
        "enabled": enabled,
        "rhythm": rhythm.as_str(),
        "weekday": weekday,
        "hour": hour,
        "display": row.get::<String, _>("display"),
        "configuredBy": row.get::<Option<String>, _>("configured_by"),
        "updatedAt": iso(row.get("updated_at")),
        "nextRunAt": enabled.then(|| iso(next_slot(Utc::now(), rhythm, weekday, hour))),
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
    Ok(out)
}

async fn list(State(state): State<State_>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = guard::require_user(&state.auth, &jar, &headers).await?;
    let test_stage = state.auth.config.stage == "test";
    let mut items = Vec::new();
    for profile in calendar_profiles() {
        let id = profile.get("id").and_then(Value::as_str).unwrap_or("");
        if import_lookups::profile_permission(id).map(|p| import_lookups::holds(&user, p)).unwrap_or(false) {
            items.push(item(&state.auth.db.pool, &profile, test_stage).await?);
        }
    }
    if items.is_empty() {
        return Err(unknown());
    }
    Ok(Json(json!({ "canStore": server_key(state.auth.config.secret_key.as_deref()).is_some(), "items": items })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveBody {
    url: Option<String>,
    enabled: bool,
    rhythm: String,
    weekday: i16,
    hour: i16,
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

async fn save(
    State(state): State<State_>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(profile_id): Path<String>,
    Json(body): Json<SaveBody>,
) -> ApiResult<Json<Value>> {
    let user = guard::require_user(&state.auth, &jar, &headers).await?;
    guard::require_csrf_for(&user, &headers)?;
    let profile = check_profile(&user, &profile_id)?;
    let rhythm = Rhythm::parse(&body.rhythm).ok_or_else(|| ForgaError::bad_request("imports.schedule.invalid"))?;
    if !(1..=7).contains(&body.weekday) || !(0..=23).contains(&body.hour) {
        return Err(ForgaError::bad_request("imports.schedule.invalid"));
    }
    let pool = &state.auth.db.pool;
    let existing: Option<String> = sqlx::query_scalar("select url from core.import_schedule where profile = $1")
        .bind(&profile_id)
        .fetch_optional(pool)
        .await?;
    let new_url = body.url.as_deref().map(str::trim).filter(|u| !u.is_empty());
    let (encrypted, display) = match (new_url, existing) {
        (Some(address), _) => {
            let key = server_key(state.auth.config.secret_key.as_deref())
                .ok_or_else(|| ForgaError::bad_request("imports.schedule.cannotStore"))?;
            let display = display_url(address).map_err(|e| ForgaError::bad_request(e.code))?;
            let encrypted = encrypt_secret(address, &key)
                .ok_or_else(|| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?;
            (Some(encrypted), Some(display))
        }
        (None, Some(_)) => (None, None),
        (None, None) => return Err(ForgaError::bad_request("imports.schedule.addressRequired")),
    };
    // Every save starts the schedule anew (`updated_at`): a slot that has passed is not made up for.
    let changed = encrypted.is_some();
    if let (Some(encrypted), Some(display)) = (encrypted, display) {
        sqlx::query(
            r#"insert into core.import_schedule (profile, enabled, rhythm, weekday, hour, url, display, configured_by, updated_at)
               values ($1, $2, $3, $4, $5, $6, $7, $8, now())
               on conflict (profile) do update set enabled = $2, rhythm = $3, weekday = $4, hour = $5, url = $6,
                 display = $7, configured_by = $8, updated_at = now()"#,
        )
        .bind(&profile_id)
        .bind(body.enabled)
        .bind(rhythm.as_str())
        .bind(body.weekday)
        .bind(body.hour)
        .bind(encrypted)
        .bind(display)
        .bind(user.id.to_string())
        .execute(pool)
        .await?;
    } else {
        sqlx::query(
            r#"update core.import_schedule set enabled = $2, rhythm = $3, weekday = $4, hour = $5, configured_by = $6, updated_at = now()
               where profile = $1"#,
        )
        .bind(&profile_id)
        .bind(body.enabled)
        .bind(rhythm.as_str())
        .bind(body.weekday)
        .bind(body.hour)
        .bind(user.id.to_string())
        .execute(pool)
        .await?;
    }
    audit(
        pool,
        &user,
        "imports.schedule-saved",
        json!({ "profile": profile_id, "enabled": body.enabled, "rhythm": rhythm.as_str(), "weekday": body.weekday, "hour": body.hour, "addressChanged": changed, "configuredBy": user.id.to_string() }),
    )
    .await?;
    Ok(Json(item(pool, &profile, state.auth.config.stage == "test").await?))
}

async fn remove(
    State(state): State<State_>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(profile_id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = guard::require_user(&state.auth, &jar, &headers).await?;
    guard::require_csrf_for(&user, &headers)?;
    check_profile(&user, &profile_id)?;
    let pool = &state.auth.db.pool;
    let n = sqlx::query("delete from core.import_schedule where profile = $1").bind(&profile_id).execute(pool).await?.rows_affected();
    if n > 0 {
        audit(pool, &user, "imports.schedule-removed", json!({ "profile": profile_id })).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn run_now(
    State(state): State<State_>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(profile_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = guard::require_user(&state.auth, &jar, &headers).await?;
    guard::require_csrf_for(&user, &headers)?;
    let profile = check_profile(&user, &profile_id)?;
    let pool = &state.auth.db.pool;
    let url: String = sqlx::query_scalar("select url from core.import_schedule where profile = $1")
        .bind(&profile_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "imports.schedule.notFound"))?;
    let runners = RUNNERS.get().ok_or_else(unknown)?;
    let _guard = RunGuard::acquire(&profile_id).ok_or_else(|| ForgaError::new(StatusCode::CONFLICT, "imports.schedule.running"))?;
    let outcome = run_import(&state.auth.db, &state.auth.config, runners, &profile_id, &url, user).await;
    if let Err(e) = store_outcome(pool, &profile_id, "manual", &outcome).await {
        tracing::error!(profile = %profile_id, error = %e, "could not store the result of a manual import run");
    }
    Ok(Json(item(pool, &profile, state.auth.config.stage == "test").await?))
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
}
