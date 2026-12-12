//! Catalog writes (Nest `CatalogController`): create, update and delete entries of the catalogs.
//!
//! All need `masterdata.catalogs.manage`. Kind and key are fixed once created; entries still in use are deactivated
//! instead of deleted (`409 catalog.inUse` / `catalog.required`).

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use axum_extra::extract::CookieJar;
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{load_fields, record_created, record_deleted, record_updated, HistoryActor};
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::common::{bad_request, conflict, not_found, CATALOGS_MANAGE};
use crate::form::{open, open_at};
use crate::refs::assert_catalog_deletable;
use crate::catalog_json;

const TABLE: &str = "masterdata.catalog_entry";
const KINDS: &[&str] = &["function", "qualification", "vehicle-type", "honor", "exit-reason", "rank", "office"];
const SELECT: &str = r#"select id, kind, key, name, sort_order, active, attributes, version from masterdata.catalog_entry"#;

struct EntryInput {
    kind: String,
    key: String,
    name: Value,
    sort_order: i32,
    active: bool,
    attributes: Value,
}

/// `/^[a-z0-9][a-z0-9-]*$/`
fn is_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// `CatalogEntryInput` (Zod) plus the attribute check of `parseEntry` (`CatalogAttributes[kind]`).
fn parse_entry(body: &Value) -> ApiResult<EntryInput> {
    let mut f = open(body)?;
    let kind = f.choice("kind", KINDS, None);
    let key = match f.raw("key") {
        Some(Value::String(k)) if is_key(k) => k.clone(),
        Some(Value::String(_)) => {
            f.fail("key", "invalid_format", "Invalid string: must match pattern /^[a-z0-9][a-z0-9-]*$/");
            String::new()
        }
        _ => {
            f.fail("key", "invalid_type", "Invalid input: expected string");
            String::new()
        }
    };
    let mut name = json!({});
    match f.child("name") {
        Some(mut n) => {
            let de = n.string_raw("de");
            let en = n.string_raw("en");
            name = json!({ "de": de, "en": en });
            f.absorb(n);
        }
        None => {
            if !f.has_key("name") {
                f.fail("name", "invalid_type", "Invalid input: expected object, received undefined");
            }
        }
    }
    let sort_order = f.int("sortOrder", 0, i32::MIN as i64, i32::MAX as i64);
    let active = f.boolean("active", true);
    let attributes_raw = match f.raw("attributes") {
        None => json!({}),
        Some(v @ Value::Object(_)) => v.clone(),
        Some(_) => {
            f.fail("attributes", "invalid_type", "Invalid input: expected record");
            json!({})
        }
    };
    f.done()?;
    let attributes = parse_attributes(&kind, &attributes_raw)?;
    Ok(EntryInput { kind, key, name, sort_order, active, attributes })
}

/// `CatalogAttributes[kind]`: known fields with their defaults, unknown ones dropped.
fn parse_attributes(kind: &str, raw: &Value) -> ApiResult<Value> {
    let mut f = open_at(raw, "attributes")?;
    let attributes = match kind {
        "function" => json!({ "abbreviation": f.text("abbreviation", "") }),
        "qualification" => json!({ "validityMonths": f.opt_int("validityMonths", 1, i32::MAX as i64) }),
        "vehicle-type" => json!({
            "crew": f.text("crew", ""),
            "seats": f.int("seats", 0, 0, i32::MAX as i64),
            "statisticsCategory": f.opt_string_raw("statisticsCategory"),
        }),
        "rank" => json!({
            "abbreviation": f.text("abbreviation", ""),
            "level": f.int("level", 0, 0, i32::MAX as i64),
        }),
        _ => json!({}),
    };
    f.done()?;
    Ok(attributes)
}

async fn entry_dto(conn: &mut PgConnection, id: Uuid) -> ApiResult<Value> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("{SELECT} where id = $1")))
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(not_found)?;
    Ok(catalog_json(&row))
}

