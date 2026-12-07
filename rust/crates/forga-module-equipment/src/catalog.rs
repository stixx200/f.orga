//! Catalog HTTP routes (Nest `CatalogController`): categories, inspection types, equipment types,
//! DGUV template, vehicle sync. Vehicle `fire-vehicle*` types (HU/UVV/check) live outside the DGUV
//! template and are ensured on `POST …/vehicles/sync` (Nest `VehicleMirror.ensureVehicleEquipment`).

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use forga_core::access::require_brigade;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::ApiResult;
use forga_core::guard::{require_csrf_for, require_user};
use forga_core::history::{self, HistoryActor};
use forga_core::validate::{check_key, invalid, parse_body, text};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::resolve::{
    bad, catalog_type_json, json_string_keys, load_catalog, not_found, CATEGORY, EQUIPMENT_TYPE, INSPECTION_TYPE,
    INSPECTION_TYPE_ATTACHMENTS, SETTINGS,
};

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/equipment/categories", get(list_categories).post(create_category))
        .route("/api/equipment/categories/{id}", put(update_category).delete(remove_category))
        .route("/api/equipment/inspection-types", get(list_inspection_types).post(create_inspection_type))
        .route(
            "/api/equipment/inspection-types/{id}",
            put(update_inspection_type).delete(remove_inspection_type),
        )
        .route("/api/equipment/types", get(list_types).post(create_type))
        .route("/api/equipment/types/{id}", put(update_type).delete(remove_type))
        .route("/api/equipment/templates/dguv", post(template_dguv))
        .with_state(auth)
}

type Reply = ApiResult<(StatusCode, Json<Value>)>;

async fn session(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    Ok(user)
}

pub(crate) async fn require_settings(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    let user = session(auth, jar, headers).await?;
    require_brigade(&user, SETTINGS)?;
    Ok(user)
}

fn category_dto(r: &sqlx::postgres::PgRow) -> Value {
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "key": r.get::<String, _>("key"),
        "name": r.get::<Value, _>("name"),
        "parentKey": r.get::<Option<String>, _>("parent_key"),
        "tracking": r.get::<String, _>("tracking"),
        "breathingApparatus": r.get::<bool, _>("breathing_apparatus"),
        "lockWhenOverdue": r.get::<bool, _>("lock_when_overdue"),
        "version": r.get::<i32, _>("version"),
    })
}

/// Nest `GET /api/equipment/categories` — session only (global AuthGuard, no extra permission).
async fn list_categories(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let _user = require_user(&auth, &jar, &headers).await?;
    let rows = sqlx::query(
        r#"select id, key, name, parent_key, tracking, breathing_apparatus, lock_when_overdue, version
           from equipment.category order by key"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(Json(json!(rows.iter().map(category_dto).collect::<Vec<_>>())))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CategoryBody {
    key: String,
    name: Value,
    #[serde(default)]
    parent_key: Option<String>,
    #[serde(default = "item_tracking")]
    tracking: String,
    #[serde(default)]
    breathing_apparatus: bool,
    #[serde(default)]
    lock_when_overdue: bool,
}

fn item_tracking() -> String {
    "item".into()
}

fn loc_name(path: &str, name: &Value) -> ApiResult<Value> {
    let part = |lang: &str| -> ApiResult<String> {
        match name.get(lang).and_then(Value::as_str) {
            Some(v) if !v.is_empty() => Ok(v.to_string()),
            _ => Err(invalid(&format!("{path}.{lang}"), "Too small: expected string to have >=1 characters")),
        }
    };
    Ok(json!({ "de": part("de")?, "en": part("en")? }))
}

async fn create_category(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = require_settings(&auth, &jar, &headers).await?;
    let body: CategoryBody = parse_body(body)?;
    check_key("key", &body.key)?;
    if !["item", "stock"].contains(&body.tracking.as_str()) {
        return Err(invalid("tracking", "Invalid option"));
    }
    if let Some(pk) = &body.parent_key {
        check_key("parentKey", pk)?;
    }
    let name = loc_name("name", &body.name)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let taken: bool = sqlx::query_scalar("select exists(select 1 from equipment.category where key = $1)")
        .bind(&body.key)
        .fetch_one(&mut *tx)
        .await?;
    if taken {
        return Err(bad("equipment.keyTaken", json!({ "key": body.key })));
    }
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into equipment.category
           (id, key, name, parent_key, tracking, breathing_apparatus, lock_when_overdue, version)
           values ($1, $2, $3, $4, $5, $6, $7, 1)"#,
    )
    .bind(id)
    .bind(&body.key)
    .bind(&name)
    .bind(&body.parent_key)
    .bind(&body.tracking)
    .bind(body.breathing_apparatus)
    .bind(body.lock_when_overdue)
    .execute(&mut *tx)
    .await?;
    history::record_created(&mut tx, &actor, CATEGORY, id, None, &[]).await?;
    tx.commit().await?;
    let row = sqlx::query(
        r#"select id, key, name, parent_key, tracking, breathing_apparatus, lock_when_overdue, version
           from equipment.category where id = $1"#,
    )
    .bind(id)
    .fetch_one(&auth.db.pool)
    .await?;
    Ok((StatusCode::CREATED, Json(category_dto(&row))))
}

async fn update_category(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = require_settings(&auth, &jar, &headers).await?;
    let body: CategoryBody = parse_body(body)?;
    if !["item", "stock"].contains(&body.tracking.as_str()) {
        return Err(invalid("tracking", "Invalid option"));
    }
    if let Some(pk) = &body.parent_key {
        check_key("parentKey", pk)?;
    }
    let name = loc_name("name", &body.name)?;
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let row = sqlx::query("select key, version from equipment.category where id = $1 for update")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    let before = history::load_fields(&mut tx, CATEGORY, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update equipment.category set name = $2, parent_key = $3, tracking = $4,
               breathing_apparatus = $5, lock_when_overdue = $6
           where id = $1"#,
    )
    .bind(id)
    .bind(&name)
    .bind(&body.parent_key)
    .bind(&body.tracking)
    .bind(body.breathing_apparatus)
    .bind(body.lock_when_overdue)
    .execute(&mut *tx)
    .await?;
    let _ = row.get::<String, _>("key");
    if history::record_updated(&mut tx, &actor, CATEGORY, id, None, &before, &[]).await? {
        history::bump_version(&mut tx, CATEGORY, id).await?;
    }
    tx.commit().await?;
    let row = sqlx::query(
        r#"select id, key, name, parent_key, tracking, breathing_apparatus, lock_when_overdue, version
           from equipment.category where id = $1"#,
    )
    .bind(id)
    .fetch_one(&auth.db.pool)
    .await?;
    Ok((StatusCode::OK, Json(category_dto(&row))))
}

