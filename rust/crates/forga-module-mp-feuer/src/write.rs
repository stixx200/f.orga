//! MP-Feuer routes (Nest `RunsController` / `MpFeuerController` / `MpFeuerRuns`): upload, selection, dry run /
//! apply (background, through `forga_core::jobs::MpFeuerRuns` and the registered import runners), cancel, discard,
//! reports, mappings, exports, removing messages, forgetting a mapping and the remembered selection.
//!
//! Runs and mappings are historized (`mp_feuer.run`, `mp_feuer.mapping` in `core.history`, `forga_core::history`);
//! progress, counts and the final state of a working run are written without history, like Nest's `nativeUpdate`.
//!
//! Export adapters: none yet (Nest also has none — MP-Feuer templates are missing).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, Utc};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor, HistoryEntry};
use forga_core::import_lookups::{self, MappingTargetState};
use forga_core::import_normalize::mapping_normalized;
use forga_core::import_run::{ImportRow, ImportRunInput, ImportRunners, ImportSource, UsedMapping};
use forga_core::jobs::MpFeuerRuns;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::archive::{count_rows, newest_files, TransferArchive};
use crate::readers;

const TRANSFER: &str = "mp-feuer.transfer";
const READ: &str = "mp-feuer.read";
const RUN_ENTITY: &str = "mp_feuer.run";
const MAPPING_ENTITY: &str = "mp_feuer.mapping";
const REMEMBERED: &str = "mp-feuer.remembered";
const PART_SIZE: usize = 2000;

/// Tests: `FORGA_MP_FEUER_PART_SIZE` and `FORGA_MP_FEUER_PART_DELAY_MS` (pause before each part, so a test can act
/// between two parts); ignored in production.
fn test_knob(name: &str) -> Option<u64> {
    if std::env::var("FORGA_STAGE").map(|s| s == "production").unwrap_or(false) {
        return None;
    }
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok())
}

fn part_size() -> usize {
    test_knob("FORGA_MP_FEUER_PART_SIZE").map(|n| n.max(1) as usize).unwrap_or(PART_SIZE)
}
const RUNNING: [&str; 2] = ["dry-running", "applying"];

/// Catalog of the profiles (names and options), shared with the table import.
const PROFILES_JSON: &str = include_str!("../../forga-core/src/import_profiles.json");

#[derive(Clone)]
struct RunState {
    auth: AuthState,
    runners: ImportRunners,
    runs: MpFeuerRuns,
}

pub fn routes(auth: AuthState, runners: ImportRunners, runs: MpFeuerRuns) -> Router {
    let state = RunState { auth, runners, runs };
    Router::new()
        .route("/api/mp-feuer/runs", get(list_runs).post(upload).layer(DefaultBodyLimit::max(MAX_BODY)))
        .route("/api/mp-feuer/runs/remove-messages", post(remove_messages))
        .route("/api/mp-feuer/runs/{id}", get(get_run).put(update_run).delete(remove_run))
        .route("/api/mp-feuer/runs/{id}/report", get(report))
        .route("/api/mp-feuer/runs/{id}/dry-run", post(dry_run))
        .route("/api/mp-feuer/runs/{id}/apply", post(apply))
        .route("/api/mp-feuer/runs/{id}/cancel", post(cancel))
        .route("/api/mp-feuer/mappings", get(list_mappings))
        .route("/api/mp-feuer/mappings/{id}", delete(delete_mapping))
        .route("/api/mp-feuer/remembered", get(get_remembered).delete(reset_remembered))
        .route("/api/mp-feuer/exports", get(exports))
        .with_state(state)
}

// ----- datasets (Nest `DATASETS`) -----

/// Datasets are ordered by `position` in the run (persons first), stored per run.
struct Dataset {
    profile: &'static str,
    position: i32,
    permission: &'static str,
    groups: Groups,
    /// The incident reports of an archive may belong to a brigade-wide unit instead of its department.
    units: bool,
    hidden_options: &'static [&'static str],
    date_field: Option<&'static str>,
}

#[derive(Clone, Copy)]
enum Groups {
    None,
    Sessions,
    Incidents,
    InventoryNumber,
    /// The main row and the further memberships of a person.
    Person,
}

const DATASETS: &[Dataset] = &[
    Dataset { profile: "masterdata.persons", position: 10, permission: "masterdata.persons.write", groups: Groups::Person, units: false, hidden_options: &[], date_field: None },
    Dataset { profile: "masterdata.career", position: 20, permission: "masterdata.persons.write", groups: Groups::None, units: false, hidden_options: &["createCatalogEntries"], date_field: None },
    Dataset { profile: "respiratory-protection.examinations", position: 30, permission: "respiratory-protection.examinations", groups: Groups::None, units: false, hidden_options: &[], date_field: None },
    Dataset { profile: "respiratory-protection.stress-exercises", position: 40, permission: "respiratory-protection.evidence", groups: Groups::None, units: false, hidden_options: &[], date_field: None },
    Dataset { profile: "training.sessions", position: 50, permission: "training.plan", groups: Groups::Sessions, units: false, hidden_options: &[], date_field: None },
    Dataset { profile: "equipment.inventory", position: 55, permission: "equipment.write", groups: Groups::InventoryNumber, units: false, hidden_options: &[], date_field: None },
    Dataset { profile: "clothing.inventory", position: 56, permission: "clothing.manage", groups: Groups::InventoryNumber, units: false, hidden_options: &[], date_field: None },
    Dataset { profile: "incidents.personnel", position: 60, permission: "incidents.reports.release", groups: Groups::Incidents, units: true, hidden_options: &[], date_field: Some("begin") },
];

fn read_dataset(profile: &str, archives: &[TransferArchive]) -> Vec<Value> {
    match profile {
        "masterdata.persons" => readers::read_persons(archives),
        "masterdata.career" => readers::read_career(archives),
        "respiratory-protection.examinations" => readers::read_examinations(archives),
        "respiratory-protection.stress-exercises" => readers::read_stress_exercises(archives),
        "training.sessions" => readers::read_sessions(archives),
        "equipment.inventory" => readers::read_equipment(archives),
        "clothing.inventory" => readers::read_clothing(archives),
        "incidents.personnel" => readers::read_incidents(archives),
        _ => Vec::new(),
    }
}

/// "Abt. Musterstadt" ↔ "Abteilung Musterstadt".
fn unit_key(text: &str) -> String {
    text.to_lowercase()
        .replace("abteilung", "abt")
        .replace("ue", "ü")
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, 'ä' | 'ö' | 'ü' | 'ß'))
        .collect()
}

fn suggest_department(label: &str, departments: &[(String, String)]) -> Option<String> {
    let wanted = unit_key(label);
    departments
        .iter()
        .find(|(name, short)| unit_key(name) == wanted || unit_key(short) == wanted)
        .map(|(name, _)| name.clone())
}

fn dataset_of(profile: &str) -> Option<&'static Dataset> {
    DATASETS.iter().find(|d| d.profile == profile)
}

fn profile_catalog() -> Vec<Value> {
    serde_json::from_str::<Value>(PROFILES_JSON).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default()
}

fn profile_name(profile: &str) -> Value {
    profile_catalog()
        .iter()
        .find(|p| p["id"] == profile)
        .map(|p| p["name"].clone())
        .unwrap_or_else(|| json!({ "de": profile, "en": profile }))
}

/// Options offered for a dataset (the profile's options without the hidden ones).
fn option_info(dataset: &Dataset) -> Vec<Value> {
    profile_catalog()
        .iter()
        .find(|p| p["id"] == dataset.profile)
        .and_then(|p| p["options"].as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter(|o| !dataset.hidden_options.iter().any(|h| o["key"] == *h))
        .collect()
}

/// Brigade-wide units of active modules (the Rust incidents module lists the same ones).
struct Unit {
    key: &'static str,
    module: &'static str,
    label: (&'static str, &'static str),
}

const UNITS: &[Unit] = &[Unit { key: "duty-officer", module: "duty-officer", label: ("Einsatzleiter vom Dienst", "Duty officer") }];

async fn module_active(pool: &PgPool, module: &str) -> bool {
    sqlx::query_scalar::<_, bool>("select active from core.module where id = $1")
        .bind(module)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or(true)
}

/// Units of active modules; `None` while the incidents module is off.
async fn unit_choices(pool: &PgPool) -> Option<Value> {
    if !module_active(pool, "incidents").await {
        return None;
    }
    let mut entries = Vec::new();
    for unit in UNITS {
        if module_active(pool, unit.module).await {
            entries.push(json!({ "key": unit.key, "name": { "de": unit.label.0, "en": unit.label.1 } }));
        }
    }
    Some(json!({ "entries": entries }))
}

// ----- helpers -----

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn iso_opt(at: Option<DateTime<Utc>>) -> Value {
    at.map_or(Value::Null, |t| json!(iso(t)))
}

fn coded(status: StatusCode, code: &str) -> ForgaError {
    ForgaError::new(status, code)
}

fn bad(code: &str, params: Value) -> ForgaError {
    ForgaError::bad_request(code).with_params(params)
}

fn run_not_found() -> ForgaError {
    coded(StatusCode::NOT_FOUND, "mp-feuer.runNotFound")
}

/// The ID of a run: anything but a UUID is an unknown run (`404`), not a database error.
fn run_id(id: &str) -> ApiResult<Uuid> {
    Uuid::parse_str(id).map_err(|_| run_not_found())
}

async fn authorize(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap, permission: &str) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    require_permission(auth, &user, permission).await?;
    Ok(user)
}

