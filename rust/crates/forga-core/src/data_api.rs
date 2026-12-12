//! Global search / codes / export HTTP (Nest `data/data.ts`).
//!
//! Modules register sources via [`register_search`], [`register_code`], [`register_export`].

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::access_log::{self, CORE_EXPORT_AREA};
use crate::auth::{AuthState, AuthedUser};
use crate::error::{ApiResult, ForgaError};
use crate::guard::{require_permission, require_user};

/// Nest `searchWords`: whitespace / `,` / `;`, at most 8.
pub fn search_words(query: &str) -> Vec<String> {
    query
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .take(8)
        .map(str::to_string)
        .collect()
}

/// Nest `likeWord`: `ILIKE` pattern with `%`/`_`/`\` escaped.
pub fn like_word(word: &str) -> String {
    let mut escaped = String::with_capacity(word.len() + 2);
    escaped.push('%');
    for c in word.chars() {
        if matches!(c, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped.push('%');
    escaped
}

/// Nest `wordsWhere` in memory: every word must appear in **at least one** field
/// (case-insensitive substring), fields checked separately (not joined). Empty query
/// matches everything (Nest returns `null` = no filter). Field order is irrelevant.
pub fn matches_words<'a, I, S>(query: &str, fields: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str> + 'a,
{
    let words = search_words(query);
    if words.is_empty() {
        return true;
    }
    let lowered: Vec<String> = fields
        .into_iter()
        .map(|f| f.as_ref().to_lowercase())
        .filter(|f| !f.is_empty())
        .collect();
    words.iter().all(|word| {
        let needle = word.to_lowercase();
        lowered.iter().any(|field| field.contains(&needle))
    })
}

/// SQL fragment for Nest MikroORM `wordsWhere`: AND across words, OR across column
/// expressions via `ILIKE … ESCAPE '\'`. Empty query or empty columns → `None`
/// (no condition, same as Nest `null`).
///
/// `column_exprs` are raw SQL identifiers/expressions (`first_name`,
/// `(location->>'street')`, …). `start_param` is the next `$N` index (1-based).
/// Each word reuses one bind across the OR group; bind [`WordsWhereSql::likes`]
/// once per word in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordsWhereSql {
    /// Parenthesized boolean expression (no leading `AND`/`WHERE`).
    pub sql: String,
    /// `like_word` patterns, one per search word (bind in order starting at `start_param`).
    pub likes: Vec<String>,
    /// First `$N` used; `start_param + likes.len()` is the next free index.
    pub start_param: usize,
}

impl WordsWhereSql {
    /// Next free `$N` after this fragment's binds.
    pub fn next_param(&self) -> usize {
        self.start_param + self.likes.len()
    }
}

/// Nest `wordsWhere` as a PostgreSQL boolean expression.
pub fn words_where_sql(query: &str, column_exprs: &[&str], start_param: usize) -> Option<WordsWhereSql> {
    let words = search_words(query);
    if words.is_empty() || column_exprs.is_empty() {
        return None;
    }
    let likes: Vec<String> = words.iter().map(|w| like_word(w)).collect();
    let mut parts = Vec::with_capacity(likes.len());
    for (i, _) in likes.iter().enumerate() {
        let p = start_param + i;
        let or_cols: Vec<String> = column_exprs
            .iter()
            .map(|col| format!("{col} ilike ${p} escape '\\'"))
            .collect();
        parts.push(format!("({})", or_cols.join(" or ")));
    }
    Some(WordsWhereSql {
        sql: format!("({})", parts.join(" and ")),
        likes,
        start_param,
    })
}

const EXPORT_PERMISSION: &str = "core.data.export";

type HitsFuture = Pin<Box<dyn Future<Output = Vec<Value>> + Send>>;
type HitsFn = Arc<dyn Fn(AuthState, AuthedUser, String) -> HitsFuture + Send + Sync>;
type ExportAllFuture = Pin<Box<dyn Future<Output = ApiResult<Value>> + Send>>;
type ExportAllFn = Arc<dyn Fn(AuthState, AuthedUser) -> ExportAllFuture + Send + Sync>;
type ExportPersonFuture = Pin<Box<dyn Future<Output = ApiResult<Value>> + Send>>;
type ExportPersonFn = Arc<dyn Fn(AuthState, String) -> ExportPersonFuture + Send + Sync>;

struct SearchSource {
    module: String,
    source: HitsFn,
}

struct CodeSource {
    module: String,
    source: HitsFn,
}

struct ExportSource {
    all: ExportAllFn,
    person: Option<ExportPersonFn>,
}

fn search_reg() -> &'static RwLock<Vec<SearchSource>> {
    static R: OnceLock<RwLock<Vec<SearchSource>>> = OnceLock::new();
    R.get_or_init(|| RwLock::new(Vec::new()))
}