async fn remove_category(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let user = require_settings(&auth, &jar, &headers).await?;
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let row = sqlx::query("select key, parent_key from equipment.category where id = $1 for update")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    let key: String = row.get("key");
    let parent: Option<String> = row.get("parent_key");
    let in_use: i64 = sqlx::query_scalar("select count(*) from equipment.item where category_key = $1")
        .bind(&key)
        .fetch_one(&mut *tx)
        .await?;
    if in_use > 0 {
        return Err(bad("equipment.categoryInUse", json!({})));
    }
    let type_count: i64 = sqlx::query_scalar("select count(*) from equipment.equipment_type where category_key = $1")
        .bind(&key)
        .fetch_one(&mut *tx)
        .await?;
    if type_count > 0 && parent.is_none() {
        return Err(bad("equipment.categoryHasTypes", json!({})));
    }
    // Nest `removeCategory`: types fall back to the parent and children move up one level in the same flush
    // (historized `@Version` updates on EquipmentTypeEntity / CategoryEntity).
    if let Some(parent_key) = &parent {
        let type_ids: Vec<Uuid> = sqlx::query_scalar(
            "select id from equipment.equipment_type where category_key = $1 order by key",
        )
        .bind(&key)
        .fetch_all(&mut *tx)
        .await?;
        for type_id in type_ids {
            let before = history::load_fields(&mut tx, EQUIPMENT_TYPE, type_id, &[], &[])
                .await?
                .unwrap_or_default();
            sqlx::query("update equipment.equipment_type set category_key = $2 where id = $1")
                .bind(type_id)
                .bind(parent_key)
                .execute(&mut *tx)
                .await?;
            if history::record_updated(&mut tx, &actor, EQUIPMENT_TYPE, type_id, None, &before, &[]).await? {
                history::bump_version(&mut tx, EQUIPMENT_TYPE, type_id).await?;
            }
        }
    }
    let child_ids: Vec<Uuid> = sqlx::query_scalar(
        "select id from equipment.category where parent_key = $1 order by key",
    )
    .bind(&key)
    .fetch_all(&mut *tx)
    .await?;
    for child_id in child_ids {
        let before = history::load_fields(&mut tx, CATEGORY, child_id, &[], &[])
            .await?
            .unwrap_or_default();
        sqlx::query("update equipment.category set parent_key = $2 where id = $1")
            .bind(child_id)
            .bind(&parent)
            .execute(&mut *tx)
            .await?;
        if history::record_updated(&mut tx, &actor, CATEGORY, child_id, None, &before, &[]).await? {
            history::bump_version(&mut tx, CATEGORY, child_id).await?;
        }
    }
    history::record_deleted(&mut tx, &actor, CATEGORY, id, None).await?;
    sqlx::query("delete from equipment.category where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn usage_counts(pool: &sqlx::PgPool) -> ApiResult<HashMap<String, i64>> {
    let mut usage = HashMap::new();
    let count = |usage: &mut HashMap<String, i64>, keys: Value| {
        for key in json_string_keys(keys).into_iter().collect::<HashSet<_>>() {
            *usage.entry(key).or_default() += 1;
        }
    };
    for r in sqlx::query("select inspection_keys from equipment.equipment_type")
        .fetch_all(pool)
        .await?
    {
        count(&mut usage, r.get("inspection_keys"));
    }
    for r in sqlx::query("select inspection_keys from equipment.item where inspection_keys is not null")
        .fetch_all(pool)
        .await?
    {
        count(&mut usage, r.get("inspection_keys"));
    }
    Ok(usage)
}

fn inspection_catalog_dto(r: &sqlx::postgres::PgRow, in_use: i64) -> Value {
    let mut base = catalog_type_json(r);
    if let Some(obj) = base.as_object_mut() {
        obj.insert("id".into(), json!(r.get::<Uuid, _>("id").to_string()));
        obj.insert("version".into(), json!(r.get::<i32, _>("version")));
        obj.insert("inUse".into(), json!(in_use));
    }
    base
}

/// Nest `GET /api/equipment/inspection-types` — session only (global AuthGuard, no extra permission).
async fn list_inspection_types(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let _user = require_user(&auth, &jar, &headers).await?;
    let usage = usage_counts(&auth.db.pool).await?;
    let rows = sqlx::query(
        r#"select id, key, name, interval_months, trigger, inspector, checklist, form, version
           from equipment.inspection_type order by key"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            let key: String = r.get("key");
            inspection_catalog_dto(r, usage.get(&key).copied().unwrap_or(0))
        })
        .collect();
    Ok(Json(json!(items)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InspectionTypeBody {
    key: String,
    name: Value,
    #[serde(default)]
    interval_months: Option<i64>,
    #[serde(default = "periodic")]
    trigger: String,
    #[serde(default = "competent")]
    inspector: String,
    #[serde(default)]
    checklist: Vec<String>,
    #[serde(default = "form_none")]
    form: Value,
}

fn periodic() -> String {
    "periodic".into()
}
fn competent() -> String {
    "competent-person".into()
}
fn form_none() -> Value {
    json!({ "kind": "none" })
}

fn parse_inspection_type(body: &InspectionTypeBody) -> ApiResult<(String, Value, Option<i32>, String, String, Value, Value)> {
    check_key("key", &body.key)?;
    let name = loc_name("name", &body.name)?;
    let interval = match body.interval_months {
        None => None,
        Some(m) if (1..=240).contains(&m) => Some(m as i32),
        Some(_) => return Err(invalid("intervalMonths", "Expected a whole number between 1 and 240")),
    };
    if !["periodic", "after-use", "after-incident", "after-washing"].contains(&body.trigger.as_str()) {
        return Err(invalid("trigger", "Invalid option"));
    }
    if !["user", "competent-person", "fall-protection-expert", "electrician", "expert"].contains(&body.inspector.as_str()) {
        return Err(invalid("inspector", "Invalid option"));
    }
    let mut checklist = Vec::new();
    for (i, entry) in body.checklist.iter().enumerate() {
        let v = text(&format!("checklist.{i}"), entry, usize::MAX)?;
        if v.is_empty() {
            return Err(invalid(&format!("checklist.{i}"), "Too small: expected string to have >=1 characters"));
        }
        checklist.push(v);
    }
    Ok((
        body.key.clone(),
        name,
        interval,
        body.trigger.clone(),
        body.inspector.clone(),
        json!(checklist),
        validate_form(&body.form)?,
    ))
}

async fn create_inspection_type(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = require_settings(&auth, &jar, &headers).await?;
    let body: InspectionTypeBody = parse_body(body)?;
    let (key, name, interval, trigger, inspector, checklist, form) = parse_inspection_type(&body)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let taken: bool = sqlx::query_scalar("select exists(select 1 from equipment.inspection_type where key = $1)")
        .bind(&key)
        .fetch_one(&mut *tx)
        .await?;
    if taken {
        return Err(bad("equipment.keyTaken", json!({ "key": key })));
    }
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into equipment.inspection_type
           (id, key, name, interval_months, trigger, inspector, checklist, form, version)
           values ($1, $2, $3, $4, $5, $6, $7, $8, 1)"#,
    )
    .bind(id)
    .bind(&key)
    .bind(&name)
    .bind(interval)
    .bind(&trigger)
    .bind(&inspector)
    .bind(&checklist)
    .bind(&form)
    .execute(&mut *tx)
    .await?;
    history::record_created(&mut tx, &actor, INSPECTION_TYPE, id, None, &[]).await?;
    tx.commit().await?;
    let row = sqlx::query(
        r#"select id, key, name, interval_months, trigger, inspector, checklist, form, version
           from equipment.inspection_type where id = $1"#,
    )
    .bind(id)
    .fetch_one(&auth.db.pool)
    .await?;
    Ok((StatusCode::CREATED, Json(inspection_catalog_dto(&row, 0))))
}

async fn update_inspection_type(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = require_settings(&auth, &jar, &headers).await?;
    let body: InspectionTypeBody = parse_body(body)?;
    let (_key, name, interval, trigger, inspector, checklist, form) = parse_inspection_type(&body)?;
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let exists: bool = sqlx::query_scalar("select exists(select 1 from equipment.inspection_type where id = $1)")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if !exists {
        return Err(not_found());
    }
    let before = history::load_fields(&mut tx, INSPECTION_TYPE, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update equipment.inspection_type set name = $2, interval_months = $3, trigger = $4,
               inspector = $5, checklist = $6, form = $7
           where id = $1"#,
    )
    .bind(id)
    .bind(&name)
    .bind(interval)
    .bind(&trigger)
    .bind(&inspector)
    .bind(&checklist)
    .bind(&form)
    .execute(&mut *tx)
    .await?;
    if history::record_updated(&mut tx, &actor, INSPECTION_TYPE, id, None, &before, &[]).await? {
        history::bump_version(&mut tx, INSPECTION_TYPE, id).await?;
    }
    tx.commit().await?;
    let usage = usage_counts(&auth.db.pool).await?;
    let row = sqlx::query(
        r#"select id, key, name, interval_months, trigger, inspector, checklist, form, version
           from equipment.inspection_type where id = $1"#,
    )
    .bind(id)
    .fetch_one(&auth.db.pool)
    .await?;
    let key: String = row.get("key");
    Ok((StatusCode::OK, Json(inspection_catalog_dto(&row, usage.get(&key).copied().unwrap_or(0)))))
}

async fn remove_inspection_type(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = require_settings(&auth, &jar, &headers).await?;
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let row = sqlx::query("select key from equipment.inspection_type where id = $1 for update")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    let key: String = row.get("key");
    let usage = usage_counts(&auth.db.pool).await?;
    if usage.get(&key).copied().unwrap_or(0) > 0 {
        return Err(bad("equipment.inspectionInUse", json!({ "key": key })));
    }
    sqlx::query("delete from core.attachment where owner_type = $1 and owner_id = $2")
        .bind(INSPECTION_TYPE_ATTACHMENTS)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
    history::record_deleted(&mut tx, &actor, INSPECTION_TYPE, id, None).await?;
    sqlx::query("delete from equipment.inspection_type where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Nest `GET /api/equipment/types` — session only (global AuthGuard, no extra permission).
async fn list_types(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let _user = require_user(&auth, &jar, &headers).await?;
    let catalog = load_catalog(&auth.db.pool).await?;
    let rows = sqlx::query(
        r#"select id, key, name, category_key, manufacturer, model, inspection_keys, properties, version
           from equipment.equipment_type order by category_key, key"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            let keys = json_string_keys(r.get("inspection_keys"));
            let inspections: Vec<Value> = keys.iter().filter_map(|k| catalog.get(k).cloned()).collect();
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "key": r.get::<String, _>("key"),
                "name": r.get::<Value, _>("name"),
                "categoryKey": r.get::<String, _>("category_key"),
                "manufacturer": r.get::<String, _>("manufacturer"),
                "model": r.get::<String, _>("model"),
                "inspectionKeys": keys,
                "inspections": inspections,
                "properties": r.get::<Value, _>("properties"),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TypeBody {
    key: String,
    name: Value,
    category_key: String,
    #[serde(default)]
    manufacturer: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    inspection_keys: Vec<String>,
    #[serde(default)]
    properties: Vec<String>,
}

async fn check_inspection_keys(conn: &mut sqlx::PgConnection, keys: &[String]) -> ApiResult<()> {
    for key in keys.iter().collect::<HashSet<_>>() {
        let ok: bool = sqlx::query_scalar("select exists(select 1 from equipment.inspection_type where key = $1)")
            .bind(key)
            .fetch_one(&mut *conn)
            .await?;
        if !ok {
            return Err(bad("equipment.unknownInspection", json!({ "key": key })));
        }
    }
    Ok(())
}

async fn type_dto(auth: &AuthState, id: Uuid) -> ApiResult<Value> {
    let catalog = load_catalog(&auth.db.pool).await?;
    let r = sqlx::query(
        r#"select id, key, name, category_key, manufacturer, model, inspection_keys, properties, version
           from equipment.equipment_type where id = $1"#,
    )
    .bind(id)
    .fetch_one(&auth.db.pool)
    .await?;
    let keys = json_string_keys(r.get("inspection_keys"));
    let inspections: Vec<Value> = keys.iter().filter_map(|k| catalog.get(k).cloned()).collect();
    Ok(json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "key": r.get::<String, _>("key"),
        "name": r.get::<Value, _>("name"),
        "categoryKey": r.get::<String, _>("category_key"),
        "manufacturer": r.get::<String, _>("manufacturer"),
        "model": r.get::<String, _>("model"),
        "inspectionKeys": keys,
        "inspections": inspections,
        "properties": r.get::<Value, _>("properties"),
        "version": r.get::<i32, _>("version"),
    }))
}

async fn create_type(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = require_settings(&auth, &jar, &headers).await?;
    let body: TypeBody = parse_body(body)?;
    check_key("key", &body.key)?;
    check_key("categoryKey", &body.category_key)?;
    let name = loc_name("name", &body.name)?;
    for (i, p) in body.properties.iter().enumerate() {
        if text(&format!("properties.{i}"), p, usize::MAX)?.is_empty() {
            return Err(invalid(&format!("properties.{i}"), "Too small: expected string to have >=1 characters"));
        }
    }
    for k in &body.inspection_keys {
        check_key("inspectionKeys", k)?;
    }
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let taken: bool = sqlx::query_scalar("select exists(select 1 from equipment.equipment_type where key = $1)")
        .bind(&body.key)
        .fetch_one(&mut *tx)
        .await?;
    if taken {
        return Err(bad("equipment.keyTaken", json!({ "key": body.key })));
    }
    let cat: bool = sqlx::query_scalar("select exists(select 1 from equipment.category where key = $1)")
        .bind(&body.category_key)
        .fetch_one(&mut *tx)
        .await?;
    if !cat {
        return Err(bad("equipment.unknownCategory", json!({ "key": body.category_key })));
    }
    check_inspection_keys(&mut tx, &body.inspection_keys).await?;
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into equipment.equipment_type
           (id, key, name, category_key, manufacturer, model, inspection_keys, properties, version)
           values ($1, $2, $3, $4, $5, $6, $7, $8, 1)"#,
    )
    .bind(id)
    .bind(&body.key)
    .bind(&name)
    .bind(&body.category_key)
    .bind(text("manufacturer", &body.manufacturer, usize::MAX)?)
    .bind(text("model", &body.model, usize::MAX)?)
    .bind(json!(body.inspection_keys))
    .bind(json!(body.properties))
    .execute(&mut *tx)
    .await?;
    history::record_created(&mut tx, &actor, EQUIPMENT_TYPE, id, None, &[]).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(type_dto(&auth, id).await?)))
}

async fn update_type(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = require_settings(&auth, &jar, &headers).await?;
    let body: TypeBody = parse_body(body)?;
    check_key("categoryKey", &body.category_key)?;
    let name = loc_name("name", &body.name)?;
    for k in &body.inspection_keys {
        check_key("inspectionKeys", k)?;
    }
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let exists: bool = sqlx::query_scalar("select exists(select 1 from equipment.equipment_type where id = $1)")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if !exists {
        return Err(not_found());
    }
    check_inspection_keys(&mut tx, &body.inspection_keys).await?;
    let before = history::load_fields(&mut tx, EQUIPMENT_TYPE, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update equipment.equipment_type set name = $2, category_key = $3, manufacturer = $4, model = $5,
               inspection_keys = $6, properties = $7
           where id = $1"#,
    )
    .bind(id)
    .bind(&name)
    .bind(&body.category_key)
    .bind(text("manufacturer", &body.manufacturer, usize::MAX)?)
    .bind(text("model", &body.model, usize::MAX)?)
    .bind(json!(body.inspection_keys))
    .bind(json!(body.properties))
    .execute(&mut *tx)
    .await?;
    if history::record_updated(&mut tx, &actor, EQUIPMENT_TYPE, id, None, &before, &[]).await? {
        history::bump_version(&mut tx, EQUIPMENT_TYPE, id).await?;
    }
    tx.commit().await?;
    Ok((StatusCode::OK, Json(type_dto(&auth, id).await?)))
}

async fn remove_type(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<StatusCode> {
    let user = require_settings(&auth, &jar, &headers).await?;
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let row = sqlx::query("select key from equipment.equipment_type where id = $1 for update")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    let key: String = row.get("key");
    let in_use: i64 = sqlx::query_scalar("select count(*) from equipment.item where type_key = $1")
        .bind(&key)
        .fetch_one(&mut *tx)
        .await?;
    if in_use > 0 {
        return Err(bad("equipment.typeInUse", json!({})));
    }
    history::record_deleted(&mut tx, &actor, EQUIPMENT_TYPE, id, None).await?;
    sqlx::query("delete from equipment.equipment_type where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TemplateOptions {
    #[serde(default = "item_tracking")]
    hose_tracking: String,
}

async fn template_dguv(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = require_settings(&auth, &jar, &headers).await?;
    let options: TemplateOptions = parse_body(body).unwrap_or(TemplateOptions { hose_tracking: "item".into() });
    if !["item", "stock"].contains(&options.hose_tracking.as_str()) {
        return Err(invalid("hoseTracking", "Invalid option"));
    }
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let existing_cats: HashSet<String> =
        sqlx::query_scalar("select key from equipment.category").fetch_all(&mut *tx).await?.into_iter().collect();
    let existing_insp: HashSet<String> =
        sqlx::query_scalar("select key from equipment.inspection_type").fetch_all(&mut *tx).await?.into_iter().collect();
    let existing_types: HashSet<String> =
        sqlx::query_scalar("select key from equipment.equipment_type").fetch_all(&mut *tx).await?.into_iter().collect();

    let mut categories = 0i64;
    let mut inspections = 0i64;
    let mut types = 0i64;

    for (key, de, en, parent, tracking, breathing, lock) in dguv_categories(&options.hose_tracking) {
        if existing_cats.contains(key.as_str()) {
            continue;
        }
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into equipment.category
               (id, key, name, parent_key, tracking, breathing_apparatus, lock_when_overdue, version)
               values ($1, $2, $3, $4, $5, $6, $7, 1)"#,
        )
        .bind(id)
        .bind(&key)
        .bind(json!({ "de": de, "en": en }))
        .bind(parent)
        .bind(&tracking)
        .bind(breathing)
        .bind(lock)
        .execute(&mut *tx)
        .await?;
        history::record_created(&mut tx, &actor, CATEGORY, id, None, &[]).await?;
        categories += 1;
    }

    for (key, de, en, months, trigger, inspector, checklist) in dguv_inspections() {
        if existing_insp.contains(key) {
            continue;
        }
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into equipment.inspection_type
               (id, key, name, interval_months, trigger, inspector, checklist, form, version)
               values ($1, $2, $3, $4, $5, $6, $7, '{"kind":"none"}'::jsonb, 1)"#,
        )
        .bind(id)
        .bind(key)
        .bind(json!({ "de": de, "en": en }))
        .bind(months)
        .bind(trigger)
        .bind(inspector)
        .bind(json!(checklist))
        .execute(&mut *tx)
        .await?;
        history::record_created(&mut tx, &actor, INSPECTION_TYPE, id, None, &[]).await?;
        inspections += 1;
    }

    for (key, de, en, category_key, keys, properties) in dguv_types() {
        if existing_types.contains(key) {
            continue;
        }
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into equipment.equipment_type
               (id, key, name, category_key, manufacturer, model, inspection_keys, properties, version)
               values ($1, $2, $3, $4, '', '', $5, $6, 1)"#,
        )
        .bind(id)
        .bind(key)
        .bind(json!({ "de": de, "en": en }))
        .bind(category_key)
        .bind(json!(keys))
        .bind(json!(properties))
        .execute(&mut *tx)
        .await?;
        history::record_created(&mut tx, &actor, EQUIPMENT_TYPE, id, None, &[]).await?;
        types += 1;
    }

    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(json!({ "categories": categories, "inspections": inspections, "types": types }))))
}

