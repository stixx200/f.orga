//! Nest `ListsController` + `ListRegistry` scaffold.
//!
//! Modules register list definitions via [`register_list`]. Until a module registers row providers,
//! `GET /api/core/lists/:id` returns 404 for that id. `GET /api/core/lists` only shows registered lists
//! the user may hold.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::{AuthState, AuthedUser};
use crate::error::{ApiResult, ForgaError};
use crate::guard::require_user;
use crate::list_names;
use crate::permissions_catalog;

/// Nest `LIST_PURPOSE_OTHER`: free-text purpose when an export needs one.
pub const LIST_PURPOSE_OTHER: &str = "other";

/// Nest `PURPOSE_REQUIRED_DATA`: contact / sensitive / health need a purpose on export.
const PURPOSE_REQUIRED_KINDS: &[&str] = &["contact", "sensitive", "health"];

/// Nest `ListParameter` metadata for `GET /api/core/lists` (choices stay server-side).
#[derive(Debug, Clone)]
pub struct ListParamDef {
    pub key: String,
    pub label: Value,
    pub param_type: String,
    pub required: bool,
    pub options: Option<Value>,
}

/// Nest `ListPurpose` (+ optional permission for L11 contact purposes).
#[derive(Debug, Clone)]
pub struct ListPurposeDef {
    pub key: String,
    pub label: Value,
    pub description: Option<Value>,
    pub columns: Option<Vec<String>>,
    pub permission: Option<String>,
}

/// Nest `ListInfo` fields the shell needs for the picker.
#[derive(Debug, Clone)]
pub struct ListMeta {
    pub id: String,
    pub module: String,
    pub name: Value,
    pub description: Option<Value>,
    pub permission: String,
    pub formats: Vec<String>,
    /// Nest `personalData`: `names` / `contact` / `sensitive` / `health`, or none.
    pub personal_data_kind: Option<String>,
    pub signature_column: bool,
    pub orientation: String,
    pub parameters: Vec<ListParamDef>,
    pub purposes: Vec<ListPurposeDef>,
    /// Parameters the schema requires although the template does not mark them (not shown in the catalog).
    pub schema_required: Vec<String>,
}

impl ListMeta {
    pub fn with_schema_required(mut self, keys: &[&str]) -> Self {
        self.schema_required = keys.iter().map(|k| (*k).to_string()).collect();
        self
    }

    pub fn with_description(mut self, de: &str, en: &str) -> Self {
        self.description = Some(json!({ "de": de, "en": en }));
        self
    }

    pub fn with_personal_data_kind(mut self, kind: &str) -> Self {
        self.personal_data_kind = Some(kind.to_string());
        self
    }

    pub fn with_signature_column(mut self) -> Self {
        self.signature_column = true;
        self
    }

    pub fn with_orientation(mut self, orientation: &str) -> Self {
        self.orientation = orientation.to_string();
        self
    }

    pub fn with_parameters(mut self, parameters: Vec<ListParamDef>) -> Self {
        self.parameters = parameters;
        self
    }

    pub fn with_purposes(mut self, purposes: Vec<ListPurposeDef>) -> Self {
        self.purposes = purposes;
        self
    }

    fn personal_data_flag(&self) -> bool {
        self.personal_data_kind.is_some()
    }

    fn purpose_required(&self) -> bool {
        self.personal_data_kind
            .as_deref()
            .is_some_and(|k| PURPOSE_REQUIRED_KINDS.contains(&k))
    }
}

const DEFAULT_FORMATS: &[&str] = &["csv", "pdf", "xlsx"];

/// Builds [`ListMeta`] from the static Nest list-name catalog.
///
/// `personal_data`: when true, defaults to Nest kind `names` (no export purpose required). Use
/// [`ListMeta::with_personal_data_kind`] for `contact` / `sensitive` / `health`.
pub fn meta_from_catalog(id: &str, permission: &str, personal_data: bool) -> Option<ListMeta> {
    let (de, en) = list_names::list_display_name(id)?;
    let module = id.split('.').next().unwrap_or(id).to_string();
    Some(ListMeta {
        id: id.to_string(),
        module,
        name: json!({ "de": de, "en": en }),
        description: None,
        permission: permission.to_string(),
        formats: DEFAULT_FORMATS.iter().map(|s| (*s).to_string()).collect(),
        personal_data_kind: personal_data.then(|| "names".to_string()),
        signature_column: false,
        orientation: "portrait".into(),
        parameters: Vec::new(),
        purposes: Vec::new(),
        schema_required: Vec::new(),
    })
}

/// Nest-style list parameter (`department`, `date`, `year`, `text`, `select`, `boolean`, `person`, `choice`).
pub fn list_param(key: &str, de: &str, en: &str, param_type: &str) -> ListParamDef {
    ListParamDef {
        key: key.to_string(),
        label: json!({ "de": de, "en": en }),
        param_type: param_type.to_string(),
        required: false,
        options: None,
    }
}

/// Required variant of [`list_param`].
pub fn list_param_required(key: &str, de: &str, en: &str, param_type: &str) -> ListParamDef {
    let mut p = list_param(key, de, en, param_type);
    p.required = true;
    p
}

/// `select` parameter with static localized options `[(value, de, en), …]`.
pub fn list_param_select(key: &str, de: &str, en: &str, options: &[(&str, &str, &str)]) -> ListParamDef {
    let mut p = list_param(key, de, en, "select");
    p.options = Some(Value::Array(
        options
            .iter()
            .map(|(value, ode, oen)| json!({ "value": value, "label": { "de": ode, "en": oen } }))
            .collect(),
    ));
    p
}