fn code_reg() -> &'static RwLock<Vec<CodeSource>> {
    static R: OnceLock<RwLock<Vec<CodeSource>>> = OnceLock::new();
    R.get_or_init(|| RwLock::new(Vec::new()))
}

fn export_reg() -> &'static RwLock<HashMap<String, ExportSource>> {
    static R: OnceLock<RwLock<HashMap<String, ExportSource>>> = OnceLock::new();
    R.get_or_init(|| RwLock::new(HashMap::new()))
}

fn can_anything_in(user: &AuthedUser, module: &str) -> bool {
    let prefix = format!("{module}.");
    user.permissions.keys().any(|p| p.starts_with(&prefix))
        || user.locked_permissions.keys().any(|p| p.starts_with(&prefix))
}

/// Nest `SearchRegistry.register`.
pub fn register_search<F, Fut>(module: &str, source: F)
where
    F: Fn(AuthState, AuthedUser, String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Vec<Value>> + Send + 'static,
{
    if let Ok(mut reg) = search_reg().write() {
        reg.push(SearchSource {
            module: module.to_string(),
            source: Arc::new(move |auth, user, q| Box::pin(source(auth, user, q))),
        });
    }
}

/// Nest `CodeRegistry.register`.
pub fn register_code<F, Fut>(module: &str, source: F)
where
    F: Fn(AuthState, AuthedUser, String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Vec<Value>> + Send + 'static,
{
    if let Ok(mut reg) = code_reg().write() {
        reg.push(CodeSource {
            module: module.to_string(),
            source: Arc::new(move |auth, user, q| Box::pin(source(auth, user, q))),
        });
    }
}

/// Nest `ExportRegistry.register` (module dump; optional person Art. 15 JSON).
pub fn register_export_all<FA, FutA>(module: &str, all: FA)
where
    FA: Fn(AuthState, AuthedUser) -> FutA + Send + Sync + 'static,
    FutA: Future<Output = ApiResult<Value>> + Send + 'static,
{
    if let Ok(mut reg) = export_reg().write() {
        reg.insert(
            module.to_string(),
            ExportSource {
                all: Arc::new(move |auth, user| Box::pin(all(auth, user))),
                person: None,
            },
        );
    }
}

/// Nest `ExportRegistry.register` with person exporter.
pub fn register_export_with_person<FA, FutA, FP, FutP>(module: &str, all: FA, person: FP)
where
    FA: Fn(AuthState, AuthedUser) -> FutA + Send + Sync + 'static,
    FutA: Future<Output = ApiResult<Value>> + Send + 'static,
    FP: Fn(AuthState, String) -> FutP + Send + Sync + 'static,
    FutP: Future<Output = ApiResult<Value>> + Send + 'static,
{
    let person = Arc::new(person);
    if let Ok(mut reg) = export_reg().write() {
        reg.insert(
            module.to_string(),
            ExportSource {
                all: Arc::new(move |auth, user| Box::pin(all(auth, user))),
                person: Some(Arc::new(move |auth: AuthState, id: String| {
                    let person = person.clone();
                    Box::pin(async move { person(auth, id).await })
                })),
            },
        );
    }
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/search", get(search))
        .route("/api/core/codes", get(codes))
        .route("/api/core/codes/modules", get(code_modules))
        .route("/api/core/export", get(export_modules))
        // Person export before `:module` so `person` is not captured as a module id.
        .route("/api/core/export/person/{person_id}", get(export_person))
        .route("/api/core/export/{module}", get(export_module))
        .with_state(auth)
}

#[derive(Debug, Deserialize)]
struct Q {
    q: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CodeQ {
    code: Option<String>,
}

async fn search(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<Q>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let q = query.q.unwrap_or_default().trim().to_string();
    if q.chars().count() < 2 {
        return Ok(Json(json!([])));
    }
    let sources: Vec<_> = search_reg()
        .read()
        .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?
        .iter()
        .filter(|s| can_anything_in(&user, &s.module))
        .map(|s| (s.source.clone(), s.module.clone()))
        .collect();
    let mut hits = Vec::new();
    for (source, _) in sources {
        hits.extend(source(auth.clone(), user.clone(), q.clone()).await);
    }
    // Nest `SearchRegistry` + `ProcessingRestrictions`: Art. 18 hits never show while privacy is active.
    let person_ids: Vec<String> = hits
        .iter()
        .filter_map(|h| h.get("personId").and_then(Value::as_str).map(str::to_string))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let restricted: HashSet<String> =
        crate::privacy::restricted_ids(&auth.db.pool, Some(&person_ids))
            .await
            .unwrap_or_else(crate::error::log_default);
    let hits: Vec<Value> = hits
        .into_iter()
        .filter(|h| {
            h.get("personId")
                .and_then(Value::as_str)
                .map(|id| !restricted.contains(id))
                .unwrap_or(true)
        })
        .collect();
    Ok(Json(Value::Array(hits)))
}

async fn codes(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<CodeQ>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let value = query
        .code
        .unwrap_or_default()
        .trim()
        .chars()
        .take(500)
        .collect::<String>();
    if value.is_empty() {
        return Ok(Json(json!([])));
    }
    let sources: Vec<_> = code_reg()
        .read()
        .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?
        .iter()
        .filter(|s| can_anything_in(&user, &s.module))
        .map(|s| s.source.clone())
        .collect();
    let mut hits = Vec::new();
    for source in sources {
        hits.extend(source(auth.clone(), user.clone(), value.clone()).await);
    }
    Ok(Json(Value::Array(hits)))
}

async fn code_modules(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let mut modules: Vec<String> = code_reg()
        .read()
        .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?
        .iter()
        .filter(|s| can_anything_in(&user, &s.module))
        .map(|s| s.module.clone())
        .collect();
    modules.sort_by_key(|m| (nest_order(m, CODE_MODULE_ORDER), m.clone()));
    modules.dedup();
    Ok(Json(json!(modules)))
}

/// Registration order of the Nest registries (module load order): the shell shows the lists in this order.
const EXPORT_MODULE_ORDER: &[&str] = &[
    "core", "masterdata", "incidents", "training", "respiratory-protection", "compensation", "equipment", "clothing",
    "duty-officer", "cost-recovery", "promotions", "mp-feuer", "privacy",
];
const CODE_MODULE_ORDER: &[&str] = &["equipment", "clothing"];

fn nest_order(module: &str, order: &[&str]) -> usize {
    order.iter().position(|m| *m == module).unwrap_or(order.len())
}

async fn export_modules(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, EXPORT_PERMISSION).await?;
    let mut keys: Vec<String> = export_reg()
        .read()
        .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?
        .keys()
        .cloned()
        .collect();
    keys.sort_by_key(|m| (nest_order(m, EXPORT_MODULE_ORDER), m.clone()));
    Ok(Json(json!(keys)))
}

async fn export_module(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(module): Path<String>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, EXPORT_PERMISSION).await?;
    let source = {
        let reg = export_reg()
            .read()
            .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?;
        reg.get(&module).map(|s| s.all.clone())
    };
    let Some(all) = source else {
        return Err(ForgaError::not_found());
    };
    let exported_at = Utc::now();
    let data = all(auth.clone(), user.clone()).await?;
    let body = json!({
        "format": "forga.export",
        "version": 1,
        "module": module,
        "exportedAt": exported_at.to_rfc3339_opts(SecondsFormat::Millis, true),
        "data": data,
    });
    auth.audit(
        "data.exported",
        json!({ "module": module }),
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    // Nest `AccessLog.record(user, [null], 'core.export')` — all persons at once.
    access_log::record(&auth.db.pool, &user, &[None], CORE_EXPORT_AREA).await;
    let bytes = serde_json::to_vec_pretty(&body).unwrap_or_default();
    let filename = format!(
        "forga-{}-{}.json",
        module,
        exported_at.format("%Y-%m-%d")
    );
    Ok(json_download(bytes, &filename))
}

async fn export_person(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(person_id): Path<String>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, EXPORT_PERMISSION).await?;
    if Uuid::parse_str(&person_id).is_err() {
        return Err(ForgaError::bad_request("data.invalidPersonId"));
    }
    match sqlx::query_scalar::<_, Uuid>(
        r#"select id from masterdata.person where id = $1::uuid"#,
    )
    .bind(&person_id)
    .fetch_optional(&auth.db.pool)
    .await
    {
        Ok(None) => {
            return Err(ForgaError::new(StatusCode::NOT_FOUND, "data.unknownPerson"));
        }
        Ok(Some(_)) => {}
        // Masterdata schema not present: Nest skips the check when organization is unavailable.
        Err(_) => {}
    }

    let sources: Vec<(String, Option<ExportPersonFn>)> = export_reg()
        .read()
        .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?
        .iter()
        .map(|(m, s)| (m.clone(), s.person.clone()))
        .collect();
    let mut data = serde_json::Map::new();
    for (module, person) in sources {
        if let Some(person) = person {
            data.insert(module, person(auth.clone(), person_id.clone()).await?);
        }
    }
    let body = json!({
        "format": "forga.person",
        "version": 1,
        "personId": person_id,
        "exportedAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "data": data,
    });
    auth.audit(
        "data.person-exported",
        json!({ "personId": person_id }),
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    // Nest `AccessLog.record(user, [personId], 'core.export')`.
    access_log::record(
        &auth.db.pool,
        &user,
        &[Some(person_id.as_str())],
        CORE_EXPORT_AREA,
    )
    .await;
    let bytes = serde_json::to_vec_pretty(&body).unwrap_or_default();
    let filename = format!("forga-auskunft-{person_id}.json");
    Ok(json_download(bytes, &filename))
}

fn json_download(bytes: Vec<u8>, filename: &str) -> Response {
    let mut response = Response::new(axum::body::Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        response.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    response
}

/// Nest `wrap(entity).toObject()` shape from a `to_jsonb(row)` value: camelCase keys, optional FK renames
/// (`personId` → `person` for MikroORM ManyToOne), skipped hidden properties, timestamps as ISO with millis/`Z`.
pub fn nest_row(row: Value, renames: &[(&str, &str)], skip: &[&str]) -> Value {
    let Value::Object(map) = row else {
        return normalize_export_value(row);
    };
    let mut out = serde_json::Map::new();
    for (column, value) in map {
        let mut name = crate::history::camel_case(&column);
        if let Some((_, to)) = renames.iter().find(|(from, _)| *from == name) {
            name = (*to).to_string();
        }
        if skip.contains(&name.as_str()) {
            continue;
        }
        out.insert(name, normalize_export_value(value));
    }
    Value::Object(out)
}

fn normalize_export_value(value: Value) -> Value {
    match value {
        Value::String(text) => {
            // Postgres timestamptz / Nest `Date.toISOString()` → always millis + `Z`.
            if looks_like_pg_timestamp(&text) {
                if let Some(iso) = to_iso_millis_z(&text) {
                    return Value::String(iso);
                }
            }
            Value::String(text)
        }
        Value::Array(items) => {
            Value::Array(items.into_iter().map(normalize_export_value).collect())
        }
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, normalize_export_value(v)))
                .collect(),
        ),
        other => other,
    }
}