pub(crate) fn vehicle_template_type(vehicle_type: &str) -> &'static str {
    match vehicle_type {
        // Trailers count as light (§ 29 StVZO); heavier trailers need own inspection keys on the item.
        "kdow" | "mtw" | "trailer" => "fire-vehicle-light",
        "tsf" | "tsf-w" | "mlf" | "elw-1" => "fire-vehicle-medium",
        _ => "fire-vehicle",
    }
}

/// Vehicle catalog outside the DGUV template (Nest `VehicleMirror.ensureVehicleEquipment` / `VEHICLE_*`).
/// Idempotent: missing category, HU/UVV/check inspection types and `fire-vehicle*` types only.
pub(crate) async fn ensure_vehicle_equipment(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, actor: &HistoryActor) -> ApiResult<()> {
    let has_vehicles: bool = sqlx::query_scalar("select exists(select 1 from equipment.category where key = 'vehicles')")
        .fetch_one(&mut **tx)
        .await?;
    if !has_vehicles {
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into equipment.category
               (id, key, name, parent_key, tracking, breathing_apparatus, lock_when_overdue, version)
               values ($1, 'vehicles', $2, null, 'item', false, false, 1)"#,
        )
        .bind(id)
        .bind(json!({ "de": "Fahrzeuge", "en": "Vehicles" }))
        .execute(&mut **tx)
        .await?;
        history::record_created(&mut **tx, actor, CATEGORY, id, None, &[]).await?;
    }

    let existing_insp: HashSet<String> = sqlx::query_scalar(
        "select key from equipment.inspection_type where key = any($1)",
    )
    .bind(&["vehicle-hu-12", "vehicle-hu-24", "vehicle-uvv", "vehicle-check"][..])
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .collect();

    for (key, de, en, months, inspector, checklist) in vehicle_inspections() {
        if existing_insp.contains(key) {
            continue;
        }
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into equipment.inspection_type
               (id, key, name, interval_months, trigger, inspector, checklist, form, version)
               values ($1, $2, $3, $4, 'periodic', $5, $6, '{"kind":"none"}'::jsonb, 1)"#,
        )
        .bind(id)
        .bind(key)
        .bind(json!({ "de": de, "en": en }))
        .bind(months)
        .bind(inspector)
        .bind(json!(checklist))
        .execute(&mut **tx)
        .await?;
        history::record_created(&mut **tx, actor, INSPECTION_TYPE, id, None, &[]).await?;
    }

    let existing_types: HashSet<String> = sqlx::query_scalar(
        "select key from equipment.equipment_type where key = any($1)",
    )
    .bind(&["fire-vehicle", "fire-vehicle-medium", "fire-vehicle-light"][..])
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .collect();

    for (key, de, en, keys) in vehicle_equipment_types() {
        if existing_types.contains(key) {
            continue;
        }
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into equipment.equipment_type
               (id, key, name, category_key, manufacturer, model, inspection_keys, properties, version)
               values ($1, $2, $3, 'vehicles', '', '', $4, '[]'::jsonb, 1)"#,
        )
        .bind(id)
        .bind(key)
        .bind(json!({ "de": de, "en": en }))
        .bind(json!(keys))
        .execute(&mut **tx)
        .await?;
        history::record_created(&mut **tx, actor, EQUIPMENT_TYPE, id, None, &[]).await?;
    }
    Ok(())
}