/// Nest list purpose with optional column filter (L11) and permission gate.
pub fn list_purpose(key: &str, de: &str, en: &str, columns: Option<&[&str]>, permission: Option<&str>) -> ListPurposeDef {
    ListPurposeDef {
        key: key.to_string(),
        label: json!({ "de": de, "en": en }),
        description: None,
        columns: columns.map(|c| c.iter().map(|s| (*s).to_string()).collect()),
        permission: permission.map(str::to_string),
    }
}

/// Helper for Nest-style column definitions.
pub fn list_column(key: &str, de: &str, en: &str, width: Option<f64>, align: Option<&str>) -> Value {
    let mut obj = json!({ "key": key, "label": { "de": de, "en": en } });
    if let Some(w) = width {
        obj.as_object_mut().unwrap().insert("width".into(), json!(w));
    }
    if let Some(a) = align {
        obj.as_object_mut().unwrap().insert("align".into(), json!(a));
    }
    obj
}

/// Localized title of a list name object.
pub fn list_title(name: &Value, language: &str) -> String {
    name.get(language)
        .and_then(Value::as_str)
        .or_else(|| name.get("de").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

type RowsFuture = Pin<Box<dyn Future<Output = ApiResult<ListData>> + Send>>;
type RowsFn = Arc<dyn Fn(AuthState, AuthedUser, Value, String, Option<String>) -> RowsFuture + Send + Sync>;

type OptionsFuture = Pin<Box<dyn Future<Output = ApiResult<Value>> + Send>>;
type OptionsFn = Arc<dyn Fn(AuthState, AuthedUser, String, String) -> OptionsFuture + Send + Sync>;

/// Nest `ListParameterDefinition` kinds that hit `GET …/parameters/:key/options`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListParamKind {
    Person,
    Choice,
}

struct ParamEntry {
    kind: ListParamKind,
    /// Custom choices (Nest `choices`); when `None` and kind is `Person`, default person search runs.
    choices: Option<OptionsFn>,
}

struct Entry {
    meta: ListMeta,
    rows: RowsFn,
    /// Options callbacks for `person` / `choice` parameters.
    parameters: HashMap<String, ParamEntry>,
}

const MAX_OPTIONS: usize = 50;

/// Nest `ListData`.
#[derive(Debug, Clone)]
pub struct ListData {
    pub title: String,
    pub subtitle: Option<String>,
    pub columns: Value,
    pub rows: Value,
    pub personal_data: bool,
    pub purpose: Option<String>,
    pub person_ids: Option<Vec<String>>,
}

struct ChosenPurpose {
    key: String,
    text: String,
    /// Nest audit `purposeNote` for `other`; otherwise absent.
    note: Option<String>,
    columns: Option<Vec<String>>,
}

fn registry() -> &'static RwLock<HashMap<String, Entry>> {
    static REG: OnceLock<RwLock<HashMap<String, Entry>>> = OnceLock::new();
    REG.get_or_init(|| RwLock::new(HashMap::new()))
}

fn empty_meta(list_id: &str) -> ListMeta {
    ListMeta {
        id: list_id.to_string(),
        module: list_id.split('.').next().unwrap_or(list_id).to_string(),
        name: json!({}),
        description: None,
        permission: String::new(),
        formats: DEFAULT_FORMATS.iter().map(|s| (*s).to_string()).collect(),
        personal_data_kind: None,
        signature_column: false,
        orientation: "portrait".into(),
        parameters: Vec::new(),
        purposes: Vec::new(),
        schema_required: Vec::new(),
    }
}

/// Registers a list template (Nest `ListRegistry.register`).
pub fn register_list<F, Fut>(meta: ListMeta, rows: F)
where
    F: Fn(AuthState, AuthedUser, Value, String, Option<String>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ApiResult<ListData>> + Send + 'static,
{
    if let Ok(mut map) = registry().write() {
        let id = meta.id.clone();
        let mut parameters = map.remove(&id).map(|e| e.parameters).unwrap_or_default();
        // Ensure person/choice parameters from ListInfo have option slots (default person search when unset).
        for p in &meta.parameters {
            if matches!(p.param_type.as_str(), "person" | "choice") {
                parameters.entry(p.key.clone()).or_insert_with(|| ParamEntry {
                    kind: if p.param_type == "person" {
                        ListParamKind::Person
                    } else {
                        ListParamKind::Choice
                    },
                    choices: None,
                });
            }
        }
        map.insert(
            id,
            Entry {
                meta,
                rows: Arc::new(move |auth, user, params, language, purpose| {
                    Box::pin(rows(auth, user, params, language, purpose))
                }),
                parameters,
            },
        );
    }
}

fn ensure_list_slot<'a>(map: &'a mut HashMap<String, Entry>, list_id: &str) -> &'a mut Entry {
    map.entry(list_id.to_string()).or_insert_with(|| Entry {
        meta: empty_meta(list_id),
        rows: Arc::new(|_a, _u, _p, _l, _pur| Box::pin(async { Err(ForgaError::not_found()) })),
        parameters: HashMap::new(),
    })
}

/// Registers a Nest `type: 'person'` parameter (default masterdata person search, `q` length ≥ 2).
pub fn register_person_parameter(list_id: &str, key: &str) {
    if let Ok(mut map) = registry().write() {
        ensure_list_slot(&mut map, list_id).parameters.insert(
            key.to_string(),
            ParamEntry {
                kind: ListParamKind::Person,
                choices: None,
            },
        );
    }
}