fn to_iso_millis_z(text: &str) -> Option<String> {
    let mut candidate = text.replacen(' ', "T", 1);
    // Postgres may emit `+00` / `-05` without minutes.
    if candidate.len() >= 3 {
        let tail = &candidate[candidate.len() - 3..];
        if (tail.starts_with('+') || tail.starts_with('-'))
            && tail.as_bytes()[1].is_ascii_digit()
            && tail.as_bytes()[2].is_ascii_digit()
        {
            candidate.push_str(":00");
        }
    }
    chrono::DateTime::parse_from_rfc3339(&candidate)
        .ok()
        .map(|parsed| {
            parsed
                .with_timezone(&Utc)
                .to_rfc3339_opts(SecondsFormat::Millis, true)
        })
}

fn looks_like_pg_timestamp(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 19
        && bytes.get(4) == Some(&b'-')
        && bytes.get(7) == Some(&b'-')
        && (bytes.get(10) == Some(&b'T') || bytes.get(10) == Some(&b' '))
        && bytes[..4].iter().all(u8::is_ascii_digit)
}

fn assert_safe_table(table: &str) {
    debug_assert!(
        table
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '"'),
        "table is interpolated into SQL"
    );
}

/// Full table dump as Nest entity objects (`select to_jsonb(t) from schema.table t`).
pub async fn dump_table(
    pool: &sqlx::PgPool,
    table: &str,
    renames: &[(&str, &str)],
    skip: &[&str],
) -> ApiResult<Vec<Value>> {
    assert_safe_table(table);
    let sql = format!("select to_jsonb(t) from {table} t");
    let rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str())).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|r| nest_row(r, renames, skip))
        .collect())
}