fn vehicle_inspections() -> Vec<(&'static str, &'static str, &'static str, i32, &'static str, Vec<&'static str>)> {
    let hu = vec![
        "Prüfbericht und Prüfplakette liegen vor",
        "Festgestellte Mängel behoben und nachgeprüft",
        "Nächster Termin eingetragen",
    ];
    let uvv = vec![
        "Bremsanlage und Lenkung",
        "Reifen (Profil, Luftdruck, Alter)",
        "Beleuchtung, Blaulicht und Folgetonhorn",
        "Fahrgestell, Rahmen und Aufbau (Korrosion, Risse)",
        "Geräteräume, Beladung und Ladungssicherung",
        "Feuerlöschkreiselpumpe, Seilwinde, Lichtmast und Stromerzeuger (soweit vorhanden)",
        "Sicherheitsgurte, Sitze und Haltegriffe",
        "Verbandkasten, Warndreieck, Warnleuchte und Feuerlöscher",
    ];
    let check = vec![
        "Reifenzustand und Luftdruck",
        "Betriebsstoffe und Flüssigkeitsstände (Öl, Kühlwasser, AdBlue, Kraftstoff)",
        "Beleuchtung und Sondersignalanlage",
        "Batterie und Ladeerhaltung",
        "Funkgerät und Pumpenfunktion",
        "Beladung vollständig und gesichert",
    ];
    vec![
        (
            "vehicle-hu-12",
            "Hauptuntersuchung (§ 29 StVZO), 12 Monate",
            "Statutory vehicle inspection (§ 29 StVZO), 12 months",
            12,
            "expert",
            hu.clone(),
        ),
        (
            "vehicle-hu-24",
            "Hauptuntersuchung (§ 29 StVZO), 24 Monate",
            "Statutory vehicle inspection (§ 29 StVZO), 24 months",
            24,
            "expert",
            hu,
        ),
        (
            "vehicle-uvv",
            "Prüfung durch Sachkundige (DGUV Vorschrift 70)",
            "Inspection by a competent person (DGUV regulation 70)",
            12,
            "expert",
            uvv,
        ),
        (
            "vehicle-check",
            "Sicht- und Funktionsprüfung Fahrzeug",
            "Vehicle visual and function check",
            1,
            "user",
            check,
        ),
    ]
}