/// Registers a Nest `type: 'choice'` (or `person` with custom `choices`) options provider.
pub fn register_choice_parameter<F, Fut>(list_id: &str, key: &str, choices: F)
where
    F: Fn(AuthState, AuthedUser, String, String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ApiResult<Value>> + Send + 'static,
{
    register_choice_parameter_kind(list_id, key, ListParamKind::Choice, choices);
}

/// Like [`register_choice_parameter`], but keeps kind `Person` (Nest person + custom search).
pub fn register_person_parameter_with_choices<F, Fut>(list_id: &str, key: &str, choices: F)
where
    F: Fn(AuthState, AuthedUser, String, String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ApiResult<Value>> + Send + 'static,
{
    register_choice_parameter_kind(list_id, key, ListParamKind::Person, choices);
}

fn register_choice_parameter_kind<F, Fut>(list_id: &str, key: &str, kind: ListParamKind, choices: F)
where
    F: Fn(AuthState, AuthedUser, String, String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ApiResult<Value>> + Send + 'static,
{
    let choices: OptionsFn = Arc::new(move |auth, user, query, language| {
        Box::pin(choices(auth, user, query, language))
    });
    if let Ok(mut map) = registry().write() {
        ensure_list_slot(&mut map, list_id).parameters.insert(
            key.to_string(),
            ParamEntry {
                kind,
                choices: Some(choices),
            },
        );
    }
}

fn holds(user: &AuthedUser, permission: &str) -> bool {
    user.permissions.contains_key(permission) || user.locked_permissions.contains_key(permission)
}

fn can(user: &AuthedUser, permission: &str) -> bool {
    user.permissions.contains_key(permission)
}

/// Descriptions of lists whose module code does not set one (taken from the Nest list definitions).
fn list_description(id: &str) -> Option<Value> {
    static DESCRIPTIONS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    DESCRIPTIONS
        .get_or_init(|| serde_json::from_str(include_str!("list_descriptions.json")).unwrap_or(Value::Null))
        .get(id)
        .cloned()
}

/// List IDs in the order of the Nest `ListRegistry` (module load order).
const NEST_LIST_ORDER: &[&str] = &[
    "masterdata.members",
    "masterdata.signatures",
    "masterdata.phones",
    "masterdata.complete",
    "masterdata.birthdays",
    "masterdata.jubilees",
    "masterdata.qualification-matrix",
    "masterdata.breathing-apparatus",
    "masterdata.probation",
    "masterdata.age-limits",
    "masterdata.strength",
    "masterdata.vehicles",
    "masterdata.course-nominations",
    "masterdata.course-year",
    "masterdata.driver-licenses",
    "masterdata.driver-license-checks",
    "incidents.open-reports",
    "incidents.incidents",
    "incidents.per-department",
    "incidents.hours-per-person",
    "training.schedule",
    "training.service-book",
    "training.participation",
    "training.participants",
    "training.signatures",
    "training.instructor-hours",
    "respiratory-protection.fitness",
    "respiratory-protection.examinations-due",
    "respiratory-protection.record",
    "respiratory-protection.minutes",
    "respiratory-protection.track-planning",
    "respiratory-protection.missing-this-year",
    "compensation.statement",
    "compensation.year-totals",
    "equipment.due",
    "equipment.inventory",
    "equipment.counts",
    "equipment.loading",
    "equipment.inspections",
    "equipment.inspection-report",
    "equipment.inspection-sheet",
    "equipment.defects",
    "equipment.retired",
    "equipment.stock",
    "clothing.issued",
    "clothing.due",
    "cost-recovery.without-notice",
    "cost-recovery.open",
    "cost-recovery.year",
    "cost-recovery.fire-alarms",
    "promotions.candidates",
    "promotions.list",
];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/lists", get(available))
        .route("/api/core/lists/{id}/parameters/{key}/options", get(options))
        .route("/api/core/lists/{id}", get(data))
        .route("/api/core/lists/{id}/export/{format}", get(export))
        .with_state(auth)
}

fn held_grant(user: &AuthedUser, permission: &str) -> Option<Value> {
    user.permissions
        .get(permission)
        .or_else(|| user.locked_permissions.get(permission))
        .cloned()
}

fn list_departments(user: &AuthedUser, permission: &str) -> Value {
    match held_grant(user, permission) {
        Some(Value::String(s)) if s == "brigade" => json!("brigade"),
        Some(Value::Array(ids)) => Value::Array(ids),
        Some(other) => other,
        None => json!([]),
    }
}

fn purposes_for(meta: &ListMeta, user: &AuthedUser) -> Vec<Value> {
    let mut out: Vec<Value> = meta
        .purposes
        .iter()
        .filter(|p| p.permission.as_ref().is_none_or(|perm| holds(user, perm)))
        .map(|p| {
            let mut obj = json!({
                "key": p.key,
                "label": p.label,
            });
            if let Some(desc) = &p.description {
                obj.as_object_mut().unwrap().insert("description".into(), desc.clone());
            }
            if let Some(cols) = &p.columns {
                obj.as_object_mut().unwrap().insert("columns".into(), json!(cols));
            }
            obj
        })
        .collect();
    if meta.purpose_required() {
        out.push(json!({
            "key": LIST_PURPOSE_OTHER,
            "label": {
                "de": "Anderer Zweck (bitte angeben)",
                "en": "Other purpose (please describe)"
            }
        }));
    }
    out
}

fn param_info(p: &ListParamDef) -> Value {
    let mut obj = json!({
        "key": p.key,
        "label": p.label,
        "type": p.param_type,
        "required": p.required,
    });
    if let Some(options) = &p.options {
        obj.as_object_mut().unwrap().insert("options".into(), options.clone());
    }
    obj
}

async fn available(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let map = registry()
        .read()
        .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?;
    let mut items: Vec<Value> = map
        .values()
        .filter(|e| holds(&user, &e.meta.permission))
        .map(|e| {
            let step_up = permissions_catalog::by_id(&e.meta.permission)
                .map(|p| p.step_up)
                .unwrap_or(false);
            let mut info = json!({
                "id": e.meta.id,
                "module": e.meta.module,
                "name": e.meta.name,
                "parameters": e.meta.parameters.iter().map(param_info).collect::<Vec<_>>(),
                "signatureColumn": e.meta.signature_column,
                "orientation": e.meta.orientation,
                "departments": list_departments(&user, &e.meta.permission),
                "stepUp": step_up,
                "personalData": e.meta.personal_data_kind,
                "purposes": purposes_for(&e.meta, &user),
                "purposeRequired": e.meta.purpose_required(),
            });
            // Nest leaves the key out when a list has no description.
            let description = e.meta.description.clone().filter(|d| !d.is_null()).or_else(|| list_description(&e.meta.id));
            if let Some(description) = description {
                info["description"] = description;
            }
            info
        })
        .collect();
    // Order of the Nest registry: module load order, then the order of the module's definitions.
    items.sort_by(|a, b| {
        let id = |v: &Value| v.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let rank = |id: &str| NEST_LIST_ORDER.iter().position(|x| *x == id).unwrap_or(usize::MAX);
        rank(&id(a)).cmp(&rank(&id(b))).then_with(|| id(a).cmp(&id(b)))
    });
    // When no module registered yet, expose catalog names so the UI still sees Nest list ids (data/export 404).
    if items.is_empty() {
        // Intentionally empty: unregistered lists must not appear as runnable.
        let _ = list_names::list_display_name("");
    }
    Ok(Json(Value::Array(items)))
}

#[derive(Debug, Deserialize)]
struct OptionsQuery {
    q: Option<String>,
}

async fn options(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, key)): Path<(String, String)>,
    Query(query): Query<OptionsQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let (permission, param) = {
        let map = registry()
            .read()
            .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?;
        let Some(entry) = map.get(&id) else {
            return Err(ForgaError::not_found());
        };
        let Some(param) = entry.parameters.get(&key) else {
            return Err(ForgaError::not_found());
        };
        (
            entry.meta.permission.clone(),
            ParamEntry {
                kind: param.kind,
                choices: param.choices.clone(),
            },
        )
    };
    if permission.is_empty() || !holds(&user, &permission) {
        return Err(ForgaError::not_found());
    }
    if !can(&user, &permission) {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled));
    }
    let q = query.q.unwrap_or_default().trim().chars().take(100).collect::<String>();
    let language = user_language(&user);
    if let Some(choices) = param.choices {
        let mut options = choices(auth, user, q, language).await?;
        if let Some(arr) = options.as_array_mut() {
            arr.truncate(MAX_OPTIONS);
        }
        return Ok(Json(options));
    }
    if param.kind != ListParamKind::Person || q.chars().count() < 2 {
        return Ok(Json(json!([])));
    }
    Ok(Json(default_person_options(&auth, &user, &q).await?))
}

