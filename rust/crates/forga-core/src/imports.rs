//! Import profile catalog, mappings, upload, URL calendar, preview, apply and lookups (Phase 3).

use std::collections::{HashMap, HashSet};

use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::auth::{AuthState, AuthedUser};
use crate::crypto::{decrypt_secret, encrypt_secret, server_key};
use crate::error::{ApiResult, ForgaError};
use crate::guard;
use crate::history::{self, HistoryActor};
use crate::import_lookups::{self, CreateLookupInput};
use crate::import_normalize::ParsedTable;
use crate::import_parse::{parse_csv, parse_ics, parse_xlsx};
use crate::import_run::{ImportRow, ImportRunInput, ImportRunners, ImportSource};
use crate::import_suggest::suggest_mapping;
use crate::import_url_fetch::{self, display_url, fetch_calendar};

/// Snapshot of Nest import profile definitions (`ImportRegistry` registrations).
const PROFILES_JSON: &str = include_str!("import_profiles.json");
const IMPORT_EXPIRY_MS: i64 = 24 * 60 * 60 * 1000;
/// Upload limit of table imports (axum defaults to 2 MiB).
const IMPORT_MAX_BODY: usize = 50 * 1024 * 1024;

#[derive(Clone)]
pub struct ImportState {
    pub auth: AuthState,
    pub runners: ImportRunners,
}

pub fn routes(auth: AuthState, runners: ImportRunners) -> Router {
    let state = ImportState { auth, runners };
    Router::new()
        .route("/api/core/imports/profiles", get(profiles))
        .route("/api/core/imports/mappings", get(mappings))
        .route("/api/core/imports/mappings/{id}", delete(delete_mapping))
        .route("/api/core/imports/lookups", get(list_lookups))
        .route(
            "/api/core/imports/lookups/{kind}",
            get(lookup_entries).post(create_lookup_entry),
        )
        .route(
            "/api/core/imports/url",
            get(remembered_url).post(from_url).delete(forget_url),
        )
        .route("/api/core/imports", post(upload).layer(DefaultBodyLimit::max(IMPORT_MAX_BODY)))
        .route("/api/core/imports/{id}/preview", post(preview))
        .route("/api/core/imports/{id}/apply", post(apply))
        .with_state(state)
}

async fn audit(pool: &PgPool, user: &AuthedUser, action: &str, details: Value) -> ApiResult<()> {
    sqlx::query(
        r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
           values ($1, now(), $2, $5, $3, $4)"#,
    )
    .bind(Uuid::now_v7())
    .bind(user.id.to_string())
    .bind(action)
    .bind(details)
    .bind(user.impersonator_id())
    .execute(pool)
    .await?;
    Ok(())
}

fn require_csrf_for(user: &AuthedUser, headers: &HeaderMap) -> ApiResult<()> {
    guard::require_csrf_for(user, headers)
}

async fn require_user(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    guard::require_user(auth, jar, headers).await
}

fn catalog() -> Value {
    serde_json::from_str(PROFILES_JSON).expect("import_profiles.json")
}

fn test_stage(auth: &AuthState) -> bool {
    auth.config.stage == "test"
}

fn require_any_profile(user: &AuthedUser) -> ApiResult<()> {
    if import_lookups::has_import_profile(user) {
        Ok(())
    } else {
        Err(ForgaError::new(StatusCode::NOT_FOUND, "imports.unknownProfile"))
    }
}

fn profile_name_of(catalog: &Value, id: &str) -> Value {
    catalog
        .as_array()
        .and_then(|arr| arr.iter().find(|p| p.get("id").and_then(|v| v.as_str()) == Some(id)))
        .and_then(|p| p.get("name").cloned())
        .unwrap_or(Value::Null)
}

fn profile_def(id: &str) -> Option<Value> {
    catalog()
        .as_array()?
        .iter()
        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(id))
        .cloned()
}

fn url_err(err: import_url_fetch::UrlImportError) -> ForgaError {
    let mut e = ForgaError::new(StatusCode::BAD_REQUEST, err.code);
    if let Some(params) = err.params {
        e = e.with_params(params);
    }
    e
}

/// Nest `GET /api/core/imports/lookups`.
async fn list_lookups(
    State(state): State<ImportState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    require_any_profile(&user)?;
    Ok(Json(json!(import_lookups::lookup_infos(&user))))
}