fn vehicle_equipment_types() -> Vec<(&'static str, &'static str, &'static str, Vec<&'static str>)> {
    vec![
        (
            "fire-vehicle-light",
            "Feuerwehrfahrzeug bis 3,5 t",
            "Fire service vehicle up to 3.5 t",
            vec!["vehicle-hu-24", "vehicle-uvv", "vehicle-check"],
        ),
        (
            "fire-vehicle-medium",
            "Feuerwehrfahrzeug über 3,5 t bis 7,5 t",
            "Fire service vehicle over 3.5 t up to 7.5 t",
            vec!["vehicle-hu-12", "vehicle-uvv", "vehicle-check"],
        ),
        (
            "fire-vehicle",
            "Feuerwehrfahrzeug über 7,5 t",
            "Fire service vehicle over 7.5 t",
            vec!["vehicle-hu-12", "vehicle-uvv", "vehicle-check"],
        ),
    ]
}

fn dguv_categories(hose_tracking: &str) -> Vec<(String, &'static str, &'static str, Option<&'static str>, String, bool, bool)> {
    vec![
        ("breathing".into(), "Atemschutz", "Breathing apparatus", None, "item".into(), true, true),
        ("hoses".into(), "Schläuche und Armaturen", "Hoses and fittings", None, hose_tracking.to_string(), false, false),
        ("ladders".into(), "Leitern", "Ladders", None, "item".into(), false, false),
        ("rescue".into(), "Rettungsgeräte", "Rescue equipment", None, "item".into(), false, false),
        ("electrical".into(), "Elektro", "Electrical", None, "item".into(), false, false),
        ("extinguishers".into(), "Feuerlöscher", "Fire extinguishers", None, "item".into(), false, false),
        ("pumps".into(), "Pumpen", "Pumps", None, "item".into(), false, false),
        ("radio".into(), "Funk und Messgeräte", "Radio and measuring devices", None, "item".into(), false, false),
        ("consumables".into(), "Verbrauchsmaterial", "Consumables", None, "stock".into(), false, false),
        ("vehicles".into(), "Fahrzeuge", "Vehicles", None, "item".into(), false, false),
    ]
}