fn user_language(user: &AuthedUser) -> String {
    if user.language == "en" {
        "en".into()
    } else {
        "de".into()
    }
}

/// Nest `OrganizationDirectory.searchPersons` → masterdata `persons.list` (visible + Art. 18).
async fn default_person_options(auth: &AuthState, user: &AuthedUser, query: &str) -> ApiResult<Value> {
    use crate::access::{grant, Grant};
    use sqlx::Row;

    let words: Vec<String> = query
        .split_whitespace()
        .filter(|w| !w.is_empty())
        .map(|w| w.to_lowercase())
        .collect();
    if words.is_empty() {
        return Ok(json!([]));
    }
    const READ: &str = "masterdata.persons.read";
    const DIRECTORY: &str = "masterdata.persons.directory";
    let read = grant(user, READ);
    let directory = grant(user, DIRECTORY);
    if read.is_none() && directory.is_none() {
        return Ok(json!([]));
    }
    let brigade = matches!(read, Some(Grant::Brigade)) || matches!(directory, Some(Grant::Brigade));
    // Expand department grants with parent→child coverage (Nest computeGrants + subDepartments).
    let parents: HashMap<String, Option<String>> = sqlx::query(
        r#"select id::text as id, parent_id::text as parent_id from masterdata.department"#,
    )
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .map(|r| (r.get("id"), r.get("parent_id")))
    .collect();
    let covers = |g: &Grant, dept: &str| -> bool {
        match g {
            Grant::Brigade => true,
            Grant::Departments(ids) => {
                let mut current = Some(dept.to_string());
                let mut seen = 0;
                while let Some(id) = current {
                    if ids.contains(&id) {
                        return true;
                    }
                    seen += 1;
                    if seen > 64 {
                        return false;
                    }
                    current = parents.get(&id).cloned().flatten();
                }
                false
            }
        }
    };
    let mut visible_depts: Vec<String> = Vec::new();
    if !brigade {
        for id in parents.keys() {
            let ok = read.as_ref().is_some_and(|g| covers(g, id))
                || directory.as_ref().is_some_and(|g| covers(g, id));
            if ok {
                visible_depts.push(id.clone());
            }
        }
        if visible_depts.is_empty() {
            return Ok(json!([]));
        }
    }
    // Nest includeLeft: true for list person pickers. Art. 18 only while privacy is active.
    let not_restricted = crate::privacy::not_restricted_sql(&auth.db.pool, "p.id::text").await;
    let sql = if brigade {
        format!(
            r#"select p.id::text as id, p.last_name, p.first_name, p.personnel_number,
                  coalesce((select array_agg(m.department_id::text)
                     from masterdata.membership m
                     where m.person_id = p.id
                       and m."from" <= current_date
                       and (m."to" is null or m."to" >= current_date)), '{{}}') as department_ids
           from masterdata.person p
           where p.anonymized_at is null
             {not_restricted}
           order by p.last_name, p.first_name
           limit 500"#
        )
    } else {
        format!(
            r#"select p.id::text as id, p.last_name, p.first_name, p.personnel_number,
                  coalesce((select array_agg(m.department_id::text)
                     from masterdata.membership m
                     where m.person_id = p.id
                       and m."from" <= current_date
                       and (m."to" is null or m."to" >= current_date)), '{{}}') as department_ids
           from masterdata.person p
           where p.anonymized_at is null
             {not_restricted}
             and (
               exists (
                 select 1 from masterdata.membership m
                 where m.person_id = p.id
                   and m.department_id::text = any($1)
                   and m."from" <= current_date
                   and (m."to" is null or m."to" >= current_date)
               )
               or (
                 p.status = 'left'
                 and exists (
                   select 1 from masterdata.membership m
                   where m.person_id = p.id and m.department_id::text = any($1)
                 )
               )
             )
           order by p.last_name, p.first_name
           limit 500"#
        )
    };
    let rows = if brigade {
        sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).fetch_all(&auth.db.pool).await?
    } else {
        sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(&visible_depts)
            .fetch_all(&auth.db.pool)
            .await?
    };
    let mut options = Vec::new();
    for r in rows {
        let last: String = r.get("last_name");
        let first: String = r.get("first_name");
        let number: Option<String> = r.get("personnel_number");
        let hay = format!(
            "{} {} {}",
            last.to_lowercase(),
            first.to_lowercase(),
            number.as_deref().unwrap_or("").to_lowercase()
        );
        if !words.iter().all(|w| hay.contains(w)) {
            continue;
        }
        let label = match &number {
            Some(n) if !n.is_empty() => format!("{last}, {first} ({n})"),
            _ => format!("{last}, {first}"),
        };
        options.push(json!({ "value": r.get::<String, _>("id"), "label": label }));
        if options.len() >= MAX_OPTIONS {
            break;
        }
    }
    Ok(Value::Array(options))
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    lang: Option<String>,
    purpose: Option<String>,
    #[serde(rename = "purposeNote")]
    purpose_note: Option<String>,
    #[serde(flatten)]
    params: HashMap<String, String>,
}