/// `POST /api/masterdata/catalog`.
pub async fn create_entry(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, CATALOGS_MANAGE).await?;
    let input = parse_entry(&body)?;
    let mut tx = auth.db.pool.begin().await?;
    let taken: bool =
        sqlx::query_scalar(r#"select exists(select 1 from masterdata.catalog_entry where kind = $1 and key = $2)"#)
            .bind(&input.kind)
            .bind(&input.key)
            .fetch_one(&mut *tx)
            .await?;
    if taken {
        return Err(conflict("catalog.keyTaken", json!({ "key": input.key })));
    }
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into masterdata.catalog_entry (id, kind, key, name, sort_order, active, attributes, version)
           values ($1, $2, $3, $4, $5, $6, $7, 1)"#,
    )
    .bind(id)
    .bind(&input.kind)
    .bind(&input.key)
    .bind(&input.name)
    .bind(input.sort_order)
    .bind(input.active)
    .bind(&input.attributes)
    .execute(&mut *tx)
    .await?;
    record_created(&mut tx, &HistoryActor::from(&user), TABLE, id, None, &[]).await?;
    let dto = entry_dto(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `PUT /api/masterdata/catalog/{id}`: kind and key are fixed once created.
pub async fn update_entry(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, CATALOGS_MANAGE).await?;
    let input = parse_entry(&body)?;
    let mut tx = auth.db.pool.begin().await?;
    let stored = sqlx::query(r#"select kind, key from masterdata.catalog_entry where id = $1 for update"#)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    if stored.get::<String, _>("kind") != input.kind || stored.get::<String, _>("key") != input.key {
        return Err(bad_request("catalog.keyImmutable", json!({})));
    }
    let before = load_fields(&mut tx, TABLE, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update masterdata.catalog_entry
           set name = $2, sort_order = $3, active = $4, attributes = $5, version = version + 1
           where id = $1"#,
    )
    .bind(id)
    .bind(&input.name)
    .bind(input.sort_order)
    .bind(input.active)
    .bind(&input.attributes)
    .execute(&mut *tx)
    .await?;
    record_updated(&mut tx, &HistoryActor::from(&user), TABLE, id, None, &before, &[]).await?;
    let dto = entry_dto(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(dto))
}

/// `DELETE /api/masterdata/catalog/{id}`: an entry nothing refers to; otherwise `409 catalog.inUse` (references per
/// module) or `409 catalog.required` (a module's code relies on the entry).
pub async fn delete_entry(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, CATALOGS_MANAGE).await?;
    let mut tx = auth.db.pool.begin().await?;
    let stored = sqlx::query(r#"select kind, key from masterdata.catalog_entry where id = $1 for update"#)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    assert_catalog_deletable(&auth.db.pool, &stored.get::<String, _>("kind"), &stored.get::<String, _>("key")).await?;
    sqlx::query(r#"delete from masterdata.catalog_entry where id = $1"#).bind(id).execute(&mut *tx).await?;
    record_deleted(&mut tx, &HistoryActor::from(&user), TABLE, id, None).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

fn bw_catalog_template() -> Vec<Value> {
    serde_json::from_str(include_str!("bw_catalog_template.json")).expect("bw catalog template")
}

/// `POST /api/masterdata/catalog/templates/bw` — adds missing BW template keys; existing entries stay untouched.
pub async fn apply_bw_template(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, CATALOGS_MANAGE).await?;
    let mut tx = auth.db.pool.begin().await?;
    let existing: HashSet<(String, String)> = sqlx::query(r#"select kind, key from masterdata.catalog_entry"#)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|r| (r.get("kind"), r.get("key")))
        .collect();
    let mut added: HashMap<String, i64> = HashMap::new();
    for raw in bw_catalog_template() {
        let input = parse_entry(&raw)?;
        if existing.contains(&(input.kind.clone(), input.key.clone())) {
            continue;
        }
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into masterdata.catalog_entry (id, kind, key, name, sort_order, active, attributes, version)
               values ($1, $2, $3, $4, $5, $6, $7, 1)"#,
        )
        .bind(id)
        .bind(&input.kind)
        .bind(&input.key)
        .bind(&input.name)
        .bind(input.sort_order)
        .bind(input.active)
        .bind(&input.attributes)
        .execute(&mut *tx)
        .await?;
        // Nest HistorySubscriber historises every flush; mirror create_entry.
        record_created(&mut tx, &HistoryActor::from(&user), TABLE, id, None, &[]).await?;
        *added.entry(input.kind).or_default() += 1;
    }
    tx.commit().await?;
    Ok(Json(json!({ "added": added })))
}

/// `GET /api/masterdata/vehicle-statistics-categories` — fixed F63–F120 of the annual statistics.
pub async fn vehicle_statistics_categories(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let _user = require_user(&auth, &jar, &headers).await?;
    let categories: Value =
        serde_json::from_str(include_str!("vehicle_statistics_categories.json")).expect("vehicle statistics");
    Ok(Json(categories))
}