fn dguv_inspections() -> Vec<(&'static str, &'static str, &'static str, Option<i32>, &'static str, &'static str, Vec<&'static str>)> {
    let visual = vec!["Sichtprüfung äußerer Zustand", "Funktion", "Kennzeichnung lesbar"];
    vec![
        ("mask-check", "Prüfung Vollmaske", "Mask inspection", Some(6), "periodic", "competent-person", vec!["Dichtheit", "Ausatemventil", "Sichtscheibe"]),
        ("mask-after-use", "Reinigung und Prüfung nach Gebrauch", "Cleaning and check after use", None, "after-use", "competent-person", vec![]),
        ("scba-check", "Sicht- und Funktionsprüfung", "Visual and function check", Some(6), "periodic", "competent-person", vec!["Hochdruckdichtheit", "Warnsignal", "Lungenautomat"]),
        ("scba-overhaul", "Grundüberholung", "Overhaul", Some(72), "periodic", "expert", vec![]),
        ("scba-after-use", "Prüfung nach Gebrauch", "Check after use", None, "after-use", "competent-person", vec![]),
        ("demand-valve-check", "Prüfung Lungenautomat", "Demand valve inspection", Some(6), "periodic", "competent-person", vec!["Dichtheit", "Funktion Überdruck", "Warnsignal", "Mitteldruckanschluss"]),
        ("cylinder-check", "Sichtprüfung", "Visual check", Some(1), "periodic", "competent-person", vec![]),
        ("cylinder-pressure", "Festigkeitsprüfung", "Pressure test", Some(60), "periodic", "expert", vec![]),
        ("csa-check", "Prüfung", "Inspection", Some(12), "periodic", "competent-person", vec![]),
        ("csa-leak", "Dichtheitsprüfung", "Leak test", Some(12), "periodic", "competent-person", vec![]),
        ("hose-washing", "Druckprüfung nach Wäsche", "Pressure test after washing", None, "after-washing", "competent-person", vec!["Schlauchkörper ohne Beschädigung", "Kupplungen und Dichtungen", "Druckprobe ohne Leckage"]),
        ("suction-hose-annual", "Jährliche Prüfung Saugschlauch", "Annual inspection of suction hose", Some(12), "periodic", "competent-person", vec!["Verformung und Beschädigung des Schlauchkörpers", "Spiralverstärkung und Wandung", "Kupplungen und Dichtungen", "Vakuum- und Dichtheitsprobe", "Kennzeichnung lesbar"]),
        ("rescue-annual", "Jährliche Prüfung Rettungsgerät", "Annual inspection of rescue tool", Some(12), "periodic", "competent-person", vec!["Hydraulikschläuche und Kupplungen (Beschädigung, Alter)", "Dichtheit, keine Leckage", "Druckbegrenzung und Funktion", "Schneid- und Spreizelemente (Verschleiß, Risse)", "Funktion unter Last", "Kennzeichnung lesbar"]),
        ("lifting-bag-annual", "Jährliche Prüfung Hebekissen", "Annual inspection of lifting bag", Some(12), "periodic", "competent-person", vec!["Hülle ohne Risse und Schnitte", "Anschlüsse und Schläuche", "Steuergerät und Druckminderer", "Funktionsprüfung mit Druck", "Kennzeichnung lesbar"]),
        ("chainsaw-annual", "Jährliche Prüfung Motorsäge", "Annual inspection of chainsaw", Some(12), "periodic", "competent-person", vec!["Kettenbremse", "Kettenfangbolzen", "Handschutz", "Gashebelsperre", "Schwingungsdämpfer", "Kette und Schwert (Verschleiß, Schärfe)", "Schalldämpfer und Funkenfänger", "Stopp-Schalter"]),
        ("submersible-pump-annual", "Jährliche Prüfung Tauchpumpe", "Annual inspection of submersible pump", Some(12), "periodic", "competent-person", vec!["Gehäuse und Anschlüsse", "Saugsieb und Laufrad", "Zuleitung und Stecker (Sichtprüfung)", "Funktionsprobe", "Kennzeichnung lesbar"]),
        ("rope-bag-annual", "Jährliche Prüfung Leinenbeutel", "Annual inspection of rope bag", Some(12), "periodic", "competent-person", vec!["Leine ohne Beschädigung, Scheuerstellen und Verschmutzung", "Befestigungsmittel und Karabiner", "Beutel und Verschluss", "Kennzeichnung und Alter der Leine"]),
        ("pump-annual", "Jährliche Prüfung Pumpe", "Annual inspection of pump", Some(12), "periodic", "competent-person", vec!["Vakuum- und Saugprobe", "Druckprobe", "Förderleistung nach Herstellerangabe", "Entlüftungseinrichtung", "Ölstand und Kraftstoffsystem", "Zündung und Elektrik"]),
        ("ladder-visual", "Sichtprüfung", "Visual check", Some(12), "periodic", "competent-person", visual.clone()),
        ("ladder-load", "Belastungsprüfung", "Load test", Some(24), "periodic", "competent-person", vec![]),
        ("rescue-load", "Belastungsprüfung", "Load test", Some(36), "periodic", "competent-person", vec![]),
        ("bag-pressure", "Druckprüfung", "Pressure test", Some(60), "periodic", "competent-person", vec![]),
        ("fall-check", "Prüfung durch Sachkundigen", "Inspection by expert", Some(12), "periodic", "fall-protection-expert", vec![]),
        ("electrical", "Elektrische Prüfung", "Electrical test", Some(12), "periodic", "electrician", vec![]),
        ("extinguisher-check", "Prüfung", "Inspection", Some(24), "periodic", "competent-person", vec![]),
        ("radio-check", "Funktionsprüfung", "Function check", Some(6), "periodic", "user", vec![]),
        ("calibration", "Kalibrierung nach Hersteller", "Calibration per manufacturer", Some(12), "periodic", "expert", vec![]),
        ("can-check", "Sichtprüfung", "Visual check", Some(6), "periodic", "competent-person", vec![]),
    ]
    .into_iter()
    .chain(vehicle_inspections().into_iter().map(|(key, de, en, months, inspector, checklist)| {
        (key, de, en, Some(months), "periodic", inspector, checklist)
    }))
    .collect()
}