fn resolve_purpose(
    meta: &ListMeta,
    user: &AuthedUser,
    language: &str,
    key: Option<&str>,
    note: Option<&str>,
    exporting: bool,
) -> ApiResult<Option<ChosenPurpose>> {
    let offered = purposes_for(meta, user);
    let purpose_required = meta.purpose_required();
    let Some(key) = key.filter(|k| !k.is_empty()) else {
        if exporting && purpose_required {
            return Err(ForgaError::bad_request("lists.purposeRequired"));
        }
        // Preview: first non-other purpose the user may choose (Nest default).
        let first = offered.iter().find(|p| p.get("key").and_then(Value::as_str) != Some(LIST_PURPOSE_OTHER));
        return Ok(first.map(|p| {
            let key = p.get("key").and_then(Value::as_str).unwrap_or("").to_string();
            let text = p
                .get("label")
                .map(|l| list_title(l, language))
                .unwrap_or_default();
            let columns = meta
                .purposes
                .iter()
                .find(|x| x.key == key)
                .and_then(|x| x.columns.clone());
            ChosenPurpose {
                key,
                text,
                note: None,
                columns,
            }
        }));
    };

    if key == LIST_PURPOSE_OTHER {
        if !purpose_required && meta.purposes.is_empty() {
            return Err(ForgaError::bad_request("lists.unknownPurpose"));
        }
        let text = note.unwrap_or("").trim().chars().take(200).collect::<String>();
        if text.chars().count() < 3 {
            return Err(ForgaError::bad_request("lists.purposeNoteRequired"));
        }
        return Ok(Some(ChosenPurpose {
            key: key.to_string(),
            note: Some(text.clone()),
            text,
            columns: None,
        }));
    }

    let chosen = meta.purposes.iter().find(|p| p.key == key).ok_or_else(|| ForgaError::bad_request("lists.unknownPurpose"))?;
    if let Some(perm) = &chosen.permission {
        if !can(user, perm) {
            if holds(user, perm) {
                return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled));
            }
            return Err(ForgaError::new(StatusCode::FORBIDDEN, "lists.purposeForbidden"));
        }
    }
    Ok(Some(ChosenPurpose {
        key: chosen.key.clone(),
        text: list_title(&chosen.label, language),
        note: None,
        columns: chosen.columns.clone(),
    }))
}

/// Nest L11: keep only the columns the purpose needs; drop other cells from each row.
fn apply_purpose_columns(data: &mut ListData, columns: &[String]) {
    let shown: Vec<Value> = data
        .columns
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|c| {
            c.get("key")
                .and_then(Value::as_str)
                .is_some_and(|k| columns.iter().any(|want| want == k))
        })
        .collect();
    let keys: Vec<String> = shown
        .iter()
        .filter_map(|c| c.get("key").and_then(Value::as_str).map(str::to_string))
        .collect();
    if let Some(rows) = data.rows.as_array_mut() {
        for row in rows.iter_mut() {
            let Some(obj) = row.as_object() else {
                continue;
            };
            let filtered = keys
                .iter()
                .map(|k| (k.clone(), obj.get(k).cloned().unwrap_or(Value::Null)))
                .collect::<serde_json::Map<String, Value>>();
            *row = Value::Object(filtered);
        }
    }
    data.columns = Value::Array(shown);
}

struct ExportMeta {
    signature_column: bool,
}