/// Rows matching `where_sql` with a single `$1` bind (typically a person id).
pub async fn dump_where(
    pool: &sqlx::PgPool,
    table: &str,
    where_sql: &str,
    bind: &str,
    renames: &[(&str, &str)],
    skip: &[&str],
) -> ApiResult<Vec<Value>> {
    assert_safe_table(table);
    debug_assert!(
        where_sql.contains("$1"),
        "where_sql must bind $1"
    );
    let sql = format!("select to_jsonb(t) from {table} t where {where_sql}");
    let rows: Vec<Value> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str())).bind(bind).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|r| nest_row(r, renames, skip))
        .collect())
}

/// Convenience: filter on `person_id = $1::uuid` (or text column).
pub async fn dump_by_person(
    pool: &sqlx::PgPool,
    table: &str,
    person_id: &str,
    renames: &[(&str, &str)],
    skip: &[&str],
) -> ApiResult<Vec<Value>> {
    dump_where(
        pool,
        table,
        "t.person_id::text = $1",
        person_id,
        renames,
        skip,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_anything_in_counts_held_permissions_of_the_module() {
        let mut user = crate::access::tests_support_user();
        assert!(!can_anything_in(&user, "masterdata"));
        user.permissions.insert("masterdata.persons.read".into(), json!("brigade"));
        assert!(can_anything_in(&user, "masterdata"));
        assert!(!can_anything_in(&user, "incidents"));
        user.locked_permissions.insert("incidents.injuries.read".into(), json!(["a"]));
        assert!(can_anything_in(&user, "incidents"));
        // `masterdata` must not match a module that merely starts with the same letters.
        assert!(!can_anything_in(&user, "master"));
    }

    #[test]
    fn search_words_splits_names_in_any_order() {
        assert_eq!(search_words("Funke, Felix"), vec!["Funke", "Felix"]);
        assert_eq!(search_words("  Felix   Funke "), vec!["Felix", "Funke"]);
        assert_eq!(search_words("a;b,c d"), vec!["a", "b", "c", "d"]);
        assert!(search_words(" , ; ").is_empty());
        assert_eq!(
            search_words("1 2 3 4 5 6 7 8 9 10").len(),
            8,
            "Nest caps at 8 words"
        );
    }

    #[test]
    fn like_word_escapes_wildcards() {
        assert_eq!(like_word(r"50%_a\b"), r"%50\%\_a\\b%");
    }

    #[test]
    fn matches_words_requires_every_word_in_some_field() {
        assert!(matches_words("Funke, Felix", ["Felix", "Funke"]));
        assert!(matches_words("Funke, Felix", ["Funke", "Felix Mustermann"]));
        assert!(!matches_words("Funke, Felix", ["Funke", "Max"]));
        assert!(matches_words("", ["name"]), "empty query = no filter");
        // Per-field OR (Nest ILIKE), not a joined haystack spanning boundaries.
        assert!(!matches_words("xc", ["abx", "cde"]));
        assert!(matches_words("x c", ["abx", "cde"]));
        // Personnel number as extra field (persons search with full read).
        assert!(matches_words("4711", ["Anna", "Schmidt", "P-4711"]));
        assert!(!matches_words("4711", ["Anna", "Schmidt"]));
    }

    #[test]
    fn words_where_sql_and_across_words_or_across_columns() {
        assert!(words_where_sql("", &["name"], 1).is_none());
        assert!(words_where_sql("x", &[], 1).is_none());
        let frag = words_where_sql("Funke, Felix", &["first_name", "last_name"], 2).unwrap();
        assert_eq!(frag.start_param, 2);
        assert_eq!(frag.next_param(), 4);
        assert_eq!(frag.likes, vec![like_word("Funke"), like_word("Felix")]);
        let compact = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
        assert_eq!(
            compact(&frag.sql),
            compact(
                "((first_name ilike $2 escape '\\' or last_name ilike $2 escape '\\') and \
                  (first_name ilike $3 escape '\\' or last_name ilike $3 escape '\\'))"
            )
        );
        let json = words_where_sql("x", &["dispatch_number", "(location->>'street')"], 1).unwrap();
        assert!(json.sql.contains("(location->>'street') ilike $1 escape '\\'"));
        assert!(json.sql.contains("dispatch_number ilike $1 escape '\\'"));
    }

    #[test]
    fn nest_row_renames_fk_and_normalizes_timestamps() {
        let row = json!({
            "id": "a1",
            "person_id": "p1",
            "department_id": "d1",
            "code_hash": "secret",
            "created_at": "2026-11-24T10:04:37.332123+01:00",
            "note": "keep",
            "nested": { "at": "2026-01-02T03:04:05.006Z" },
        });
        let out = nest_row(
            row,
            &[("personId", "person"), ("departmentId", "department")],
            &["codeHash"],
        );
        assert_eq!(out.get("person"), Some(&json!("p1")));
        assert_eq!(out.get("department"), Some(&json!("d1")));
        assert!(out.get("personId").is_none());
        assert!(out.get("codeHash").is_none());
        assert_eq!(
            out.get("createdAt"),
            Some(&json!("2026-11-24T09:04:37.332Z"))
        );
        assert_eq!(
            out.pointer("/nested/at"),
            Some(&json!("2026-01-02T03:04:05.006Z"))
        );
        assert_eq!(out.get("note"), Some(&json!("keep")));
    }

    #[test]
    fn nest_row_accepts_space_separated_pg_timestamps() {
        let row = json!({ "locked_at": "2026-06-30 22:00:00+00" });
        let out = nest_row(row, &[], &[]);
        assert_eq!(
            out.get("lockedAt"),
            Some(&json!("2026-06-30T22:00:00.000Z"))
        );
    }

    #[test]
    fn nest_row_keeps_calendar_dates() {
        let row = json!({ "starts_on": "2026-07-01" });
        let out = nest_row(row, &[], &[]);
        assert_eq!(out.get("startsOn"), Some(&json!("2026-07-01")));
    }
}