fn dguv_types() -> Vec<(&'static str, &'static str, &'static str, &'static str, Vec<&'static str>, Vec<&'static str>)> {
    vec![
        ("full-face-mask", "Vollmaske", "Full face mask", "breathing", vec!["mask-check", "mask-after-use"], vec![]),
        ("scba", "Pressluftatmer", "Self-contained breathing apparatus", "breathing", vec!["scba-check", "scba-overhaul", "scba-after-use"], vec![]),
        ("demand-valve", "Lungenautomat", "Demand valve", "breathing", vec!["demand-valve-check", "scba-overhaul"], vec![]),
        ("air-cylinder", "Atemluftflasche", "Breathing air cylinder", "breathing", vec!["cylinder-check", "cylinder-pressure"], vec!["Füllmenge", "Druck"]),
        ("chemical-suit", "Chemikalienschutzanzug Typ 1", "Chemical protection suit type 1", "breathing", vec!["csa-check", "csa-leak"], vec![]),
        ("pressure-hose-b", "Druckschlauch B", "Pressure hose B", "hoses", vec!["hose-washing"], vec!["Länge"]),
        ("pressure-hose-c", "Druckschlauch C", "Pressure hose C", "hoses", vec!["hose-washing"], vec!["Länge"]),
        ("suction-hose", "Saugschlauch", "Suction hose", "hoses", vec!["suction-hose-annual"], vec![]),
        ("portable-ladder", "Tragbare Leiter", "Portable ladder", "ladders", vec!["ladder-visual", "ladder-load"], vec![]),
        ("hydraulic-rescue", "Hydraulisches Rettungsgerät", "Hydraulic rescue tool", "rescue", vec!["rescue-annual", "rescue-load"], vec![]),
        ("lifting-bag", "Hebekissen", "Lifting bag", "rescue", vec!["lifting-bag-annual", "bag-pressure"], vec![]),
        ("fall-protection", "Absturzsicherung", "Fall protection", "rescue", vec!["fall-check"], vec![]),
        ("generator", "Stromerzeuger", "Generator", "electrical", vec!["electrical"], vec![]),
        ("cable-reel", "Leitungsroller", "Cable reel", "electrical", vec!["electrical"], vec![]),
        ("floodlight", "Strahler", "Floodlight", "electrical", vec!["electrical"], vec![]),
        ("submersible-pump", "Tauchpumpe", "Submersible pump", "pumps", vec!["submersible-pump-annual", "electrical"], vec![]),
        ("rope-bag", "Leinenbeutel", "Rope bag", "rescue", vec!["rope-bag-annual"], vec![]),
        ("chainsaw", "Motorsäge", "Chainsaw", "rescue", vec!["chainsaw-annual"], vec![]),
        ("extinguisher", "Feuerlöscher", "Fire extinguisher", "extinguishers", vec!["extinguisher-check"], vec![]),
        ("portable-pump", "Tragkraftspritze", "Portable pump", "pumps", vec!["pump-annual"], vec![]),
        ("handheld-radio", "Handfunkgerät", "Handheld radio", "radio", vec!["radio-check"], vec![]),
        ("gas-detector", "Gasmessgerät", "Gas detector", "radio", vec!["calibration"], vec![]),
        ("fuel-can", "Kraftstoffkanister PE", "Fuel can PE", "consumables", vec!["can-check"], vec![]),
        ("oil-binder", "Ölbindemittel (Sack)", "Oil binder (bag)", "consumables", vec![], vec![]),
    ]
    .into_iter()
    .chain(
        vehicle_equipment_types()
            .into_iter()
            .map(|(key, de, en, keys)| (key, de, en, "vehicles", keys, vec![])),
    )
    .collect()
}