async fn build(
    auth: &AuthState,
    user: &AuthedUser,
    id: &str,
    query: ListQuery,
    exporting: bool,
) -> ApiResult<(ListData, String, Value, Option<ChosenPurpose>, ExportMeta)> {
    let (meta, rows_fn) = {
        let map = registry()
            .read()
            .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?;
        let Some(entry) = map.get(id) else {
            return Err(ForgaError::not_found());
        };
        (entry.meta.clone(), entry.rows.clone())
    };
    if !holds(user, &meta.permission) {
        return Err(ForgaError::not_found());
    }
    if !can(user, &meta.permission) {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled));
    }
    let language = match query.lang.as_deref() {
        Some("en") => "en".to_string(),
        Some("de") => "de".to_string(),
        _ => {
            if user.language == "en" {
                "en".into()
            } else {
                "de".into()
            }
        }
    };
    let chosen = resolve_purpose(
        &meta,
        user,
        &language,
        query.purpose.as_deref(),
        query.purpose_note.as_deref(),
        exporting,
    )?;
    let mut params = json!({});
    if let Some(obj) = params.as_object_mut() {
        for (k, v) in &query.params {
            if matches!(k.as_str(), "lang" | "purpose" | "purposeNote") || v.is_empty() {
                continue;
            }
            obj.insert(k.clone(), json!(v));
        }
    }
    // Nest: the parameter schema (zod) rejects dates that are no calendar day.
    for p in &meta.parameters {
        if p.param_type == "date" {
            if let Some(v) = params.get(&p.key).and_then(Value::as_str) {
                crate::validate::check_date(&p.key, v)?;
            }
        }
    }
    // Nest: the parameter schema (zod) rejects a missing required parameter.
    let missing: Vec<Value> = meta
        .parameters
        .iter()
        .filter(|p| (p.required || meta.schema_required.contains(&p.key)) && params.get(&p.key).is_none())
        .map(|p| {
            json!({
                "path": p.key,
                "code": "invalid_type",
                "message": "Invalid input: expected string, received undefined",
            })
        })
        .collect();
    if !missing.is_empty() {
        return Err(crate::error::validation_failed(Value::Array(missing)));
    }
    let purpose_key = chosen.as_ref().map(|c| c.key.clone());
    let mut data = rows_fn(
        auth.clone(),
        user.clone(),
        params.clone(),
        language.clone(),
        purpose_key,
    )
    .await?;
    if let Some(chosen) = &chosen {
        if let Some(cols) = &chosen.columns {
            apply_purpose_columns(&mut data, cols);
        }
        data.purpose = Some(chosen.text.clone());
    } else {
        data.purpose = None;
    }
    // Ensure ListData.personalData mirrors the template when the provider left it unset incorrectly.
    if meta.personal_data_flag() {
        data.personal_data = true;
    }
    let export_meta = ExportMeta {
        signature_column: meta.signature_column,
    };
    Ok((data, language, params, chosen, export_meta))
}

async fn data(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let (data, _, _, _, _) = build(&auth, &user, &id, query, false).await?;
    let mut out = json!({
        "title": data.title,
        "columns": data.columns,
        "rows": data.rows,
        "personalData": data.personal_data,
        "purpose": data.purpose,
    });
    // Nest leaves the key out when a list has no subtitle.
    if let Some(subtitle) = data.subtitle {
        out["subtitle"] = json!(subtitle);
    }
    Ok(Json(out))
}

async fn export(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, format)): Path<(String, String)>,
    Query(query): Query<ListQuery>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    if !matches!(format.as_str(), "pdf" | "xlsx" | "csv") {
        return Err(ForgaError::bad_request("lists.unknownFormat"));
    }
    let (mut data, language, params, purpose, export_meta) = build(&auth, &user, &id, query, true).await?;
    // Nest `columnsWithSignature`: PDF/XLSX get a blank signature column; CSV stays without it.
    if matches!(format.as_str(), "pdf" | "xlsx") && export_meta.signature_column {
        append_signature_column(&mut data, &language);
    }
    let (body, content_type) = match format.as_str() {
        "csv" => (render_csv(&data, &language), "text/csv; charset=utf-8"),
        "xlsx" => (
            render_xlsx(&data, &language).map_err(|e| {
                tracing::error!(?e, "list xlsx render failed");
                ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error")
            })?,
            crate::documents::XLSX_CONTENT_TYPE,
        ),
        "pdf" => (render_pdf(&data, &language), crate::documents::PDF_CONTENT_TYPE),
        _ => return Err(ForgaError::bad_request("lists.unknownFormat")),
    };
    // Nest: filter params, purpose key (+ purposeNote for `other`), personIds when present.
    let mut audit = json!({
        "listId": id,
        "format": format,
        "rows": data.rows.as_array().map(|a| a.len()).unwrap_or(0),
        "params": params,
    });
    if let Some(obj) = audit.as_object_mut() {
        if let Some(purpose) = &purpose {
            obj.insert("purpose".into(), json!(purpose.key));
            if let Some(note) = &purpose.note {
                obj.insert("purposeNote".into(), json!(note));
            }
        }
        if let Some(person_ids) = &data.person_ids {
            obj.insert("personIds".into(), json!(person_ids));
        }
    }
    auth.audit(
        "lists.exported",
        audit,
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    let ascii = format!("{id}.{format}").replace(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_'), "_");
    let mut response = Response::new(axum::body::Body::from(body));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type).unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{ascii}\"")).unwrap_or_else(|_| HeaderValue::from_static("attachment")),
    );
    Ok(response)
}

/// Nest `formatCell`: ISO dates per language, booleans as words, numbers via `toLocaleString` (de-DE / en-GB).
fn format_cell(value: &Value, language: &str) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(true) => if language == "en" { "yes" } else { "ja" }.into(),
        Value::Bool(false) => if language == "en" { "no" } else { "nein" }.into(),
        Value::Number(n) => format_locale_number(n, language),
        Value::String(s) => {
            if let Some((y, m, d)) = parse_iso_date(s) {
                if language == "de" {
                    format!("{d}.{m}.{y}")
                } else {
                    s.clone()
                }
            } else {
                s.clone()
            }
        }
        other => other.to_string(),
    }
}