/// Nest `GET /api/core/imports/lookups/:kind`.
async fn lookup_entries(
    State(state): State<ImportState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(kind): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    let entries = if import_lookups::has_import_profile(&user) {
        import_lookups::list_entries(&state.auth.db.pool, &kind).await?
    } else {
        None
    };
    let Some(entries) = entries else {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "imports.unknownLookup").with_params(json!({ "kind": kind })));
    };
    Ok(Json(json!(entries)))
}

/// Nest `POST /api/core/imports/lookups/:kind`.
async fn create_lookup_entry(
    State(state): State<ImportState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(kind): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    if !import_lookups::has_import_profile(&user) {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "imports.unknownLookup").with_params(json!({ "kind": kind })));
    }
    let key = body.get("key").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let category_key = body.get("categoryKey").and_then(|v| v.as_str()).map(str::to_string);
    let entry = import_lookups::create_lookup_entry(
        &state.auth.db.pool,
        &user,
        &kind,
        CreateLookupInput {
            key,
            name,
            category_key,
        },
    )
    .await?;
    audit(
        &state.auth.db.pool,
        &user,
        "imports.lookupEntryCreated",
        json!({ "kind": kind, "key": entry.get("key") }),
    )
    .await?;
    Ok(Json(entry))
}

/// Nest `GET /api/core/imports/profiles` – filtered by `holds(permission)`.
async fn profiles(State(state): State<ImportState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    let available = import_lookups::available_profiles(&catalog(), &user, test_stage(&state.auth));
    Ok(Json(json!(available)))
}

#[derive(Debug, Deserialize)]
struct MappingQuery {
    kind: Option<String>,
    q: Option<String>,
    problems: Option<String>,
}