/// Nest `InspectionForm`: `none`, `document`, `fillable` (1–30 fields with unique IDs, choice fields with options) or
/// `approval` (a text in both languages). Defaults are filled in like the schema does.
fn validate_form(form: &Value) -> ApiResult<Value> {
    let kind = form.get("kind").and_then(Value::as_str).unwrap_or("none");
    match kind {
        "none" | "document" => Ok(json!({ "kind": kind })),
        "approval" => {
            let text = form.get("text").cloned().unwrap_or(json!({}));
            let de = text.get("de").and_then(Value::as_str).unwrap_or("").trim().to_string();
            let en = text.get("en").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if de.is_empty() {
                return Err(invalid("form.text.de", "Too small: expected string to have >=1 characters"));
            }
            if en.is_empty() {
                return Err(invalid("form.text.en", "Too small: expected string to have >=1 characters"));
            }
            Ok(json!({ "kind": "approval", "text": { "de": de, "en": en } }))
        }
        "fillable" => {
            let fields = form.get("fields").and_then(Value::as_array).cloned().unwrap_or_default();
            if fields.is_empty() || fields.len() > 30 {
                return Err(invalid("form.fields", "Expected between 1 and 30 fields"));
            }
            let mut ids = std::collections::HashSet::new();
            let mut out = Vec::new();
            for (i, f) in fields.iter().enumerate() {
                let path = format!("form.fields.{i}");
                let id = f.get("id").and_then(Value::as_str).unwrap_or("");
                let id_ok = !id.is_empty()
                    && id.len() <= 60
                    && id.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                    && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
                if !id_ok {
                    return Err(invalid(&format!("{path}.id"), "Invalid string: must match pattern"));
                }
                if !ids.insert(id.to_string()) {
                    return Err(invalid("form.fields", "Field IDs must be unique"));
                }
                let label = f.get("label").cloned().unwrap_or(json!({}));
                for lang in ["de", "en"] {
                    if label.get(lang).and_then(Value::as_str).is_none_or(|t| t.trim().is_empty()) {
                        return Err(invalid(&format!("{path}.label.{lang}"), "Too small: expected string to have >=1 characters"));
                    }
                }
                let field_type = f.get("type").and_then(Value::as_str).unwrap_or("text");
                if !["text", "number", "checkbox", "choice"].contains(&field_type) {
                    return Err(invalid(&format!("{path}.type"), "Invalid option"));
                }
                let choices: Vec<String> = f
                    .get("choices")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|c| c.as_str().map(|t| t.trim().to_string())).collect())
                    .unwrap_or_default();
                if choices.len() > 50 || choices.iter().any(|c| c.is_empty() || c.chars().count() > 120) {
                    return Err(invalid(&format!("{path}.choices"), "Invalid choices"));
                }
                if field_type == "choice" && choices.is_empty() {
                    return Err(invalid(&format!("{path}.choices"), "Choices required"));
                }
                out.push(json!({
                    "id": id,
                    "label": { "de": label["de"].as_str().unwrap_or("").trim(), "en": label["en"].as_str().unwrap_or("").trim() },
                    "type": field_type,
                    "unit": f.get("unit").and_then(Value::as_str).unwrap_or("").trim(),
                    "choices": choices,
                    "required": f.get("required").and_then(Value::as_bool).unwrap_or(false),
                }));
            }
            Ok(json!({ "kind": "fillable", "fields": out }))
        }
        _ => Err(invalid("form.kind", "Invalid option")),
    }
}