/// Nest `Number.toLocaleString('de-DE'|'en-GB')` for list cells (thousands separators; decimal comma in German).
fn format_locale_number(n: &serde_json::Number, language: &str) -> String {
    let de = language != "en";
    if let Some(i) = n.as_i64() {
        return format_grouped_int(i, de);
    }
    if let Some(u) = n.as_u64() {
        return format_grouped_int(u as i64, de);
    }
    let Some(f) = n.as_f64() else {
        return n.to_string();
    };
    if f.is_finite() && f.fract() == 0.0 && f.abs() <= i64::MAX as f64 {
        return format_grouped_int(f as i64, de);
    }
    // Match typical JS output: keep significant fractional digits without forcing fixed decimals.
    let raw = format!("{f}");
    let (sign, body) = if let Some(rest) = raw.strip_prefix('-') {
        ("-", rest)
    } else {
        ("", raw.as_str())
    };
    let (int_part, frac) = match body.split_once('.') {
        Some((i, f)) => (i, Some(f.trim_end_matches('0'))),
        None => (body, None),
    };
    let grouped = group_digits(int_part, de);
    match frac {
        Some(f) if !f.is_empty() => {
            let dec = if de { ',' } else { '.' };
            format!("{sign}{grouped}{dec}{f}")
        }
        _ => format!("{sign}{grouped}"),
    }
}

fn format_grouped_int(value: i64, de: bool) -> String {
    let sign = if value < 0 { "-" } else { "" };
    let digits = value.unsigned_abs().to_string();
    format!("{sign}{}", group_digits(&digits, de))
}