/// Nest `GET /api/core/imports/mappings` with `kind` / `q` / `problems`.
async fn mappings(
    State(state): State<ImportState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<MappingQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    require_any_profile(&user)?;
    let pool = &state.auth.db.pool;
    let rows = if let Some(kind) = query.kind.as_deref().filter(|k| !k.is_empty()) {
        sqlx::query(
            r#"select id, kind, value, key, profile, created_by, created_at, last_used_at
               from core.import_mapping where kind = $1 order by kind, normalized"#,
        )
        .bind(kind)
        .fetch_all(pool)
        .await?
    } else {
        sqlx::query(
            r#"select id, kind, value, key, profile, created_by, created_at, last_used_at
               from core.import_mapping order by kind, normalized"#,
        )
        .fetch_all(pool)
        .await?
    };

    let profile_catalog = catalog();
    let mut by_kind: HashMap<String, Vec<String>> = HashMap::new();
    for r in &rows {
        by_kind.entry(r.get("kind")).or_default().push(r.get("key"));
    }
    let mut targets: HashMap<String, HashMap<String, crate::import_lookups::MappingTarget>> = HashMap::new();
    for (kind, keys) in &by_kind {
        let unique: Vec<String> = keys.iter().cloned().collect::<HashSet<_>>().into_iter().collect();
        targets.insert(kind.clone(), crate::import_lookups::describe_targets(pool, kind, &unique).await?);
    }

    let words = crate::data_api::search_words(query.q.as_deref().unwrap_or(""));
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
                .unwrap_or(crate::import_lookups::MappingTarget {
                    name: None,
                    state: crate::import_lookups::MappingTargetState::Deleted,
                });
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "kind": kind.clone(),
                "kindName": crate::import_lookups::kind_name(&kind).unwrap_or(Value::Null),
                "value": r.get::<String, _>("value"),
                "key": key,
                "targetName": target.name.unwrap_or(Value::Null),
                "targetState": target.state.as_str(),
                "profile": profile.clone(),
                "profileName": profile_name_of(&profile_catalog, &profile),
                "createdBy": r.get::<Option<String>, _>("created_by"),
                "createdAt": r.get::<chrono::DateTime<chrono::Utc>, _>("created_at").to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "lastUsedAt": r.get::<chrono::DateTime<chrono::Utc>, _>("last_used_at").to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            })
        })
        .filter(|m| !problems || m["targetState"] != "active")
        .filter(|m| {
            words.iter().all(|w| {
                let needle = w.to_lowercase();
                [
                    m["value"].as_str(),
                    m["key"].as_str(),
                    m["targetName"]["de"].as_str(),
                    m["targetName"]["en"].as_str(),
                ]
                .into_iter()
                .flatten()
                .any(|t| t.to_lowercase().contains(&needle))
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

/// Nest `DELETE /api/core/imports/mappings/:id`.
async fn delete_mapping(
    State(state): State<ImportState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_any_profile(&user)?;
    let mut tx = state.auth.db.pool.begin().await?;
    let removed = sqlx::query(
        r#"delete from core.import_mapping where id = $1 returning kind, value, key"#,
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "imports.mappingNotFound"))?;
    // Nest historized `ImportMappingEntity`: MikroORM subscriber writes history on remove.
    history::record_deleted(
        &mut *tx,
        &HistoryActor::from(&user),
        "core.import_mapping",
        id,
        None,
    )
    .await?;
    tx.commit().await?;
    audit(
        &state.auth.db.pool,
        &user,
        "imports.mapping-deleted",
        json!({
            "kind": removed.get::<String, _>("kind"),
            "value": removed.get::<String, _>("value"),
            "key": removed.get::<String, _>("key"),
        }),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Nest `GET /api/core/imports/url`.
async fn remembered_url(
    State(state): State<ImportState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    require_any_profile(&user)?;
    let key = server_key(state.auth.config.secret_key.as_deref());
    let entry = sqlx::query(r#"select display, saved_at from core.import_url where user_id = $1"#)
        .bind(user.id.to_string())
        .fetch_optional(&state.auth.db.pool)
        .await?;
    let remembered = entry.map(|r| {
        json!({
            "display": r.get::<String, _>("display"),
            "savedAt": r.get::<chrono::DateTime<chrono::Utc>, _>("saved_at")
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        })
    });
    Ok(Json(json!({
        "canRemember": key.is_some(),
        "remembered": remembered,
    })))
}

#[derive(Debug, Deserialize)]
struct UrlBody {
    url: Option<String>,
    #[serde(default)]
    remember: bool,
}

/// Nest `POST /api/core/imports/url` (201).
async fn from_url(
    State(state): State<ImportState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<UrlBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_any_profile(&user)?;

    let key = server_key(state.auth.config.secret_key.as_deref());
    let request_url = body.url.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let url = if let Some(u) = request_url {
        u.to_string()
    } else {
        let remembered = sqlx::query(r#"select url from core.import_url where user_id = $1"#)
            .bind(user.id.to_string())
            .fetch_optional(&state.auth.db.pool)
            .await?;
        let decrypted = remembered.and_then(|r| {
            let stored: String = r.get("url");
            key.and_then(|k| decrypt_secret(&stored, &k))
        });
        decrypted.ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "imports.urlNotRemembered"))?
    };

    let fetched = fetch_calendar(&url).await.map_err(url_err)?;
    let display = display_url(&url).map_err(url_err)?;

    if request_url.is_some() && body.remember {
        if let Some(k) = key {
            let encrypted = encrypt_secret(request_url.unwrap(), &k)
                .ok_or_else(|| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?;
            sqlx::query(
                r#"insert into core.import_url (user_id, url, display, saved_at)
                   values ($1, $2, $3, now())
                   on conflict (user_id) do update set url = excluded.url, display = excluded.display, saved_at = excluded.saved_at"#,
            )
            .bind(user.id.to_string())
            .bind(encrypted)
            .bind(&display)
            .execute(&state.auth.db.pool)
            .await?;
        }
    }

    let table = parse_ics(&fetched.text);
    let upload = store_upload(&state, &user, &display, table).await?;
    Ok((StatusCode::CREATED, Json(upload)))
}

/// Nest `DELETE /api/core/imports/url` (no available-profile check).
async fn forget_url(
    State(state): State<ImportState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    sqlx::query(r#"delete from core.import_url where user_id = $1"#)
        .bind(user.id.to_string())
        .execute(&state.auth.db.pool)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn store_upload(
    state: &ImportState,
    user: &AuthedUser,
    name: &str,
    table: ParsedTable,
) -> ApiResult<Value> {
    if table.headers.is_empty() {
        return Err(ForgaError::new(StatusCode::BAD_REQUEST, "imports.empty"));
    }

    let expiry = Utc::now() - chrono::Duration::milliseconds(IMPORT_EXPIRY_MS);
    sqlx::query(r#"delete from core.import_upload where created_at < $1"#)
        .bind(expiry)
        .execute(&state.auth.db.pool)
        .await?;

    let id = Uuid::now_v7();
    let headers_json = json!(table.headers);
    let rows_json = json!(table.rows);
    let created_at = Utc::now();
    sqlx::query(
        r#"insert into core.import_upload (id, user_id, file_name, headers, rows, created_at)
           values ($1, $2, $3, $4, $5, $6)"#,
    )
    .bind(id)
    .bind(user.id.to_string())
    .bind(name)
    .bind(&headers_json)
    .bind(&rows_json)
    .bind(created_at)
    .execute(&state.auth.db.pool)
    .await?;

    let available = import_lookups::available_profiles(&catalog(), user, test_stage(&state.auth));
    let mut suggestions = serde_json::Map::new();
    for profile in &available {
        let pid = profile.get("id").and_then(|v| v.as_str()).unwrap_or("");
        suggestions.insert(pid.to_string(), suggest_mapping(profile, &table.headers));
    }

    Ok(json!({
        "id": id.to_string(),
        "fileName": name,
        "headers": table.headers,
        "rowCount": table.rows.len(),
        "sample": table.rows.iter().take(5).cloned().collect::<Vec<_>>(),
        "suggestions": suggestions,
    }))
}

async fn upload(
    State(state): State<ImportState>,
    jar: CookieJar,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_any_profile(&user)?;

    let mut file_name: Option<String> = None;
    let mut bytes: Option<Vec<u8>> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|_| ForgaError::new(StatusCode::BAD_REQUEST, "imports.fileMissing"))?
    {
        if field.name() != Some("file") {
            continue;
        }
        file_name = field.file_name().map(|s| s.to_string());
        bytes = Some(
            field
                .bytes()
                .await
                .map_err(|_| ForgaError::new(StatusCode::BAD_REQUEST, "imports.fileMissing"))?
                .to_vec(),
        );
    }
    let (Some(name), Some(data)) = (file_name, bytes) else {
        return Err(ForgaError::new(StatusCode::BAD_REQUEST, "imports.fileMissing"));
    };

    let lower = name.to_lowercase();
    let table = if lower.ends_with(".csv") || lower.ends_with(".txt") {
        let text = String::from_utf8_lossy(&data);
        parse_csv(&text)
    } else if lower.ends_with(".ics") {
        let text = String::from_utf8_lossy(&data);
        parse_ics(&text)
    } else if lower.ends_with(".xlsx") || lower.ends_with(".xls") {
        parse_xlsx(&data).map_err(|code| ForgaError::new(StatusCode::BAD_REQUEST, code))?
    } else {
        return Err(ForgaError::new(
            StatusCode::BAD_REQUEST,
            "imports.unsupportedFormat",
        ));
    };

    Ok(Json(store_upload(&state, &user, &name, table).await?))
}

#[derive(Debug, Deserialize)]
struct RunBody {
    profile: String,
    mapping: HashMap<String, Option<String>>,
    #[serde(default)]
    options: HashMap<String, bool>,
    #[serde(default)]
    mappings: HashMap<String, HashMap<String, String>>,
    #[serde(default, rename = "demoData")]
    demo_data: Option<bool>,
}

async fn preview(
    State(state): State<ImportState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<RunBody>,
) -> ApiResult<Json<Value>> {
    run_import(state, jar, headers, id, body, true).await
}

async fn apply(
    State(state): State<ImportState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<RunBody>,
) -> ApiResult<Json<Value>> {
    run_import(state, jar, headers, id, body, false).await
}

async fn run_import(
    state: ImportState,
    jar: CookieJar,
    headers: HeaderMap,
    upload_id: Uuid,
    body: RunBody,
    dry_run: bool,
) -> ApiResult<Json<Value>> {
    let user = require_user(&state.auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;

    let upload = sqlx::query(
        r#"select id, user_id, file_name, headers, rows from core.import_upload where id = $1"#,
    )
    .bind(upload_id)
    .fetch_optional(&state.auth.db.pool)
    .await?
    .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "imports.uploadNotFound"))?;

    let owner: String = upload.get("user_id");
    if owner != user.id.to_string() {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "imports.uploadNotFound"));
    }

    let profile = profile_def(&body.profile)
        .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "imports.unknownProfile"))?;
    let permission = import_lookups::profile_permission(&body.profile)
        .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "imports.unknownProfile"))?;
    if !import_lookups::holds(&user, permission) {
        return Err(ForgaError::new(StatusCode::NOT_FOUND, "imports.unknownProfile"));
    }
    // Real personal data stay out of the test system; only the made-up data of the seed may come in.
    if profile.get("lockedInTestStage").and_then(Value::as_bool).unwrap_or(false)
        && test_stage(&state.auth)
        && !body.demo_data.unwrap_or(false)
    {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "imports.lockedInTestStage"));
    }

    let headers_json: Value = upload.get("headers");
    let upload_headers: Vec<String> = headers_json
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let fields = profile
        .get("fields")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    for field in &fields {
        let key = field.get("key").and_then(|v| v.as_str()).unwrap_or("");
        let required = field
            .get("required")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let column = body.mapping.get(key).and_then(|c| c.as_ref());
        if required && column.map(|c| c.is_empty()).unwrap_or(true) {
            return Err(ForgaError::new(
                StatusCode::BAD_REQUEST,
                "imports.requiredFieldUnmapped",
            ));
        }
        if let Some(col) = column {
            if !upload_headers.iter().any(|h| h == col) {
                return Err(ForgaError::new(StatusCode::BAD_REQUEST, "imports.unknownColumn"));
            }
        }
    }

    let columns: Vec<(String, usize)> = body
        .mapping
        .iter()
        .filter_map(|(key, col)| {
            let col = col.as_ref()?;
            let idx = upload_headers.iter().position(|h| h == col)?;
            Some((key.clone(), idx))
        })
        .collect();

    let rows_json: Value = upload.get("rows");
    let raw_rows = rows_json.as_array().cloned().unwrap_or_default();
    let import_rows: Vec<ImportRow> = raw_rows
        .iter()
        .enumerate()
        .map(|(index, cells)| {
            let cells = cells.as_array().cloned().unwrap_or_default();
            let values = columns
                .iter()
                .map(|(key, i)| {
                    let v = cells
                        .get(*i)
                        .and_then(|c| c.as_str())
                        .unwrap_or("")
                        .to_string();
                    (key.clone(), v)
                })
                .collect();
            ImportRow {
                row: (index as u32) + 2,
                values,
            }
        })
        .collect();

    let runner = state
        .runners
        .get(&body.profile)
        .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "imports.unknownProfile"))?;

    let mappings_json = serde_json::to_value(&body.mappings).unwrap_or_else(|_| json!({}));
    import_lookups::assert_mappings(&state.auth.db.pool, &mappings_json).await?;

    let remembered = import_lookups::active_remembered(&state.auth.db.pool, "core.import_mapping").await?;
    let file_name: String = upload.get("file_name");

    let result = runner
        .run(
            &state.auth.db.pool,
            import_rows,
            ImportRunInput {
                dry_run,
                options: body.options,
                mappings: body.mappings,
                demo_data: body.demo_data.unwrap_or(false),
                user: user.clone(),
                source: ImportSource::core(),
                remembered: Some(remembered),
                events: crate::events::EventContext::from(&state.auth),
            },
        )
        .await
        .map_err(|(status, code)| ForgaError::new(status, code))?;

    if !dry_run {
        import_lookups::remember_core_mappings(&state.auth.db.pool, &user, &body.profile, &result.used).await?;
        let mut details = json!({
            "profile": body.profile,
            "source": { "module": "core" },
            "fileName": file_name,
            "counts": result.to_json().get("counts").cloned().unwrap_or(json!({})),
        });
        if body.demo_data.unwrap_or(false) {
            details["demoData"] = json!(true);
        }
        audit(&state.auth.db.pool, &user, "imports.applied", details).await?;
        sqlx::query(r#"delete from core.import_upload where id = $1"#)
            .bind(upload_id)
            .execute(&state.auth.db.pool)
            .await?;
    }

    Ok(Json(result.to_json()))
}