/// The transfer files hold the real data of the brigade: never into the test system (`FORGA_STAGE=test`).
fn assert_not_test_stage(auth: &AuthState) -> ApiResult<()> {
    if auth.config.stage == "test" {
        return Err(coded(StatusCode::FORBIDDEN, "mp-feuer.lockedInTestStage"));
    }
    Ok(())
}

async fn audit(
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

/// JSON with sorted keys, so equal selections give equal signatures (Nest `stable`; shared with the Nest server).
fn stable(value: &Value) -> String {
    match value {
        Value::Array(items) => format!("[{}]", items.iter().map(stable).collect::<Vec<_>>().join(",")),
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            format!(
                "{{{}}}",
                sorted
                    .iter()
                    .map(|(k, v)| format!("{}:{}", Value::String((*k).clone()), stable(v)))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
        other => other.to_string(),
    }
}

/// What a dry run checked: archives, datasets and mappings.
fn signature(archives: &Value, datasets: &[Value], mappings: &Value) -> String {
    let archives: Vec<Value> = archives
        .as_array()
        .map(|a| a.iter().map(|a| json!([a["key"], a["department"], a["unit"], a["skip"]])).collect())
        .unwrap_or_default();
    stable(&json!({
        "archives": archives,
        "datasets": datasets.iter().map(|d| json!([d["profile"], d["enabled"], d["options"], d["from"], d["to"]])).collect::<Vec<_>>(),
        "mappings": mappings,
    }))
}

struct DatasetRow {
    id: Uuid,
    profile: String,
    position: i32,
    row_count: i32,
    enabled: bool,
    options: Value,
    from: Option<String>,
    to: Option<String>,
    locked: bool,
    counts: Option<Value>,
    unmatched: i32,
    parts: i32,
    parts_done: i32,
    duration_ms: Option<i32>,
}

impl DatasetRow {
    fn from_row(r: &sqlx::postgres::PgRow) -> Self {
        Self {
            id: r.get("id"),
            profile: r.get("profile"),
            position: r.get("position"),
            row_count: r.get("row_count"),
            enabled: r.get("enabled"),
            options: r.get("options"),
            from: r.get("from"),
            to: r.get("to"),
            locked: r.get("locked"),
            counts: r.get("counts"),
            unmatched: r.get("unmatched"),
            parts: r.get("parts"),
            parts_done: r.get("parts_done"),
            duration_ms: r.get("duration_ms"),
        }
    }

    /// The selection part the signature uses.
    fn selection(&self) -> Value {
        json!({ "profile": self.profile, "enabled": self.enabled, "options": self.options, "from": self.from, "to": self.to })
    }

    fn dto(&self) -> Value {
        let definition = dataset_of(&self.profile);
        json!({
            "profile": self.profile,
            "name": profile_name(&self.profile),
            "order": self.position,
            "rowCount": self.row_count,
            "enabled": self.enabled,
            "options": self.options,
            "optionInfo": definition.map(option_info).unwrap_or_default(),
            "from": self.from,
            "to": self.to,
            "fromAvailable": definition.is_some_and(|d| d.date_field.is_some()),
            "locked": self.locked,
            "counts": self.counts,
            "unmatched": self.unmatched,
            "parts": self.parts,
            "partsDone": self.parts_done,
            "durationMs": self.duration_ms,
        })
    }
}

async fn load_datasets(conn: &mut PgConnection, id: Uuid) -> ApiResult<Vec<DatasetRow>> {
    let rows = sqlx::query(
        r#"select id, profile, position, row_count, enabled, options, "from", "to", locked, counts, unmatched, parts,
                  parts_done, duration_ms
           from mp_feuer.run_dataset where run_id = $1 order by position"#,
    )
    .bind(id)
    .fetch_all(conn)
    .await?;
    Ok(rows.iter().map(DatasetRow::from_row).collect())
}

const RUN_COLUMNS: &str = "id, created_by, status, phase, files, archives, mappings, unmatched, progress, error, \
    cancel_requested, checked_signature, created_at, started_at, finished_at, checked_at";

async fn find_run(pool: &PgPool, id: Uuid) -> ApiResult<sqlx::postgres::PgRow> {
    sqlx::query(&format!("select {RUN_COLUMNS} from mp_feuer.run where id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(run_not_found)
}

/// `MpFeuerRun`: state and progress of a run.
async fn run_dto(pool: &PgPool, id: Uuid) -> ApiResult<Value> {
    let run = find_run(pool, id).await?;
    let mut conn = pool.acquire().await?;
    let datasets = load_datasets(&mut conn, id).await?;
    let archives: Value = run.get("archives");
    let mappings: Value = run.get("mappings");
    let selection: Vec<Value> = datasets.iter().map(DatasetRow::selection).collect();
    let status: String = run.get("status");
    let checked_signature: Option<String> = run.get("checked_signature");
    Ok(json!({
        "id": id.to_string(),
        "status": status,
        "phase": run.get::<Option<String>, _>("phase"),
        "createdBy": run.get::<String, _>("created_by"),
        "createdAt": iso(run.get("created_at")),
        "startedAt": iso_opt(run.get("started_at")),
        "finishedAt": iso_opt(run.get("finished_at")),
        "checkedAt": iso_opt(run.get("checked_at")),
        "archives": archives,
        "datasets": datasets.iter().map(DatasetRow::dto).collect::<Vec<_>>(),
        "units": unit_choices(pool).await,
        "mappings": mappings,
        "progress": run.get::<Option<Value>, _>("progress"),
        "unmatched": run.get::<Value, _>("unmatched"),
        "error": run.get::<Option<String>, _>("error"),
        "cancelRequested": run.get::<bool, _>("cancel_requested"),
        "dryRunOutdated": status == "checked" && checked_signature.as_deref() != Some(signature(&archives, &selection, &mappings).as_str()),
    }))
}

/// Writes the section like Nest `SettingsService.set` with its `core.setting` history entry.
async fn save_setting(conn: &mut PgConnection, user: &AuthedUser, section: &str, value: Value) -> ApiResult<()> {
    let before: Option<Value> = sqlx::query_scalar("select value from core.setting where section = $1 for update")
        .bind(section)
        .fetch_optional(&mut *conn)
        .await?;
    let changes = match &before {
        None => {
            sqlx::query("insert into core.setting (section, value, version) values ($1, $2, 1)")
                .bind(section)
                .bind(&value)
                .execute(&mut *conn)
                .await?;
            Some(json!({ "value": { "old": Value::Null, "new": &value } }))
        }
        Some(old) if old == &value => None,
        Some(old) => {
            sqlx::query("update core.setting set value = $2, version = version + 1 where section = $1")
                .bind(section)
                .bind(&value)
                .execute(&mut *conn)
                .await?;
            Some(json!({ "value": { "old": old, "new": &value } }))
        }
    };
    if let Some(changes) = changes {
        history::record_history(
            conn,
            &HistoryActor::from(user),
            HistoryEntry {
                entity: "core.setting",
                entity_id: section.to_string(),
                parent: None,
                action: if before.is_none() { history::CREATED } else { history::UPDATED },
                changes,
            },
        )
        .await?;
    }
    Ok(())
}

// ----- reads -----

fn zero_counts() -> Value {
    json!({ "create": 0, "update": 0, "unchanged": 0, "error": 0 })
}

fn add_summary_counts(a: &Value, b: &Value) -> Value {
    let get = |v: &Value, k: &str| v.get(k).and_then(|x| x.as_i64()).unwrap_or(0);
    json!({
        "create": get(a, "create") + get(b, "create"),
        "update": get(a, "update") + get(b, "update"),
        "unchanged": get(a, "unchanged") + get(b, "unchanged"),
        "error": get(a, "error") + get(b, "error"),
    })
}

async fn load_remembered_setting(pool: &PgPool) -> ApiResult<Value> {
    let stored: Option<Value> = sqlx::query_scalar("select value from core.setting where section = $1")
        .bind(REMEMBERED)
        .fetch_optional(pool)
        .await?;
    Ok(stored.unwrap_or_else(|| json!({ "archives": {}, "datasets": {} })))
}

/// Keeps the mappings a runner used in an apply (Nest `MappingStore.remember`); bumps `lastUsedAt` for hits.
async fn remember_used(pool: &PgPool, user: &AuthedUser, profile: &str, used: &[UsedMapping]) -> ApiResult<()> {
    if used.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    for mapping in used {
        let normalized = mapping_normalized(&mapping.value);
        let existing = sqlx::query("select id, key from mp_feuer.mapping where kind = $1 and normalized = $2 for update")
            .bind(&mapping.kind)
            .bind(&normalized)
            .fetch_optional(&mut *tx)
            .await?;
        match existing {
            Some(row) if row.get::<String, _>("key") == mapping.key => {
                let id: Uuid = row.get("id");
                sqlx::query("update mp_feuer.mapping set last_used_at = now() where id = $1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            Some(row) => {
                let id: Uuid = row.get("id");
                let before = history::load_fields(&mut tx, MAPPING_ENTITY, id, &[], &[]).await?.unwrap_or_default();
                sqlx::query(
                    r#"update mp_feuer.mapping set key = $2, value = $3, profile = $4, created_by = $5,
                       created_at = now(), last_used_at = now() where id = $1"#,
                )
                .bind(id)
                .bind(&mapping.key)
                .bind(&mapping.value)
                .bind(profile)
                .bind(&user.display_name)
                .execute(&mut *tx)
                .await?;
                history::record_updated(&mut tx, &HistoryActor::from(user), MAPPING_ENTITY, id, None, &before, &[]).await?;
            }
            None => {
                let id = Uuid::now_v7();
                sqlx::query(
                    r#"insert into mp_feuer.mapping (id, kind, value, normalized, key, profile, created_by, created_at, last_used_at)
                       values ($1, $2, $3, $4, $5, $6, $7, now(), now())"#,
                )
                .bind(id)
                .bind(&mapping.kind)
                .bind(&mapping.value)
                .bind(&normalized)
                .bind(&mapping.key)
                .bind(profile)
                .bind(&user.display_name)
                .execute(&mut *tx)
                .await?;
                history::record_created(&mut tx, &HistoryActor::from(user), MAPPING_ENTITY, id, None, &[]).await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}

/// `GET /api/mp-feuer/runs` – run summaries.
async fn list_runs(State(state): State<RunState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    require_permission(&state.auth, &user, READ).await?;
    let pool = &state.auth.db.pool;
    let rows = sqlx::query(
        r#"select id, status, phase, created_by, created_at, finished_at, files, unmatched, error, progress
           from mp_feuer.run order by created_at desc limit 200"#,
    )
    .fetch_all(pool)
    .await?;
    let ids: Vec<Uuid> = rows.iter().map(|r| r.get::<Uuid, _>("id")).collect();
    let mut by_run: HashMap<Uuid, Value> = HashMap::new();
    if !ids.is_empty() {
        let datasets = sqlx::query(r#"select run_id, counts from mp_feuer.run_dataset where run_id = any($1)"#)
            .bind(&ids)
            .fetch_all(pool)
            .await?;
        for d in datasets {
            let run_id: Uuid = d.get("run_id");
            let counts = d.get::<Option<Value>, _>("counts").unwrap_or_else(zero_counts);
            let entry = by_run.entry(run_id).or_insert_with(zero_counts);
            *entry = add_summary_counts(entry, &counts);
        }
    }
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let id: Uuid = r.get("id");
            let unmatched: Value = r.get("unmatched");
            json!({
                "id": id.to_string(),
                "status": r.get::<String, _>("status"),
                "phase": r.get::<Option<String>, _>("phase"),
                "createdBy": r.get::<String, _>("created_by"),
                "createdAt": iso(r.get("created_at")),
                "finishedAt": iso_opt(r.get("finished_at")),
                "files": r.get::<Value, _>("files"),
                "counts": by_run.get(&id).cloned().unwrap_or_else(zero_counts),
                "unmatched": unmatched.as_array().map(|a| a.len()).unwrap_or(0),
                "error": r.get::<Option<String>, _>("error"),
                "progress": r.get::<Option<Value>, _>("progress").unwrap_or(Value::Null),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

const MAX_FILES: usize = 40;
const MAX_SIZE: usize = 200 * 1024 * 1024;
/// Body limit of the upload (axum defaults to 2 MiB); the per-file limit is `MAX_SIZE`.
const MAX_BODY: usize = 400 * 1024 * 1024;

/// `POST /api/mp-feuer/runs` – multipart field `files`: transfer archives → prepared run.
async fn upload(State(state): State<RunState>, jar: CookieJar, headers: HeaderMap, mut multipart: Multipart) -> ApiResult<Json<Value>> {
    let user = authorize(&state.auth, &jar, &headers, TRANSFER).await?;
    assert_not_test_stage(&state.auth)?;
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    while let Some(field) = multipart.next_field().await.map_err(|_| bad("mp-feuer.filesMissing", json!({})))? {
        if field.name() != Some("files") {
            continue;
        }
        let name = field.file_name().unwrap_or("upload.zip").to_string();
        let data = field.bytes().await.map_err(|_| bad("mp-feuer.filesMissing", json!({})))?;
        if data.len() > MAX_SIZE {
            return Err(bad("mp-feuer.archiveTooLarge", json!({ "name": name })));
        }
        files.push((name, data.to_vec()));
        if files.len() > MAX_FILES {
            return Err(bad("mp-feuer.filesMissing", json!({})));
        }
    }
    if files.is_empty() {
        return Err(bad("mp-feuer.filesMissing", json!({})));
    }
    let (kept_idx, superseded) = newest_files(&files, |(n, _)| n);
    let kept: Vec<(String, Vec<u8>)> = kept_idx.iter().map(|&i| files[i].clone()).collect();

    let definitions: Vec<&Dataset> = DATASETS.iter().filter(|d| state.runners.get(d.profile).is_some()).collect();
    let read = TransferArchive::open_all(&kept, |archives| {
        let archive_meta: Vec<Value> = archives
            .iter()
            .map(|a| {
                json!({
                    "key": a.key,
                    "fileName": a.file_name,
                    "label": a.label,
                    "content": {
                        "persons": count_rows(a, "PER_STAMM") + count_rows(a, "JUG_STAMM"),
                        "incidents": count_rows(a, "EIN_STAMM"),
                        "sessions": count_rows(a, "UPE_STAMM"),
                    },
                })
            })
            .collect();
        let mut datasets = Vec::new();
        for d in &definitions {
            let rows = read_dataset(d.profile, archives);
            if !rows.is_empty() {
                datasets.push((d.profile, d.position, d.permission, rows));
            }
        }
        (archive_meta, datasets)
    })
    .map_err(|e| bad(e.code, json!({ "name": e.file_name })))?;

    let remembered = load_remembered_setting(&state.auth.db.pool).await?;
    let departments: Vec<(String, String)> = sqlx::query("select name, short_name from masterdata.department")
        .fetch_all(&state.auth.db.pool)
        .await?
        .into_iter()
        .map(|r| (r.get("name"), r.get::<Option<String>, _>("short_name").unwrap_or_default()))
        .collect();
    let units: Vec<String> = unit_choices(&state.auth.db.pool)
        .await
        .and_then(|u| u["entries"].as_array().map(|e| e.iter().filter_map(|x| x["key"].as_str().map(str::to_string)).collect()))
        .unwrap_or_default();

    let archives: Vec<Value> = read
        .0
        .into_iter()
        .map(|a| {
            let key = a["key"].as_str().unwrap_or_default();
            let label = a["label"].as_str().unwrap_or_default();
            let file_name = a["fileName"].as_str().unwrap_or_default();
            let known = remembered["archives"].get(key);
            let department = if let Some(known) = known {
                let name = known["department"].as_str();
                if name.is_some_and(|n| departments.iter().any(|(d, _)| d == n)) {
                    json!(name)
                } else {
                    Value::Null
                }
            } else {
                json!(suggest_department(label, &departments))
            };
            let unit = known
                .and_then(|k| k["unit"].as_str())
                .filter(|u| units.iter().any(|x| x == *u))
                .map(|u| json!(u))
                .unwrap_or(Value::Null);
            let skip = known.and_then(|k| k["skip"].as_bool()).unwrap_or(false);
            let kept_i = kept.iter().position(|(n, _)| n == file_name).unwrap_or(0);
            let original_i = kept_idx[kept_i];
            let superseded_names: Vec<String> = superseded
                .get(&original_i)
                .into_iter()
                .flatten()
                .map(|&i| files[i].0.clone())
                .collect();
            json!({
                "key": key,
                "fileName": file_name,
                "label": label,
                "content": a["content"],
                "department": department,
                "unit": unit,
                "skip": skip,
                "remembered": known.is_some(),
                "superseded": superseded_names,
            })
        })
        .collect();

    let pool = &state.auth.db.pool;
    let run_id = Uuid::now_v7();
    let file_names: Vec<String> = kept.iter().map(|(n, _)| n.clone()).collect();
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"insert into mp_feuer.run
           (id, user_id, created_by, status, phase, files, archives, mappings, unmatched, progress, error,
            cancel_requested, lock, checked_signature, remembered_count, created_at, started_at, finished_at, checked_at)
           values ($1, $2, $3, 'prepared', null, $4, $5, '{}'::jsonb, '[]'::jsonb, null, null,
                   false, null, null, 0, now(), null, null, null)"#,
    )
    .bind(run_id)
    .bind(user.id.to_string())
    .bind(&user.display_name)
    .bind(json!(file_names))
    .bind(Value::Array(archives))
    .execute(&mut *tx)
    .await?;
    history::record_created(&mut tx, &HistoryActor::from(&user), RUN_ENTITY, run_id, None, &[]).await?;

    for (profile, position, permission, rows) in read.1 {
        let locked = !AuthState::can(&user, permission);
        let known = remembered["datasets"].get(profile);
        let definition = dataset_of(profile).unwrap();
        let offered = option_info(definition);
        let options: Map<String, Value> = offered
            .iter()
            .filter_map(|o| {
                let key = o["key"].as_str()?;
                let default = o.get("default").cloned().unwrap_or(json!(false));
                let value = known.and_then(|k| k["options"].get(key)).cloned().unwrap_or(default);
                Some((key.to_string(), value))
            })
            .collect();
        let enabled = !locked && known.and_then(|k| k["enabled"].as_bool()).unwrap_or(true);
        let from = if definition.date_field.is_some() {
            known.and_then(|k| k.get("from").cloned()).unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let to = if definition.date_field.is_some() {
            known.and_then(|k| k.get("to").cloned()).unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        sqlx::query(
            r#"insert into mp_feuer.run_dataset
               (id, run_id, profile, position, row_count, rows, enabled, options, "from", "to", locked,
                counts, results, unmatched, parts, parts_done, duration_ms)
               values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, null, '[]'::jsonb, 0, 0, 0, null)"#,
        )
        .bind(Uuid::now_v7())
        .bind(run_id)
        .bind(profile)
        .bind(position)
        .bind(rows.len() as i32)
        .bind(if locked { Value::Null } else { Value::Array(rows) })
        .bind(enabled)
        .bind(Value::Object(options))
        .bind(from.as_str())
        .bind(to.as_str())
        .bind(locked)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Json(run_dto(pool, run_id).await?))
}

#[derive(Deserialize)]
struct ReportQuery {
    format: Option<String>,
}

fn csv_cell(value: &str) -> String {
    if value.chars().any(|c| matches!(c, '"' | ';' | '\n' | '\r')) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// `GET /api/mp-feuer/runs/{id}/report` – result report; `?format=csv` all rows with messages.
async fn report(
    State(state): State<RunState>,
    jar: CookieJar, headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ReportQuery>,
) -> ApiResult<Response> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    require_permission(&state.auth, &user, READ).await?;
    let pool = &state.auth.db.pool;
    let id = run_id(&id)?;
    let run = sqlx::query(
        r#"select id, status, phase, created_by, created_at, finished_at, files, unmatched, error, progress,
                  remembered_count, messages_removed_at from mp_feuer.run where id = $1"#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(run_not_found)?;
    let datasets = sqlx::query(
        r#"select profile, counts, duration_ms, results from mp_feuer.run_dataset where run_id = $1 order by position"#,
    )
    .bind(id)
    .fetch_all(pool)
    .await?;

    if query.format.as_deref() == Some("csv") {
        let mut lines = vec!["dataset;archive;row;label;action;code;params".to_string()];
        for dataset in &datasets {
            let profile: String = dataset.get("profile");
            let results: Value = dataset.get("results");
            for row in results.as_array().cloned().unwrap_or_default() {
                let messages = row["messages"].as_array().cloned().unwrap_or_default();
                let msgs = if messages.is_empty() {
                    vec![json!({ "code": "", "params": Value::Null })]
                } else {
                    messages
                };
                for message in msgs {
                    lines.push(
                        [
                            profile.as_str(),
                            row["archive"].as_str().unwrap_or(""),
                            &row["row"].as_u64().unwrap_or(0).to_string(),
                            row["label"].as_str().unwrap_or(""),
                            row["action"].as_str().unwrap_or(""),
                            message["code"].as_str().unwrap_or(""),
                            &message.get("params").filter(|p| !p.is_null()).map(|p| p.to_string()).unwrap_or_default(),
                        ]
                        .into_iter()
                        .map(csv_cell)
                        .collect::<Vec<_>>()
                        .join(";"),
                    );
                }
            }
        }
        let body = format!("\u{FEFF}{}\r\n", lines.join("\r\n"));
        let mut response = body.into_response();
        response.headers_mut().insert("content-type", HeaderValue::from_static("text/csv; charset=utf-8"));
        response.headers_mut().insert(
            "content-disposition",
            HeaderValue::from_str(&format!("attachment; filename=\"mp-feuer-{id}.csv\"")).unwrap_or_else(|_| HeaderValue::from_static("attachment")),
        );
        return Ok(response);
    }

    let mut groups: BTreeMap<String, Value> = BTreeMap::new();
    for dataset in &datasets {
        let profile: String = dataset.get("profile");
        let results: Value = dataset.get("results");
        for row in results.as_array().cloned().unwrap_or_default() {
            let error = row["action"] == "error";
            for message in row["messages"].as_array().cloned().unwrap_or_default() {
                let value = message["params"]
                    .get("value")
                    .or_else(|| message["params"].get("name"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let key = format!("{}|{}|{}", message["code"].as_str().unwrap_or(""), value, error);
                let entry = groups.entry(key).or_insert_with(|| {
                    json!({
                        "code": message["code"],
                        "value": if value.is_null() { Value::Null } else { json!(value.as_str().unwrap_or(&value.to_string())) },
                        "params": message.get("params").cloned().unwrap_or(Value::Null),
                        "error": error,
                        "count": 0,
                        "examples": [],
                    })
                });
                entry["count"] = json!(entry["count"].as_i64().unwrap_or(0) + 1);
                if entry["examples"].as_array().map(|a| a.len()).unwrap_or(0) < 3 {
                    entry["examples"].as_array_mut().unwrap().push(json!({
                        "dataset": profile,
                        "archive": row["archive"],
                        "row": row["row"],
                        "label": row["label"],
                    }));
                }
            }
        }
    }
    let mut messages: Vec<Value> = groups.into_values().collect();
    messages.sort_by(|a, b| {
        b["error"].as_bool().cmp(&a["error"].as_bool()).then(b["count"].as_i64().cmp(&a["count"].as_i64())).then(
            a["code"].as_str().unwrap_or("").cmp(b["code"].as_str().unwrap_or("")),
        )
    });

    let mut counts = zero_counts();
    for d in &datasets {
        if let Some(c) = d.get::<Option<Value>, _>("counts") {
            counts = add_summary_counts(&counts, &c);
        }
    }
    let unmatched: Value = run.get("unmatched");
    Ok(Json(json!({
        "run": {
            "id": id.to_string(),
            "status": run.get::<String, _>("status"),
            "phase": run.get::<Option<String>, _>("phase"),
            "createdBy": run.get::<String, _>("created_by"),
            "createdAt": iso(run.get("created_at")),
            "finishedAt": iso_opt(run.get("finished_at")),
            "files": run.get::<Value, _>("files"),
            "counts": counts,
            "unmatched": unmatched.as_array().map(|a| a.len()).unwrap_or(0),
            "error": run.get::<Option<String>, _>("error"),
            "progress": run.get::<Option<Value>, _>("progress"),
        },
        "datasets": datasets.iter().map(|d| json!({
            "profile": d.get::<String, _>("profile"),
            "name": profile_name(&d.get::<String, _>("profile")),
            "counts": d.get::<Option<Value>, _>("counts"),
            "durationMs": d.get::<Option<i32>, _>("duration_ms"),
        })).collect::<Vec<_>>(),
        "messages": messages,
        "remembered": run.get::<i32, _>("remembered_count"),
        "messagesRemovedAt": iso_opt(run.get("messages_removed_at")),
    }))
    .into_response())
}

#[derive(Deserialize)]
struct MappingQuery {
    kind: Option<String>,
    q: Option<String>,
    problems: Option<String>,
}

/// `GET /api/mp-feuer/mappings` – remembered mappings of the module.
async fn list_mappings(State(state): State<RunState>, jar: CookieJar, headers: HeaderMap, Query(query): Query<MappingQuery>) -> ApiResult<Json<Value>> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    require_permission(&state.auth, &user, READ).await?;
    let pool = &state.auth.db.pool;
    let rows = if let Some(kind) = query.kind.as_deref().filter(|k| !k.is_empty()) {
        sqlx::query(
            r#"select id, kind, value, key, profile, created_by, created_at, last_used_at
               from mp_feuer.mapping where kind = $1 order by kind, normalized"#,
        )
        .bind(kind)
        .fetch_all(pool)
        .await?
    } else {
        sqlx::query(
            r#"select id, kind, value, key, profile, created_by, created_at, last_used_at
               from mp_feuer.mapping order by kind, normalized"#,
        )
        .fetch_all(pool)
        .await?
    };
    let mut by_kind: HashMap<String, Vec<String>> = HashMap::new();
    for r in &rows {
        by_kind.entry(r.get("kind")).or_default().push(r.get("key"));
    }
    let mut targets: HashMap<String, HashMap<String, import_lookups::MappingTarget>> = HashMap::new();
    for (kind, keys) in &by_kind {
        let unique: Vec<String> = keys.iter().cloned().collect::<HashSet<_>>().into_iter().collect();
        targets.insert(kind.clone(), import_lookups::describe_targets(pool, kind, &unique).await?);
    }
    let words: Vec<String> = query
        .q
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .map(|w| w.to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let problems = query.problems.as_deref() == Some("true");
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let kind: String = r.get("kind");
            let key: String = r.get("key");
            let profile: String = r.get("profile");
            let target = targets
                .get(&kind)
                .and_then(|m| m.get(&key))
                .cloned()
                .unwrap_or(import_lookups::MappingTarget {
                    name: None,
                    state: MappingTargetState::Deleted,
                });
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "kind": kind.clone(),
                "kindName": import_lookups::kind_name(&kind).unwrap_or(Value::Null),
                "value": r.get::<String, _>("value"),
                "key": key,
                "targetName": target.name.unwrap_or(Value::Null),
                "targetState": target.state.as_str(),
                "profile": profile.clone(),
                "profileName": profile_name(&profile),
                "createdBy": r.get::<Option<String>, _>("created_by"),
                "createdAt": iso(r.get("created_at")),
                "lastUsedAt": iso(r.get("last_used_at")),
            })
        })
        .filter(|m| !problems || m["targetState"] != "active")
        .filter(|m| {
            words.iter().all(|w| {
                [m["value"].as_str(), m["key"].as_str(), m["targetName"]["de"].as_str(), m["targetName"]["en"].as_str()]
                    .into_iter()
                    .flatten()
                    .any(|t| t.to_lowercase().contains(w))
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

/// `GET /api/mp-feuer/remembered` – last transfer selection.
async fn get_remembered(State(state): State<RunState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    require_permission(&state.auth, &user, READ).await?;
    Ok(Json(load_remembered_setting(&state.auth.db.pool).await?))
}

/// `GET /api/mp-feuer/exports` – adapters the user may use (none until MP-Feuer templates exist).
async fn exports(State(state): State<RunState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    require_permission(&state.auth, &user, READ).await?;
    let _ = user;
    Ok(Json(json!([])))
}

/// `GET /api/mp-feuer/runs/{id}` – state and progress; poll every 2 seconds while the run works.
async fn get_run(State(state): State<RunState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    require_permission(&state.auth, &user, READ).await?;
    Ok(Json(run_dto(&state.auth.db.pool, run_id(&id)?).await?))
}

// ----- selection -----

fn is_final(status: &str) -> bool {
    status != "prepared" && status != "checked"
}

/// Run that can still be changed or discarded: not working, not finished.
fn assert_editable(status: &str) -> ApiResult<()> {
    if RUNNING.contains(&status) {
        return Err(ForgaError::conflict("mp-feuer.runActive"));
    }
    if is_final(status) {
        return Err(ForgaError::conflict("mp-feuer.runFinished"));
    }
    Ok(())
}

fn validation(path: &str, message: &str) -> ForgaError {
    forga_core::validate::invalid(path, message)
}

fn iso_date_or_null(path: &str, value: &Value) -> ApiResult<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => {
            forga_core::validate::check_date(path, s)?;
            Ok(Some(s.clone()))
        }
        _ => Err(validation(path, "Invalid ISO date")),
    }
}

/// `PUT /api/mp-feuer/runs/{id}` – archives (department, unit, skip), datasets (on/off, options) and mappings.
async fn update_run(
    State(state): State<RunState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = authorize(&state.auth, &jar, &headers, TRANSFER).await?;
    let selection = body.as_object().ok_or_else(|| validation("", "Invalid input: expected object"))?;
    // Parse everything before touching the run (zod pipe).
    let archives_in = match selection.get("archives") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => {
            let mut out = HashMap::new();
            for (key, v) in map {
                let o = v.as_object().ok_or_else(|| validation(&format!("archives.{key}"), "Invalid input: expected object"))?;
                let department = match o.get("department") {
                    Some(Value::Null) => None,
                    Some(Value::String(s)) => Some(s.clone()),
                    _ => return Err(validation(&format!("archives.{key}.department"), "Invalid input: expected string")),
                };
                let unit = match o.get("unit") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                    _ => return Err(validation(&format!("archives.{key}.unit"), "Invalid input: expected string")),
                };
                let skip = match o.get("skip") {
                    None => false,
                    Some(Value::Bool(b)) => *b,
                    _ => return Err(validation(&format!("archives.{key}.skip"), "Invalid input: expected boolean")),
                };
                out.insert(key.clone(), (department, unit, skip));
            }
            Some(out)
        }
        Some(_) => return Err(validation("archives", "Invalid input: expected record")),
    };
    struct DatasetChoice {
        enabled: bool,
        options: HashMap<String, bool>,
        from: Option<Option<String>>,
        to: Option<Option<String>>,
    }
    let datasets_in = match selection.get("datasets") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => {
            let mut out = HashMap::new();
            for (profile, v) in map {
                let o = v.as_object().ok_or_else(|| validation(&format!("datasets.{profile}"), "Invalid input: expected object"))?;
                let enabled = o
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| validation(&format!("datasets.{profile}.enabled"), "Invalid input: expected boolean"))?;
                let mut options = HashMap::new();
                match o.get("options") {
                    None | Some(Value::Null) => {}
                    Some(Value::Object(opts)) => {
                        for (k, v) in opts {
                            let b = v.as_bool().ok_or_else(|| validation(&format!("datasets.{profile}.options.{k}"), "Invalid input: expected boolean"))?;
                            options.insert(k.clone(), b);
                        }
                    }
                    Some(_) => return Err(validation(&format!("datasets.{profile}.options"), "Invalid input: expected record")),
                }
                let from = o.get("from").map(|v| iso_date_or_null(&format!("datasets.{profile}.from"), v)).transpose()?;
                let to = o.get("to").map(|v| iso_date_or_null(&format!("datasets.{profile}.to"), v)).transpose()?;
                out.insert(profile.clone(), DatasetChoice { enabled, options, from, to });
            }
            Some(out)
        }
        Some(_) => return Err(validation("datasets", "Invalid input: expected record")),
    };
    let mappings_in = match selection.get("mappings") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => {
            for (kind, values) in map {
                let values = values.as_object().ok_or_else(|| validation(&format!("mappings.{kind}"), "Invalid input: expected record"))?;
                for (value, key) in values {
                    if !key.as_str().is_some_and(|k| !k.is_empty()) {
                        return Err(validation(&format!("mappings.{kind}.{value}"), "Too small: expected string to have >=1 characters"));
                    }
                }
            }
            Some(Value::Object(map.clone()))
        }
        Some(_) => return Err(validation("mappings", "Invalid input: expected record")),
    };

    let pool = &state.auth.db.pool;
    if let Some(mappings) = &mappings_in {
        import_lookups::assert_mappings(pool, mappings).await?;
    }
    let id = run_id(&id)?;
    let run = find_run(pool, id).await?;
    assert_editable(&run.get::<String, _>("status"))?;

    let mut archives: Value = run.get("archives");
    if let Some(chosen) = archives_in {
        let departments: Vec<String> = sqlx::query_scalar("select name from masterdata.department").fetch_all(pool).await?;
        let units: Vec<String> = unit_choices(pool)
            .await
            .and_then(|u| u["entries"].as_array().map(|e| e.iter().filter_map(|x| x["key"].as_str().map(str::to_string)).collect()))
            .unwrap_or_default();
        let mut updated = Vec::new();
        for archive in archives.as_array().cloned().unwrap_or_default() {
            let Some((department, unit, skip)) = chosen.get(archive["key"].as_str().unwrap_or_default()) else {
                updated.push(archive);
                continue;
            };
            if let Some(department) = department {
                if !departments.contains(department) {
                    return Err(bad("mp-feuer.unknownDepartment", json!({ "name": department })));
                }
            }
            if let Some(unit) = unit {
                if !units.contains(unit) {
                    return Err(bad("mp-feuer.unknownUnit", json!({ "unit": unit })));
                }
            }
            let mut archive = archive;
            archive["department"] = json!(department);
            archive["unit"] = json!(unit);
            archive["skip"] = json!(skip);
            updated.push(archive);
        }
        archives = Value::Array(updated);
    }

    let mut tx = pool.begin().await?;
    if let Some(chosen) = datasets_in {
        for dataset in load_datasets(&mut tx, id).await? {
            let Some(choice) = chosen.get(&dataset.profile) else { continue };
            let Some(definition) = dataset_of(&dataset.profile) else { continue };
            let offered: Vec<String> = option_info(definition).iter().filter_map(|o| o["key"].as_str().map(str::to_string)).collect();
            let mut options = dataset.options.as_object().cloned().unwrap_or_default();
            for (key, value) in &choice.options {
                if offered.contains(key) {
                    options.insert(key.clone(), json!(value));
                }
            }
            let mut from = dataset.from.clone();
            let mut to = dataset.to.clone();
            for (path, requested, target) in [("from", &choice.from, &mut from), ("to", &choice.to, &mut to)] {
                if let Some(value) = requested {
                    if value.is_some() && definition.date_field.is_none() {
                        return Err(bad("mp-feuer.noDateFilter", json!({ "profile": dataset.profile })));
                    }
                    let _ = path;
                    *target = value.clone();
                }
            }
            sqlx::query(r#"update mp_feuer.run_dataset set enabled = $2, options = $3, "from" = $4, "to" = $5 where id = $1"#)
                .bind(dataset.id)
                .bind(!dataset.locked && choice.enabled)
                .bind(Value::Object(options))
                .bind(from)
                .bind(to)
                .execute(&mut *tx)
                .await?;
        }
    }
    let before = history::load_fields(&mut tx, RUN_ENTITY, id, &[], &[]).await?.unwrap_or_default();
    let mappings = mappings_in.unwrap_or_else(|| run.get::<Value, _>("mappings"));
    sqlx::query("update mp_feuer.run set archives = $2, mappings = $3 where id = $1")
        .bind(id)
        .bind(&archives)
        .bind(&mappings)
        .execute(&mut *tx)
        .await?;
    history::record_updated(&mut tx, &HistoryActor::from(&user), RUN_ENTITY, id, None, &before, &[]).await?;
    tx.commit().await?;
    Ok(Json(run_dto(pool, id).await?))
}

/// `DELETE /api/mp-feuer/runs/{id}` – discards a run that has not been applied, with the rows read.
async fn remove_run(
    State(state): State<RunState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    authorize(&state.auth, &jar, &headers, TRANSFER).await?;
    let pool = &state.auth.db.pool;
    let id = run_id(&id)?;
    let run = find_run(pool, id).await?;
    assert_editable(&run.get::<String, _>("status"))?;
    let mut tx = pool.begin().await?;
    sqlx::query("delete from mp_feuer.run_dataset where run_id = $1").bind(id).execute(&mut *tx).await?;
    sqlx::query("delete from mp_feuer.run where id = $1").bind(id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ----- background runs -----

/// `POST /api/mp-feuer/runs/{id}/dry-run`.
async fn dry_run(
    State(state): State<RunState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = authorize(&state.auth, &jar, &headers, TRANSFER).await?;
    assert_not_test_stage(&state.auth)?;
    start(&state, &user, &id, true).await
}

/// `POST /api/mp-feuer/runs/{id}/apply` – needs a dry run with the same selection and mappings.
async fn apply(
    State(state): State<RunState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = authorize(&state.auth, &jar, &headers, TRANSFER).await?;
    assert_not_test_stage(&state.auth)?;
    start(&state, &user, &id, false).await
}

/// Starts a dry run or the apply in the background; at most one run works at a time (unique `lock`).
async fn start(state: &RunState, user: &AuthedUser, id: &str, dry_run: bool) -> ApiResult<(StatusCode, Json<Value>)> {
    let pool = &state.auth.db.pool;
    let id = run_id(id)?;
    let run = find_run(pool, id).await?;
    let status: String = run.get("status");
    assert_editable(&status)?;
    let mut tx = pool.begin().await?;
    let datasets = load_datasets(&mut tx, id).await?;
    let selection: Vec<Value> = datasets.iter().map(DatasetRow::selection).collect();
    if !dry_run {
        let current = signature(&run.get::<Value, _>("archives"), &selection, &run.get::<Value, _>("mappings"));
        if status != "checked" || run.get::<Option<String>, _>("checked_signature").as_deref() != Some(current.as_str()) {
            return Err(ForgaError::conflict("mp-feuer.dryRunOutdated"));
        }
    }
    if !datasets.iter().any(|d| d.enabled && !d.locked) {
        return Err(bad("mp-feuer.nothingSelected", json!({})));
    }
    let before = history::load_fields(&mut tx, RUN_ENTITY, id, &[], &[]).await?.unwrap_or_default();
    let updated = sqlx::query(
        r#"update mp_feuer.run set status = $2, phase = $3, lock = 'running', cancel_requested = false, error = null,
           started_at = now(), finished_at = null, progress = null where id = $1"#,
    )
    .bind(id)
    .bind(if dry_run { "dry-running" } else { "applying" })
    .bind(if dry_run { "dry-run" } else { "apply" })
    .execute(&mut *tx)
    .await;
    if let Err(error) = updated {
        // `lock` is unique: another run works.
        if error.as_database_error().and_then(|e| e.code()).as_deref() == Some("23505") {
            return Err(ForgaError::conflict("mp-feuer.runActive"));
        }
        return Err(error.into());
    }
    history::record_updated(&mut tx, &HistoryActor::from(user), RUN_ENTITY, id, None, &before, &[]).await?;
    tx.commit().await?;

    let worker = state.clone();
    let user = user.clone();
    state.runs.start_background(id, async move {
        if let Err(code) = work(&worker, &user, id, dry_run).await {
            tracing::error!(run = %id, code, "MP-Feuer run failed");
            let result = sqlx::query(
                "update mp_feuer.run set status = 'failed', error = $2, lock = null, finished_at = now() where id = $1",
            )
            .bind(id)
            .bind(code)
            .execute(&worker.auth.db.pool)
            .await;
            if let Err(error) = result {
                tracing::error!(?error, "recording the failed MP-Feuer run failed");
            }
        }
    });
    Ok((StatusCode::ACCEPTED, Json(run_dto(pool, id).await?)))
}

/// `POST /api/mp-feuer/runs/{id}/cancel` – the working run stops after its current part.
async fn cancel(
    State(state): State<RunState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    authorize(&state.auth, &jar, &headers, TRANSFER).await?;
    let pool = &state.auth.db.pool;
    let id = run_id(&id)?;
    let run = find_run(pool, id).await?;
    if !RUNNING.contains(&run.get::<String, _>("status").as_str()) {
        return Err(ForgaError::conflict("mp-feuer.runNotActive"));
    }
    state.runs.request_cancel(&state.auth.db, id).await?;
    Ok((StatusCode::ACCEPTED, Json(run_dto(pool, id).await?)))
}

/// A row of a dataset ready for the profile: the row number within the dataset and the archive it comes from.
struct NumberedRow {
    archive: String,
    row: u32,
    values: HashMap<String, String>,
}

fn normalized(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, 'ä' | 'ö' | 'ü' | 'ß'))
        .collect()
}

/// Per row the key of the rows that must stay in one part (Nest `groups`).
fn group_keys(groups: Groups, rows: &[NumberedRow]) -> Option<Vec<String>> {
    let get = |r: &NumberedRow, k: &str| r.values.get(k).cloned().unwrap_or_default();
    match groups {
        Groups::None => None,
        Groups::Sessions => Some(
            rows.iter()
                .map(|r| [normalized(&get(r, "department")), get(r, "date"), get(r, "start"), get(r, "title")].join("|"))
                .collect(),
        ),
        Groups::Incidents => {
            let report_key = |r: &NumberedRow| {
                [normalized(&get(r, "department")), get(r, "unit"), get(r, "incidentNumber"), get(r, "begin")].join("|")
            };
            let mut dispatch: HashMap<String, String> = HashMap::new();
            for r in rows {
                let number = get(r, "dispatchNumber");
                if !number.trim().is_empty() {
                    dispatch.insert(report_key(r), number.trim().to_string());
                }
            }
            Some(
                rows.iter()
                    .map(|r| match dispatch.get(&report_key(r)) {
                        Some(number) => format!("incident|{number}"),
                        None => format!("report|{}", report_key(r)),
                    })
                    .collect(),
            )
        }
        Groups::Person => Some(
            rows.iter()
                .map(|r| [get(r, "lastName"), get(r, "firstName"), get(r, "birthDate")].join("|").to_lowercase())
                .collect(),
        ),
        Groups::InventoryNumber => Some(
            rows.iter()
                .enumerate()
                .map(|(i, r)| {
                    let n = get(r, "inventoryNumber");
                    if n.is_empty() { i.to_string() } else { n }
                })
                .collect(),
        ),
    }
}

/// Splits rows into parts of at most `size` rows; the rows of a group stay together (Nest `splitIntoParts`).
fn split_into_parts(rows: Vec<NumberedRow>, size: usize, groups: Groups) -> Vec<Vec<NumberedRow>> {
    let keys = group_keys(groups, &rows);
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, Vec<NumberedRow>> = HashMap::new();
    for (index, row) in rows.into_iter().enumerate() {
        let key = keys.as_ref().map_or_else(|| index.to_string(), |k| k[index].clone());
        if !grouped.contains_key(&key) {
            order.push(key.clone());
        }
        grouped.entry(key).or_default().push(row);
    }
    let mut parts = Vec::new();
    let mut current: Vec<NumberedRow> = Vec::new();
    for key in order {
        let members = grouped.remove(&key).unwrap_or_default();
        if !current.is_empty() && current.len() + members.len() > size {
            parts.push(std::mem::take(&mut current));
        }
        current.extend(members);
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

/// Rows of a dataset without skipped archives, with the department and unit chosen for their archive.
fn prepare_rows(rows: &Value, archives: &HashMap<String, Value>, definition: &Dataset, from: Option<&str>, to: Option<&str>) -> Vec<NumberedRow> {
    let mut out = Vec::new();
    for (index, row) in rows.as_array().cloned().unwrap_or_default().into_iter().enumerate() {
        let key = row["archive"].as_str().unwrap_or_default().to_string();
        let Some(archive) = archives.get(&key) else { continue };
        if archive["skip"].as_bool().unwrap_or(false) {
            continue;
        }
        let mut values: HashMap<String, String> = row["values"]
            .as_object()
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect())
            .unwrap_or_default();
        if let Some(field) = definition.date_field {
            let day: String = values.get(field).map(|v| v.chars().take(10).collect()).unwrap_or_default();
            // Rows before the "from" date and after the "to" date stay out (row numbers keep their place in the file).
            if from.is_some_and(|f| day.as_str() < f) || to.is_some_and(|t| day.as_str() > t) {
                continue;
            }
        }
        if let Some(department) = archive["department"].as_str() {
            if values.contains_key("department") {
                values.insert("department".into(), department.to_string());
            }
        }
        if definition.units {
            if let Some(unit) = archive["unit"].as_str() {
                values.insert("unit".into(), unit.to_string());
            }
        }
        out.push(NumberedRow { archive: key, row: index as u32 + 1, values });
    }
    out
}

fn add_counts(total: &mut HashMap<String, i64>, add: &HashMap<String, i64>) {
    for key in ["create", "update", "unchanged", "error"] {
        *total.entry(key.into()).or_insert(0) += add.get(key).copied().unwrap_or(0);
    }
}

fn counts_json(counts: &HashMap<String, i64>) -> Value {
    json!({
        "create": counts.get("create").copied().unwrap_or(0),
        "update": counts.get("update").copied().unwrap_or(0),
        "unchanged": counts.get("unchanged").copied().unwrap_or(0),
        "error": counts.get("error").copied().unwrap_or(0),
    })
}

async fn set_progress(pool: &PgPool, id: Uuid, progress: &Value) -> ApiResult<()> {
    sqlx::query("update mp_feuer.run set progress = $2 where id = $1").bind(id).bind(progress).execute(pool).await?;
    Ok(())
}

/// The work of a run: dataset by dataset and in parts through the import runner of the profile (Nest `work`).
/// Returns the error code of a failed run.
async fn work(state: &RunState, user: &AuthedUser, id: Uuid, dry_run: bool) -> Result<(), &'static str> {
    let pool = &state.auth.db.pool;
    let db = |_: ForgaError| "mp-feuer.failed";
    let sql = |_: sqlx::Error| "mp-feuer.failed";
    let run = find_run(pool, id).await.map_err(db)?;
    let archives_value: Value = run.get("archives");
    let archives: HashMap<String, Value> = archives_value
        .as_array()
        .map(|a| a.iter().filter_map(|x| x["key"].as_str().map(|k| (k.to_string(), x.clone()))).collect())
        .unwrap_or_default();
    let mappings: HashMap<String, HashMap<String, String>> = run
        .get::<Value, _>("mappings")
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(kind, values)| {
                    (
                        kind.clone(),
                        values.as_object().map(|v| v.iter().filter_map(|(k, x)| x.as_str().map(|s| (k.clone(), s.to_string()))).collect()).unwrap_or_default(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let files: Value = run.get("files");

    let datasets = sqlx::query(
        r#"select id, profile, "from", "to", options, rows from mp_feuer.run_dataset
           where run_id = $1 and enabled = true and locked = false order by position"#,
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(sql)?;

    struct Plan {
        id: Uuid,
        profile: String,
        options: HashMap<String, bool>,
        definition: &'static Dataset,
        parts: Vec<Vec<NumberedRow>>,
    }
    let mut plans = Vec::new();
    for dataset in &datasets {
        let profile: String = dataset.get("profile");
        let Some(definition) = dataset_of(&profile) else { continue };
        let rows: Option<Value> = dataset.get("rows");
        let from: Option<String> = dataset.get("from");
        let to: Option<String> = dataset.get("to");
        let prepared = prepare_rows(&rows.unwrap_or(Value::Null), &archives, definition, from.as_deref(), to.as_deref());
        let options: Value = dataset.get("options");
        plans.push(Plan {
            id: dataset.get("id"),
            profile,
            options: options.as_object().map(|m| m.iter().filter_map(|(k, v)| v.as_bool().map(|b| (k.clone(), b))).collect()).unwrap_or_default(),
            definition,
            parts: split_into_parts(prepared, part_size(), definition.groups),
        });
    }
    let total: usize = plans.iter().map(|p| p.parts.iter().map(Vec::len).sum::<usize>()).sum();
    for plan in &plans {
        sqlx::query(
            "update mp_feuer.run_dataset set parts = $2, parts_done = 0, counts = null, results = '[]', unmatched = 0, duration_ms = null where id = $1",
        )
        .bind(plan.id)
        .bind(plan.parts.len() as i32)
        .execute(pool)
        .await
        .map_err(sql)?;
    }

    let mapping_remembered = import_lookups::active_remembered(pool, "mp_feuer.mapping").await.map_err(db)?;
    let mut unmatched: Vec<(String, String, Value)> = Vec::new();
    let mut learned: HashSet<(String, String)> = HashSet::new();
    let mut rows_done = 0usize;
    let mut cancelled = false;
    'outer: for plan in plans {
        let started = Instant::now();
        let mut counts: HashMap<String, i64> = HashMap::new();
        let mut results: Vec<Value> = Vec::new();
        let mut open: Vec<(String, String)> = Vec::new();
        let parts = plan.parts.len();
        let runner = state.runners.get(&plan.profile).ok_or("imports.unknownProfile")?;
        for (index, part) in plan.parts.into_iter().enumerate() {
            let cancel_requested: bool = sqlx::query_scalar("select cancel_requested from mp_feuer.run where id = $1")
                .bind(id)
                .fetch_one(pool)
                .await
                .map_err(sql)?;
            if cancel_requested {
                cancelled = true;
                break 'outer;
            }
            let progress = |rows_done: usize| {
                json!({ "dataset": plan.profile, "part": index + 1, "parts": parts, "rowsDone": rows_done, "rows": total })
            };
            set_progress(pool, id, &progress(rows_done)).await.map_err(db)?;
            if let Some(ms) = test_knob("FORGA_MP_FEUER_PART_DELAY_MS") {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
            let archive_of: HashMap<u32, String> = part.iter().map(|r| (r.row, r.archive.clone())).collect();
            let part_len = part.len();
            let rows: Vec<ImportRow> = part.into_iter().map(|r| ImportRow { row: r.row, values: r.values }).collect();
            let result = runner
                .run(
                    pool,
                    rows,
                    ImportRunInput {
                        dry_run,
                        options: plan.options.clone(),
                        mappings: mappings.clone(),
                        demo_data: false,
                        user: user.clone(),
                        source: ImportSource::mp_feuer(id.to_string()),
                        remembered: Some(mapping_remembered.clone()),
                        events: forga_core::events::EventContext::from(&state.auth),
                    },
                )
                .await
                .map_err(|(_, code)| code)?;
            add_counts(&mut counts, &result.counts);
            for row in &result.rows {
                let failed = row["action"] == "error";
                let has_messages = row["messages"].as_array().is_some_and(|m| !m.is_empty());
                if failed || has_messages {
                    let mut row = row.clone();
                    let archive = row["row"].as_u64().and_then(|n| archive_of.get(&(n as u32)).cloned()).unwrap_or_default();
                    row["archive"] = json!(archive);
                    results.push(row);
                }
            }
            for item in &result.unmatched {
                let kind = item["kind"].as_str().unwrap_or_default().to_string();
                let value = item["value"].as_str().unwrap_or_default().to_string();
                let count = item["count"].as_i64().unwrap_or(0);
                if !open.contains(&(kind.clone(), value.clone())) {
                    open.push((kind.clone(), value.clone()));
                }
                match unmatched.iter_mut().find(|(k, v, _)| *k == kind && *v == value) {
                    Some((_, _, entry)) => entry["count"] = json!(entry["count"].as_i64().unwrap_or(0) + count),
                    None => unmatched.push((kind.clone(), value.clone(), { let mut e = item.clone(); e["count"] = json!(count); e })),
                }
            }
            if !dry_run {
                // Nest `ImportService.runRows`: one `imports.applied` entry per part, with the source and the part.
                audit(
                    pool,
                    Some(&user.id.to_string()),
                    user.impersonator_id().as_deref(),
                    "imports.applied",
                    json!({
                        "profile": plan.profile,
                        "source": { "module": "mp-feuer", "runId": id.to_string() },
                        "files": files,
                        "part": index + 1,
                        "parts": parts,
                        "counts": counts_json(&result.counts),
                    }),
                )
                .await
                .map_err(db)?;
                remember_used(pool, user, &plan.profile, &result.used).await.map_err(db)?;
                for u in &result.used {
                    if !u.remembered {
                        learned.insert((u.kind.clone(), u.value.clone()));
                    }
                }
            }
            rows_done += part_len;
            sqlx::query(
                "update mp_feuer.run_dataset set parts_done = $2, counts = $3, results = $4, unmatched = $5, duration_ms = $6 where id = $1",
            )
            .bind(plan.id)
            .bind(index as i32 + 1)
            .bind(counts_json(&counts))
            .bind(Value::Array(results.clone()))
            .bind(open.len() as i32)
            .bind(started.elapsed().as_millis() as i32)
            .execute(pool)
            .await
            .map_err(sql)?;
            set_progress(pool, id, &progress(rows_done)).await.map_err(db)?;
            let _ = plan.definition;
        }
    }

    let fresh = find_run(pool, id).await.map_err(db)?;
    let unmatched_json = Value::Array(unmatched.into_iter().map(|(_, _, v)| v).collect());
    let remembered_count = learned.len() as i32;
    if cancelled {
        // A cancelled dry run leaves the run as it was before; a cancelled apply keeps the finished parts and ends.
        let signature = if dry_run { None } else { fresh.get::<Option<String>, _>("checked_signature") };
        sqlx::query(
            "update mp_feuer.run set lock = null, finished_at = now(), unmatched = $2, remembered_count = $5, status = $3, checked_signature = $4 where id = $1",
        )
        .bind(id)
        .bind(&unmatched_json)
        .bind(if dry_run { "prepared" } else { "cancelled" })
        .bind(signature)
        .bind(remembered_count)
        .execute(pool)
        .await
        .map_err(sql)?;
        if !dry_run {
            let _ = audit(
                pool,
                Some(&user.id.to_string()),
                user.impersonator_id().as_deref(),
                "mp-feuer.run-cancelled",
                json!({ "runId": id.to_string(), "files": files, "progress": fresh.get::<Option<Value>, _>("progress") }),
            )
            .await;
        }
    } else if dry_run {
        let mut conn = pool.acquire().await.map_err(sql)?;
        let all: Vec<Value> = load_datasets(&mut conn, id).await.map_err(db)?.iter().map(DatasetRow::selection).collect();
        let signature = signature(&fresh.get::<Value, _>("archives"), &all, &fresh.get::<Value, _>("mappings"));
        sqlx::query(
            "update mp_feuer.run set lock = null, finished_at = now(), unmatched = $2, remembered_count = 0, status = 'checked', checked_at = now(), checked_signature = $3 where id = $1",
        )
        .bind(id)
        .bind(&unmatched_json)
        .bind(signature)
        .execute(pool)
        .await
        .map_err(sql)?;
    } else {
        sqlx::query(
            "update mp_feuer.run set lock = null, finished_at = now(), unmatched = $2, remembered_count = $3, status = 'applied' where id = $1",
        )
        .bind(id)
        .bind(&unmatched_json)
        .bind(remembered_count)
        .execute(pool)
        .await
        .map_err(sql)?;
        sqlx::query("update mp_feuer.run_dataset set rows = null where run_id = $1").bind(id).execute(pool).await.map_err(sql)?;
        remember_selection(pool, user, id, &fresh).await.map_err(db)?;
        let mut conn = pool.acquire().await.map_err(sql)?;
        let all = load_datasets(&mut conn, id).await.map_err(db)?;
        let counts: Map<String, Value> = all.iter().filter_map(|d| d.counts.clone().map(|c| (d.profile.clone(), c))).collect();
        let _ = audit(
            pool,
            Some(&user.id.to_string()),
            user.impersonator_id().as_deref(),
            "mp-feuer.run-applied",
            json!({ "runId": id.to_string(), "files": files, "counts": counts }),
        )
        .await;
    }
    Ok(())
}

/// Keeps the selection of an apply for the next upload: per archive number and per dataset.
async fn remember_selection(pool: &PgPool, user: &AuthedUser, id: Uuid, run: &sqlx::postgres::PgRow) -> ApiResult<()> {
    let stored: Option<Value> = sqlx::query_scalar("select value from core.setting where section = $1")
        .bind(REMEMBERED)
        .fetch_optional(pool)
        .await?;
    let mut current = stored.unwrap_or_else(|| json!({}));
    let at = iso(Utc::now());
    let mut archives = current["archives"].as_object().cloned().unwrap_or_default();
    for archive in run.get::<Value, _>("archives").as_array().cloned().unwrap_or_default() {
        if let Some(key) = archive["key"].as_str() {
            archives.insert(
                key.to_string(),
                json!({ "label": archive["label"], "department": archive["department"], "unit": archive["unit"], "skip": archive["skip"], "at": at }),
            );
        }
    }
    let mut datasets = current["datasets"].as_object().cloned().unwrap_or_default();
    let mut conn = pool.acquire().await?;
    for dataset in load_datasets(&mut conn, id).await?.iter().filter(|d| !d.locked) {
        datasets.insert(
            dataset.profile.clone(),
            json!({ "enabled": dataset.enabled, "options": dataset.options, "from": dataset.from, "to": dataset.to }),
        );
    }
    current = json!({ "archives": archives, "datasets": datasets });
    let mut tx = pool.begin().await?;
    save_setting(&mut tx, user, REMEMBERED, current).await?;
    tx.commit().await?;
    Ok(())
}

// ----- messages, mappings, remembered selection -----

/// `POST /api/mp-feuer/runs/remove-messages` – „Umstellung abgeschlossen“: removes the rows with messages of all
/// finished runs now instead of after 90 days (L28); counts and runs stay.
async fn remove_messages(State(state): State<RunState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = authorize(&state.auth, &jar, &headers, TRANSFER).await?;
    let pool = &state.auth.db.pool;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "select id from mp_feuer.run where messages_removed_at is null and status <> all($1)",
    )
    .bind(RUNNING.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    .fetch_all(pool)
    .await?;
    if !ids.is_empty() {
        let mut tx = pool.begin().await?;
        sqlx::query("update mp_feuer.run_dataset set results = '[]', rows = null where run_id = any($1)")
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
        sqlx::query("update mp_feuer.run set messages_removed_at = now() where id = any($1)")
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    audit(pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "mp-feuer.messages-removed", json!({ "runs": ids.len() })).await?;
    Ok(Json(json!({ "runs": ids.len() })))
}

/// `DELETE /api/mp-feuer/mappings/{id}` – forgets a mapping: the next run reports the value as unmatched again.
async fn delete_mapping(
    State(state): State<RunState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = authorize(&state.auth, &jar, &headers, TRANSFER).await?;
    let pool = &state.auth.db.pool;
    // Nest checks the ID like a run ID: anything but a UUID is `mp-feuer.runNotFound`.
    let id = run_id(&id)?;
    let mut tx = pool.begin().await?;
    let removed = sqlx::query("delete from mp_feuer.mapping where id = $1 returning kind, value, key")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| coded(StatusCode::NOT_FOUND, "mp-feuer.mappingNotFound"))?;
    history::record_deleted(&mut tx, &HistoryActor::from(&user), MAPPING_ENTITY, id, None).await?;
    tx.commit().await?;
    audit(
        pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "mp-feuer.mapping-deleted",
        json!({ "kind": removed.get::<String, _>("kind"), "value": removed.get::<String, _>("value"), "key": removed.get::<String, _>("key") }),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/mp-feuer/remembered` – forgets departments, units, skipped archives and options; the mappings stay.
async fn reset_remembered(State(state): State<RunState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<StatusCode> {
    let user = authorize(&state.auth, &jar, &headers, TRANSFER).await?;
    let pool = &state.auth.db.pool;
    let mut tx = pool.begin().await?;
    save_setting(&mut tx, &user, REMEMBERED, json!({ "archives": {}, "datasets": {} })).await?;
    tx.commit().await?;
    audit(pool, Some(&user.id.to_string()), user.impersonator_id().as_deref(), "mp-feuer.remembered-reset", json!({})).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(n: u32, values: &[(&str, &str)]) -> NumberedRow {
        NumberedRow {
            archive: "01".into(),
            row: n,
            values: values.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        }
    }

    #[test]
    fn stable_sorts_keys() {
        let a = json!({ "b": 1, "a": [true, null, "x"] });
        assert_eq!(stable(&a), r#"{"a":[true,null,"x"],"b":1}"#);
    }

    #[test]
    fn signature_matches_nest_layout() {
        let archives = json!([{ "key": "01", "department": "A", "unit": null, "skip": false }]);
        let datasets = vec![json!({ "profile": "p", "enabled": true, "options": { "x": true }, "from": null, "to": null })];
        assert_eq!(
            signature(&archives, &datasets, &json!({})),
            r#"{"archives":[["01","A",null,false]],"datasets":[["p",true,{"x":true},null,null]],"mappings":{}}"#
        );
    }

    #[test]
    fn groups_stay_in_one_part() {
        let rows = vec![
            row(1, &[("inventoryNumber", "a")]),
            row(2, &[("inventoryNumber", "b")]),
            row(3, &[("inventoryNumber", "a")]),
        ];
        let parts = split_into_parts(rows, 2, Groups::InventoryNumber);
        assert_eq!(parts.iter().map(Vec::len).collect::<Vec<_>>(), vec![2, 1]);
        assert_eq!(parts[0].iter().map(|r| r.row).collect::<Vec<_>>(), vec![1, 3]);
    }

    #[test]
    fn incident_rows_follow_the_dispatch_number() {
        let rows = vec![
            row(1, &[("department", "A"), ("incidentNumber", "1"), ("begin", "x"), ("dispatchNumber", "D1")]),
            row(2, &[("department", "A"), ("incidentNumber", "1"), ("begin", "x")]),
            row(3, &[("department", "B"), ("incidentNumber", "2"), ("begin", "y")]),
        ];
        let keys = group_keys(Groups::Incidents, &rows).unwrap();
        assert_eq!(keys[0], "incident|D1");
        assert_eq!(keys[1], "incident|D1");
        assert!(keys[2].starts_with("report|"));
    }

    #[test]
    fn archives_and_date_filter() {
        let archives: HashMap<String, Value> = HashMap::from([("01".to_string(), json!({ "skip": false, "department": "Neu", "unit": "duty-officer" }))]);
        let rows = json!([
            { "archive": "01", "values": { "begin": "2025-01-01T10:00", "department": "Alt" } },
            { "archive": "01", "values": { "begin": "2026-01-01T10:00", "department": "Alt" } },
            { "archive": "02", "values": { "begin": "2026-01-01T10:00" } },
        ]);
        let incidents = dataset_of("incidents.personnel").unwrap();
        let out = prepare_rows(&rows, &archives, incidents, Some("2025-06-01"), None);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].row, 2);
        assert_eq!(out[0].values["department"], "Neu");
        assert_eq!(out[0].values["unit"], "duty-officer");
    }

    /// The report row carries the dispatch number, the personnel rows only the key of the report.
    fn report_row(n: u32, dispatch_number: &str, person_name: &str) -> NumberedRow {
        row(
            n,
            &[
                ("dispatchNumber", if person_name.is_empty() { dispatch_number } else { "" }),
                ("personName", person_name),
                ("department", "Abt. A"),
                ("incidentNumber", dispatch_number),
                ("begin", "2026-01-01 10:00"),
            ],
        )
    }

    fn incident_numbers(parts: &[Vec<NumberedRow>]) -> Vec<Vec<String>> {
        parts.iter().map(|p| p.iter().map(|r| r.values["incidentNumber"].clone()).collect()).collect()
    }

    #[test]
    fn fills_parts_up_to_the_size_and_keeps_the_rows_of_an_incident_together() {
        let rows = vec![
            report_row(1, "1", ""),
            report_row(2, "1", "A"),
            report_row(3, "2", ""),
            report_row(4, "2", "B"),
            report_row(5, "3", ""),
            report_row(6, "1", "C"),
        ];
        let parts = split_into_parts(rows, 3, Groups::Incidents);
        assert_eq!(incident_numbers(&parts), vec![vec!["1", "1", "1"], vec!["2", "2", "3"]]);
    }

    #[test]
    fn puts_a_group_larger_than_the_size_into_a_part_of_its_own() {
        let rows = vec![
            report_row(1, "9", ""),
            report_row(2, "1", ""),
            report_row(3, "1", "A"),
            report_row(4, "1", "B"),
            report_row(5, "2", ""),
        ];
        let parts = split_into_parts(rows, 2, Groups::Incidents);
        assert_eq!(parts.iter().map(Vec::len).collect::<Vec<_>>(), vec![1, 3, 1]);
    }

    #[test]
    fn splits_rows_without_groups_freely() {
        let rows = vec![report_row(1, "1", ""), report_row(2, "1", ""), report_row(3, "1", "")];
        assert_eq!(split_into_parts(rows, 2, Groups::None).iter().map(Vec::len).collect::<Vec<_>>(), vec![2, 1]);
    }
}