fn group_digits(digits: &str, de: bool) -> String {
    let sep = if de { '.' } else { ',' };
    let mut out = String::new();
    for (i, ch) in digits.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(sep);
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

/// Nest `columnsWithSignature` for PDF/XLSX exports (blank column for handwritten signatures).
fn append_signature_column(data: &mut ListData, _language: &str) {
    let mut columns = data.columns.as_array().cloned().unwrap_or_default();
    columns.push(json!({
        "key": "__signature",
        "label": { "de": "Unterschrift", "en": "Signature" },
        "width": 2.5,
    }));
    data.columns = Value::Array(columns);
    if let Some(rows) = data.rows.as_array_mut() {
        for row in rows {
            if let Some(obj) = row.as_object_mut() {
                // Nest PDF uses a space so the cell still draws; XLSX gets an empty string.
                obj.insert("__signature".into(), Value::String(" ".into()));
            }
        }
    }
}

fn parse_iso_date(value: &str) -> Option<(&str, &str, &str)> {
    let bytes = value.as_bytes();
    if bytes.len() == 10 && bytes[4] == b'-' && bytes[7] == b'-' {
        Some((&value[0..4], &value[5..7], &value[8..10]))
    } else {
        None
    }
}

fn column_keys_labels(data: &ListData, language: &str) -> (Vec<String>, Vec<String>) {
    let columns = data.columns.as_array().cloned().unwrap_or_default();
    let mut keys = Vec::new();
    let mut labels = Vec::new();
    for c in &columns {
        let Some(key) = c.get("key").and_then(Value::as_str) else {
            continue;
        };
        keys.push(key.to_string());
        let label = c
            .get("label")
            .and_then(|l| {
                if let Some(s) = l.as_str() {
                    Some(s.to_string())
                } else {
                    l.get(language)
                        .or_else(|| l.get("de"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                }
            })
            .unwrap_or_else(|| key.to_string());
        labels.push(label);
    }
    (keys, labels)
}

fn render_xlsx(data: &ListData, language: &str) -> Result<Vec<u8>, rust_xlsxwriter::XlsxError> {
    let (keys, labels) = column_keys_labels(data, language);
    let rows: Vec<Vec<String>> = data
        .rows
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|row| {
            keys.iter()
                .map(|k| {
                    // Nest keeps signature cells empty (space only for PDF); strip for Excel.
                    if *k == "__signature" {
                        String::new()
                    } else {
                        format_cell(row.get(k).unwrap_or(&Value::Null), language)
                    }
                })
                .collect()
        })
        .collect();
    let widths: Vec<f64> = keys
        .iter()
        .map(|k| if k == "__signature" { 14.0 * 2.5 } else { 14.0 })
        .collect();
    let sheet_name = sheet_name(&data.title);
    let subtitle = data.subtitle.clone().unwrap_or_else(|| {
        if language == "en" {
            "Created on".into()
        } else {
            "Erstellt am".into()
        }
    });
    let purpose = data.purpose.as_ref().map(|p| {
        let label = if language == "en" { "Purpose" } else { "Zweck" };
        format!("{label}: {p}")
    });
    let footer = data.personal_data.then(|| {
        if language == "en" {
            "Personal data – for official use only, destroy after use".into()
        } else {
            "Personenbezogene Daten – nur für den Dienstgebrauch, nach Gebrauch vernichten".into()
        }
    });
    let numeric: Vec<(usize, usize, f64)> = data
        .rows
        .as_array()
        .map(|rows| {
            rows.iter()
                .enumerate()
                .flat_map(|(r, row)| {
                    keys.iter().enumerate().filter_map(move |(c, k)| {
                        row.get(k.as_str()).and_then(Value::as_f64).map(|n| (r, c, n))
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    crate::documents::render_styled_workbook(&[crate::documents::StyledSheet {
        name: sheet_name,
        title: data.title.clone(),
        subtitle,
        headers: labels,
        rows,
        widths,
        purpose,
        footer,
        numeric,
    }])
}

/// Nest `sheetName`: name of the worksheet from the title. Excel allows at most 31 characters and none of
/// `* ? : \ / [ ]`, and no apostrophe at the start or end; empty becomes `Liste`.
fn sheet_name(title: &str) -> String {
    let name: String = title
        .chars()
        .map(|c| match c {
            '*' | '?' | ':' | '\\' | '/' | '[' | ']' => ' ',
            other => other,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let name: String = name.trim_matches('\'').chars().take(31).collect();
    let name = name.trim();
    if name.is_empty() {
        "Liste".into()
    } else {
        name.to_string()
    }
}

fn render_pdf(data: &ListData, language: &str) -> Vec<u8> {
    let (keys, labels) = column_keys_labels(data, language);
    let rows: Vec<Vec<String>> = data
        .rows
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|row| {
            keys.iter()
                .map(|k| format_cell(row.get(k).unwrap_or(&Value::Null), language))
                .collect()
        })
        .collect();
    let mut blocks = vec![crate::documents::Block::Title(data.title.clone())];
    if let Some(sub) = &data.subtitle {
        blocks.push(crate::documents::Block::Small(sub.clone()));
    }
    if let Some(purpose) = &data.purpose {
        let label = if language == "en" { "Purpose" } else { "Zweck" };
        blocks.push(crate::documents::Block::Small(format!("{label}: {purpose}")));
    }
    blocks.push(crate::documents::Block::Table {
        headers: labels,
        rows,
    });
    if data.personal_data {
        blocks.push(crate::documents::Block::Small(
            if language == "en" {
                "Personal data – for official use only, destroy after use".into()
            } else {
                "Personenbezogene Daten – nur für den Dienstgebrauch, nach Gebrauch vernichten".into()
            },
        ));
    }
    crate::documents::render_letter_pdf(&crate::documents::LetterOptions {
        title: data.title.clone(),
        brigade: String::new(),
        language: language.to_string(),
        date_label: String::new(),
        blocks,
        attachments: vec![],
    })
}

/// Nest `renderCsv`: UTF-8 BOM + CRLF + `;` so German Excel opens the file; formula-looking strings get a leading `'`.
fn render_csv(data: &ListData, language: &str) -> Vec<u8> {
    let (keys, labels) = column_keys_labels(data, language);
    let mut out = String::from('\u{FEFF}');
    out.push_str(&labels.iter().map(|s| csv_escape(s)).collect::<Vec<_>>().join(";"));
    out.push_str("\r\n");
    if let Some(rows) = data.rows.as_array() {
        for row in rows {
            let line = keys
                .iter()
                .map(|k| {
                    let raw = row.get(k).unwrap_or(&Value::Null);
                    let formatted = format_cell(raw, language);
                    csv_escape(&csv_text(raw, &formatted))
                })
                .collect::<Vec<_>>()
                .join(";");
            out.push_str(&line);
            out.push_str("\r\n");
        }
    }
    out.into_bytes()
}

/// Nest `csvText`: spreadsheet formula prefixes stay literal text.
fn csv_text(value: &Value, formatted: &str) -> String {
    match value {
        Value::String(s) if s.starts_with(['=', '+', '-', '@', '\t', '\r']) => format!("'{formatted}"),
        _ => formatted.to_string(),
    }
}

fn csv_escape(value: &str) -> String {
    if value.contains([';', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Number;

    #[test]
    fn format_cell_localizes_numbers_like_nest() {
        assert_eq!(format_cell(&json!(1234), "de"), "1.234");
        assert_eq!(format_cell(&json!(1234), "en"), "1,234");
        assert_eq!(format_cell(&json!(-12.5), "de"), "-12,5");
        assert_eq!(format_cell(&json!(-12.5), "en"), "-12.5");
        assert_eq!(format_cell(&json!(true), "de"), "ja");
        assert_eq!(format_cell(&json!("2024-03-01"), "de"), "01.03.2024");
    }

    #[test]
    fn format_locale_number_groups_thousands() {
        assert_eq!(format_locale_number(&Number::from(1_000_000), "de"), "1.000.000");
        assert_eq!(format_locale_number(&Number::from(1_000_000), "en"), "1,000,000");
    }

    #[test]
    fn csv_text_keeps_formula_like_text_as_text_but_leaves_numbers_alone() {
        assert_eq!(csv_text(&json!("=HYPERLINK(\"x\")"), "=HYPERLINK(\"x\")"), "'=HYPERLINK(\"x\")");
        assert_eq!(csv_text(&json!("@SUM(A1)"), "@SUM(A1)"), "'@SUM(A1)");
        assert_eq!(csv_text(&json!(-12.5), "-12,50"), "-12,50");
        assert_eq!(csv_text(&json!("Müller"), "Müller"), "Müller");
    }

    #[test]
    fn sheet_name_leaves_out_characters_excel_does_not_allow_and_keeps_at_most_31() {
        assert_eq!(sheet_name("Führerscheinkontrollen: Nachweis für die Gemeinde"), "Führerscheinkontrollen Nachweis");
        assert_eq!(sheet_name("'Liste [A/B]?'"), "Liste A B");
        assert_eq!(sheet_name("Telefonliste"), "Telefonliste");
        assert_eq!(sheet_name(" : "), "Liste");
    }

    #[test]
    fn append_signature_column_adds_blank_cells() {
        let mut data = ListData {
            title: "t".into(),
            subtitle: None,
            columns: json!([{ "key": "name", "label": { "de": "Name", "en": "Name" } }]),
            rows: json!([{ "name": "Ada" }]),
            personal_data: false,
            purpose: None,
            person_ids: None,
        };
        append_signature_column(&mut data, "de");
        let cols = data.columns.as_array().unwrap();
        assert_eq!(cols.last().unwrap()["key"], "__signature");
        assert_eq!(data.rows[0]["__signature"], " ");
    }
}
