//! Equipment write routes (Nest `ItemsController` / `ItemsService`): create and update items, report and handle
//! defects. Every change runs in one transaction and writes `core.history` entries (`forga_core::history`).

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, Utc};
use forga_core::access::{assert_version, can_in};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::events::{self, names, EventContext};
use forga_core::guard::{require_csrf_for, require_user};
use forga_core::history::{self, HistoryActor, HistoryParent};
use forga_core::validate::{berlin_today, check_date, check_key, invalid, item_code, parse_body, parse_uuid, text};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::resolve::{
    bad, is_breathing, json_string_keys, may, not_found, require_may, Action, DEFECT, EARLIEST, INSPECTION, ITEM, READ,
    REPORT_DEFECTS, WRITE, BREATHING_WRITE,
};

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/equipment/items", post(create_item))
        .route("/api/equipment/items/{id}", put(update_item))
        .route("/api/equipment/items/{id}/defects", post(report_defect))
        .route("/api/equipment/defects/{id}", put(update_defect))
        .with_state(auth)
}

type Reply = ApiResult<(StatusCode, Json<Value>)>;

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// CSRF and session; the permission checks are the service's (the Nest controller has no `@RequirePermissions` here).
async fn session(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    Ok(user)
}

// ----- item input -----

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitialBody {
    inspection_key: String,
    date: String,
    #[serde(default)]
    next_due_on: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemBody {
    #[serde(default)]
    version: Option<i32>,
    inventory_number: String,
    name: String,
    #[serde(default)]
    type_key: Option<String>,
    category_key: String,
    #[serde(default)]
    serial_number: String,
    #[serde(default)]
    barcode: Option<String>,
    #[serde(default)]
    rfid: Option<String>,
    #[serde(default)]
    manufacturer: String,
    #[serde(default)]
    year_built: Option<i64>,
    #[serde(default)]
    purchased_on: Option<String>,
    #[serde(default)]
    price: Option<f64>,
    #[serde(default)]
    properties: BTreeMap<String, String>,
    department_id: String,
    #[serde(default)]
    vehicle_id: Option<String>,
    #[serde(default)]
    station_id: Option<String>,
    #[serde(default)]
    loading_place: String,
    #[serde(default)]
    location: String,
    #[serde(default = "one")]
    quantity: i64,
    #[serde(default)]
    expires_on: Option<String>,
    /// Own catalog keys; `null` = inspections of the type.
    #[serde(default)]
    inspection_keys: Option<Vec<String>>,
    #[serde(default)]
    interval_overrides: BTreeMap<String, i64>,
    #[serde(default)]
    initial_inspections: Vec<InitialBody>,
    #[serde(default)]
    notes: String,
}

fn one() -> i64 {
    1
}

struct Initial {
    key: String,
    date: String,
    next_due_on: Option<String>,
}

struct ItemFields {
    version: Option<i32>,
    inventory_number: String,
    name: String,
    type_key: Option<String>,
    category_key: String,
    serial_number: String,
    barcode: Option<String>,
    rfid: Option<String>,
    manufacturer: String,
    year_built: Option<i32>,
    purchased_on: Option<String>,
    price: Option<f64>,
    properties: Value,
    department_id: String,
    vehicle_id: Option<String>,
    station_id: Option<String>,
    loading_place: String,
    location: String,
    quantity: i32,
    expires_on: Option<String>,
    inspection_keys: Option<Value>,
    interval_overrides: Value,
    initial: Vec<Initial>,
    notes: String,
}

fn optional_uuid(path: &str, value: &Option<String>) -> ApiResult<Option<String>> {
    value.as_deref().map(|v| parse_uuid(path, v).map(|u| u.to_string())).transpose()
}

fn optional_date(path: &str, value: &Option<String>) -> ApiResult<()> {
    if let Some(date) = value {
        check_date(path, date)?;
    }
    Ok(())
}

fn nonempty(path: &str, value: &str) -> ApiResult<String> {
    let value = text(path, value, usize::MAX)?;
    if value.is_empty() {
        return Err(invalid(path, "Too small: expected string to have >=1 characters"));
    }
    Ok(value)
}

fn item_fields(body: ItemBody) -> ApiResult<ItemFields> {
    let inventory_number = nonempty("inventoryNumber", &body.inventory_number)?;
    let name = nonempty("name", &body.name)?;
    if let Some(type_key) = &body.type_key {
        check_key("typeKey", type_key)?;
    }
    check_key("categoryKey", &body.category_key)?;
    let year_built = match body.year_built {
        None => None,
        Some(y) if (1900..=2100).contains(&y) => Some(y as i32),
        Some(_) => return Err(invalid("yearBuilt", "Expected a whole number between 1900 and 2100")),
    };
    optional_date("purchasedOn", &body.purchased_on)?;
    optional_date("expiresOn", &body.expires_on)?;
    if body.price.is_some_and(|p| p < 0.0) {
        return Err(invalid("price", "Too small: expected number to be >=0"));
    }
    let department_id = parse_uuid("departmentId", &body.department_id)?.to_string();
    let vehicle_id = optional_uuid("vehicleId", &body.vehicle_id)?;
    let station_id = optional_uuid("stationId", &body.station_id)?;
    if vehicle_id.is_some() && station_id.is_some() {
        return Err(invalid("stationId", "Vehicle or station"));
    }
    if body.quantity < 0 || body.quantity > i32::MAX as i64 {
        return Err(invalid("quantity", "Too small: expected number to be >=0"));
    }
    let inspection_keys = match &body.inspection_keys {
        None => None,
        Some(list) => {
            for (i, key) in list.iter().enumerate() {
                check_key(&format!("inspectionKeys.{i}"), key)?;
            }
            Some(json!(list))
        }
    };
    let mut overrides = serde_json::Map::new();
    for (key, months) in &body.interval_overrides {
        if !(1..=240).contains(months) {
            return Err(invalid(&format!("intervalOverrides.{key}"), "Expected a whole number between 1 and 240"));
        }
        overrides.insert(key.clone(), json!(months));
    }
    let mut initial = Vec::new();
    for (i, entry) in body.initial_inspections.iter().enumerate() {
        if entry.inspection_key.is_empty() {
            return Err(invalid(&format!("initialInspections.{i}.inspectionKey"), "Too small: expected string to have >=1 characters"));
        }
        check_date(&format!("initialInspections.{i}.date"), &entry.date)?;
        optional_date(&format!("initialInspections.{i}.nextDueOn"), &entry.next_due_on)?;
        initial.push(Initial { key: entry.inspection_key.clone(), date: entry.date.clone(), next_due_on: entry.next_due_on.clone() });
    }
    Ok(ItemFields {
        version: body.version,
        inventory_number,
        name,
        type_key: body.type_key,
        category_key: body.category_key,
        serial_number: text("serialNumber", &body.serial_number, usize::MAX)?,
        barcode: item_code("barcode", &body.barcode, false)?,
        rfid: item_code("rfid", &body.rfid, true)?,
        manufacturer: text("manufacturer", &body.manufacturer, usize::MAX)?,
        year_built,
        purchased_on: body.purchased_on,
        price: body.price,
        properties: json!(body.properties),
        department_id,
        vehicle_id,
        station_id,
        loading_place: text("loadingPlace", &body.loading_place, usize::MAX)?,
        location: text("location", &body.location, usize::MAX)?,
        quantity: body.quantity as i32,
        expires_on: body.expires_on,
        inspection_keys,
        interval_overrides: Value::Object(overrides),
        initial,
        notes: text("notes", &body.notes, usize::MAX)?,
    })
}

/// Named places must be configured under `equipment.settings.locations`; an unchanged legacy value stays allowed.
async fn assert_location(conn: &mut PgConnection, location: &str, previous: Option<&str>) -> ApiResult<()> {
    if location.is_empty() || Some(location) == previous {
        return Ok(());
    }
    let value: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'equipment.settings'")
        .fetch_optional(conn)
        .await?;
    let known = value
        .as_ref()
        .and_then(|v| v.get("locations"))
        .and_then(Value::as_array)
        .is_some_and(|l| l.iter().any(|v| v.as_str() == Some(location)));
    if !known {
        return Err(bad("equipment.unknownLocation", json!({ "value": location })));
    }
    Ok(())
}

/// An inspection lies in the past (or today), not before 1900 or the purchase; its next due date after it.
fn check_dates(date: &str, next_due_on: Option<&str>, purchased_on: Option<&str>) -> ApiResult<()> {
    if date > berlin_today().as_str() {
        return Err(bad("equipment.inspectionInFuture", json!({ "date": date })));
    }
    if date < EARLIEST {
        return Err(bad("equipment.dateTooEarly", json!({ "date": date })));
    }
    if let Some(purchased) = purchased_on {
        if date < purchased {
            return Err(bad("equipment.inspectionBeforePurchase", json!({ "date": date, "purchasedOn": purchased })));
        }
    }
    if let Some(next) = next_due_on {
        if next <= date {
            return Err(bad("equipment.nextDueNotAfterDate", json!({ "date": date, "nextDueOn": next })));
        }
    }
    Ok(())
}

async fn taken(conn: &mut PgConnection, column: &str, value: &str, except: Option<Uuid>) -> ApiResult<bool> {
    let sql = format!("select exists(select 1 from equipment.item where {column} = $1 and ($2::uuid is null or id <> $2))");
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str())).bind(value).bind(except).fetch_one(conn).await?)
}

/// Nest `ItemsService.validate`: unique number and codes, known category and type, dates, inspection keys, location.
async fn validate(conn: &mut PgConnection, f: &ItemFields, id: Option<Uuid>) -> ApiResult<()> {
    if taken(conn, "inventory_number", &f.inventory_number, id).await? {
        return Err(bad("equipment.inventoryNumberTaken", json!({ "value": f.inventory_number })));
    }
    for (column, value) in [("barcode", &f.barcode), ("rfid", &f.rfid)] {
        if let Some(value) = value {
            if taken(conn, column, value, id).await? {
                return Err(bad("codes.taken", json!({ "field": column, "value": value })));
            }
        }
    }
    let category: bool = sqlx::query_scalar("select exists(select 1 from equipment.category where key = $1)")
        .bind(&f.category_key)
        .fetch_one(&mut *conn)
        .await?;
    if !category {
        return Err(bad("equipment.unknownCategory", json!({ "key": f.category_key })));
    }
    let mut type_keys: Option<Vec<String>> = None;
    if let Some(type_key) = &f.type_key {
        let found: Option<Value> = sqlx::query_scalar("select inspection_keys from equipment.equipment_type where key = $1")
            .bind(type_key)
            .fetch_optional(&mut *conn)
            .await?;
        match found {
            Some(list) => type_keys = Some(json_string_keys(list)),
            None => return Err(bad("equipment.unknownType", json!({ "key": type_key }))),
        }
    }
    if let Some(date) = &f.purchased_on {
        if date.as_str() > berlin_today().as_str() {
            return Err(bad("equipment.purchaseInFuture", json!({ "date": date })));
        }
        if date.as_str() < EARLIEST {
            return Err(bad("equipment.dateTooEarly", json!({ "date": date })));
        }
    }
    if let Some(own) = &f.inspection_keys {
        for key in json_string_keys(own.clone()) {
            let ok: bool = sqlx::query_scalar("select exists(select 1 from equipment.inspection_type where key = $1)")
                .bind(&key)
                .fetch_one(&mut *conn)
                .await?;
            if !ok {
                return Err(bad("equipment.unknownInspection", json!({ "key": key })));
            }
        }
    }
    // Overrides and initial inspections only for inspection types of the item.
    let keys = f
        .inspection_keys
        .as_ref()
        .map(|v| json_string_keys(v.clone()))
        .or(type_keys)
        .unwrap_or_default();
    let override_keys = f.interval_overrides.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default();
    let initial_keys = f.initial.iter().map(|i| i.key.clone());
    for key in override_keys.into_iter().chain(initial_keys) {
        if !keys.iter().any(|k| k == &key) {
            return Err(bad("equipment.unknownInspection", json!({ "key": key })));
        }
    }
    for entry in &f.initial {
        check_dates(&entry.date, entry.next_due_on.as_deref(), f.purchased_on.as_deref())?;
    }
    let previous: Option<String> = match id {
        Some(id) => sqlx::query_scalar("select location from equipment.item where id = $1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?,
        None => None,
    };
    assert_location(conn, &f.location, previous.as_deref()).await
}

/// Creating: `equipment.write` in the department, for breathing apparatus categories also `equipment.breathing.write`.
async fn create_item(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let f = item_fields(parse_body(body)?)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    require_may(&user, Action::Write, &f.department_id, is_breathing(&mut tx, &f.category_key).await?)?;
    validate(&mut tx, &f, None).await?;
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into equipment.item
           (id, inventory_number, name, type_key, category_key, serial_number, barcode, rfid, manufacturer, year_built,
            purchased_on, price, properties, department_id, vehicle_id, station_id, loading_place, location, quantity,
            expires_on, inspection_keys, interval_overrides, status, triggered, retirement, for_vehicle_id,
            label_printed_at, notes, created_on, version)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22,
                   'ready', '{}'::jsonb, null, null, null, $23, $24, 1)"#,
    )
    .bind(id)
    .bind(&f.inventory_number)
    .bind(&f.name)
    .bind(&f.type_key)
    .bind(&f.category_key)
    .bind(&f.serial_number)
    .bind(&f.barcode)
    .bind(&f.rfid)
    .bind(&f.manufacturer)
    .bind(f.year_built)
    .bind(&f.purchased_on)
    .bind(f.price)
    .bind(&f.properties)
    .bind(&f.department_id)
    .bind(&f.vehicle_id)
    .bind(&f.station_id)
    .bind(&f.loading_place)
    .bind(&f.location)
    .bind(f.quantity)
    .bind(&f.expires_on)
    .bind(&f.inspection_keys)
    .bind(&f.interval_overrides)
    .bind(&f.notes)
    .bind(berlin_today())
    .execute(&mut *tx)
    .await?;
    history::record_created_skipping(&mut tx, &actor, ITEM, id, None, &[], &["retirement", "labelPrintedAt"]).await?;
    // Inspections done before the item was recorded, so its due dates start from them.
    for entry in &f.initial {
        let inspection_id = Uuid::now_v7();
        sqlx::query(
            r#"insert into equipment.inspection
               (id, item_id, inspection_key, date, next_due_on, result, recorded_by, inspector_company, checklist,
                measurements, notes, qualification_warning, cancelled, change_reason)
               values ($1, $2, $3, $4, $5, 'passed', $6, '', '[]'::jsonb, '', '', false, false, '')"#,
        )
        .bind(inspection_id)
        .bind(id)
        .bind(&entry.key)
        .bind(&entry.date)
        .bind(&entry.next_due_on)
        .bind(&user.display_name)
        .execute(&mut *tx)
        .await?;
        history::record_created_skipping(
            &mut tx,
            &actor,
            INSPECTION,
            inspection_id,
            Some(HistoryParent::new(ITEM, id)),
            &[("itemId", "item")],
            &["inspectorPersonId", "clearedTrigger"],
        )
        .await?;
    }
    tx.commit().await?;
    let dto = crate::item_dtos(&auth, Some(&[id])).await?.into_iter().next().ok_or_else(not_found)?;
    Ok((StatusCode::CREATED, Json(dto)))
}

/// Editing: write permission for the item as it is and as it will be (department and category, breathing apparatus
/// included).
async fn update_item(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let f = item_fields(parse_body(body)?)?;
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let row = sqlx::query("select department_id, category_key, version from equipment.item where id = $1 for update")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    let department: String = row.get("department_id");
    let category: String = row.get("category_key");
    // Readers and those who may report defects see the item; others get 404.
    if !(can_in(&user, READ, &department) || can_in(&user, REPORT_DEFECTS, &department)) {
        return Err(not_found());
    }
    require_may(&user, Action::Write, &department, is_breathing(&mut tx, &category).await?)?;
    assert_version(row.get("version"), f.version)?;
    require_may(&user, Action::Write, &f.department_id, is_breathing(&mut tx, &f.category_key).await?)?;
    validate(&mut tx, &f, Some(id)).await?;
    let before = history::load_fields(&mut tx, ITEM, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update equipment.item set inventory_number = $2, name = $3, type_key = $4, category_key = $5,
               serial_number = $6, barcode = $7, rfid = $8, manufacturer = $9, year_built = $10, purchased_on = $11,
               price = $12, properties = $13, department_id = $14, vehicle_id = $15, station_id = $16,
               loading_place = $17, location = $18, quantity = $19, expires_on = $20, inspection_keys = $21,
               interval_overrides = $22, notes = $23
           where id = $1"#,
    )
    .bind(id)
    .bind(&f.inventory_number)
    .bind(&f.name)
    .bind(&f.type_key)
    .bind(&f.category_key)
    .bind(&f.serial_number)
    .bind(&f.barcode)
    .bind(&f.rfid)
    .bind(&f.manufacturer)
    .bind(f.year_built)
    .bind(&f.purchased_on)
    .bind(f.price)
    .bind(&f.properties)
    .bind(&f.department_id)
    .bind(&f.vehicle_id)
    .bind(&f.station_id)
    .bind(&f.loading_place)
    .bind(&f.location)
    .bind(f.quantity)
    .bind(&f.expires_on)
    .bind(&f.inspection_keys)
    .bind(&f.interval_overrides)
    .bind(&f.notes)
    .execute(&mut *tx)
    .await?;
    if history::record_updated(&mut tx, &actor, ITEM, id, None, &before, &[]).await? {
        history::bump_version(&mut tx, ITEM, id).await?;
    }
    tx.commit().await?;
    let dto = crate::item_dtos(&auth, Some(&[id])).await?.into_iter().next().ok_or_else(not_found)?;
    Ok((StatusCode::OK, Json(dto)))
}

// ----- defects -----

async fn defect_dto(conn: &mut PgConnection, id: Uuid) -> ApiResult<Value> {
    let r = sqlx::query(
        r#"select d.id, d.item_id, i.name as item_name, i.inventory_number, i.category_key, i.department_id,
                  d.description, d.inspection_id, d.finding_name, d.finding_result, d.status, d.resolution,
                  d.reported_by, d.reported_at, d.resolved_at
           from equipment.defect d join equipment.item i on i.id = d.item_id
           where d.id = $1"#,
    )
    .bind(id)
    .fetch_optional(conn)
    .await?
    .ok_or_else(not_found)?;
    let finding = match (
        r.get::<Option<String>, _>("inspection_id"),
        r.get::<Option<Value>, _>("finding_name"),
        r.get::<Option<String>, _>("finding_result"),
    ) {
        (Some(inspection_id), Some(name), Some(result)) => json!({ "inspectionId": inspection_id, "name": name, "result": result }),
        _ => Value::Null,
    };
    Ok(json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "itemId": r.get::<Uuid, _>("item_id").to_string(),
        "itemName": r.get::<String, _>("item_name"),
        "inventoryNumber": r.get::<String, _>("inventory_number"),
        "categoryKey": r.get::<String, _>("category_key"),
        "departmentId": r.get::<String, _>("department_id"),
        "description": r.get::<String, _>("description"),
        "finding": finding,
        "status": r.get::<String, _>("status"),
        "resolution": r.get::<String, _>("resolution"),
        "reportedBy": r.get::<String, _>("reported_by"),
        "reportedAt": iso(r.get("reported_at")),
        "resolvedAt": r.get::<Option<DateTime<Utc>>, _>("resolved_at").map(iso),
    }))
}

#[derive(Deserialize)]
struct DefectBody {
    description: String,
}

/// Every member allowed to report defects in the department of the item, e.g. via QR code.
async fn report_defect(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let body: DefectBody = parse_body(body)?;
    let description = text("description", &body.description, usize::MAX)?;
    if description.chars().count() < 3 {
        return Err(invalid("description", "Too small: expected string to have >=3 characters"));
    }
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let row = sqlx::query("select department_id, category_key from equipment.item where id = $1")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(not_found)?;
    let department: String = row.get("department_id");
    if !(can_in(&user, READ, &department) || can_in(&user, REPORT_DEFECTS, &department)) {
        return Err(not_found());
    }
    let breathing = is_breathing(&mut tx, &row.get::<String, _>("category_key")).await?;
    if !can_in(&user, REPORT_DEFECTS, &department) && !may(&user, Action::Write, &department, breathing) {
        let mut error = ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden");
        error.body.permissions = Some(vec![REPORT_DEFECTS.to_string()]);
        return Err(error);
    }
    let defect_id = Uuid::now_v7();
    sqlx::query(
        r#"insert into equipment.defect
           (id, item_id, description, status, resolution, reported_by, reported_by_user_id, reported_at, version)
           values ($1, $2, $3, 'reported', '', $4, $5, now(), 1)"#,
    )
    .bind(defect_id)
    .bind(id)
    .bind(&description)
    .bind(&user.display_name)
    .bind(user.id.to_string())
    .execute(&mut *tx)
    .await?;
    history::record_created_skipping(
        &mut tx,
        &actor,
        DEFECT,
        defect_id,
        Some(HistoryParent::new(ITEM, id)),
        &[("itemId", "item")],
        &["inspectionId", "findingName", "findingResult", "resolvedAt"],
    )
    .await?;
    let dto = defect_dto(&mut tx, defect_id).await?;
    tx.commit().await?;
    events::publish(
        &EventContext::from(&auth),
        names::EQUIPMENT_DEFECT_REPORTED,
        json!({
            "defectId": defect_id.to_string(),
            "itemId": id.to_string(),
            "departmentId": department,
            "description": description,
        }),
    )
    .await;
    Ok((StatusCode::CREATED, Json(dto)))
}

#[derive(Deserialize)]
struct DefectUpdateBody {
    status: String,
    #[serde(default)]
    resolution: String,
}

/// Sets the status of an item (history entry and version); nothing happens when it is the status already.
/// Returns the previous status when it changed (Nest `setStatus` → publish `statusChanged` after commit).
async fn set_status(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    item_id: Uuid,
    current: &mut String,
    status: &str,
) -> ApiResult<Option<String>> {
    if current == status {
        return Ok(None);
    }
    let previous = current.clone();
    let before = history::load_fields(conn, ITEM, item_id, &[], &[]).await?.unwrap_or_default();
    sqlx::query("update equipment.item set status = $2 where id = $1")
        .bind(item_id)
        .bind(status)
        .execute(&mut *conn)
        .await?;
    if history::record_updated(conn, actor, ITEM, item_id, None, &before, &[]).await? {
        history::bump_version(conn, ITEM, item_id).await?;
    }
    *current = status.to_string();
    Ok(Some(previous))
}

/// Handles a defect. "Fixed" needs a resolution; unless another defect is open, the item then waits for an inspection
/// ("in inspection"), which sets it ready when passed. An item without inspection types is ready right away.
async fn update_defect(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let body: DefectUpdateBody = parse_body(body)?;
    if !["reported", "in-progress", "fixed", "retired"].contains(&body.status.as_str()) {
        return Err(invalid("status", "Invalid option: expected one of \"reported\"|\"in-progress\"|\"fixed\"|\"retired\""));
    }
    let resolution = text("resolution", &body.resolution, usize::MAX)?;
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let row = sqlx::query(
        r#"select d.item_id, i.department_id, i.category_key, i.status as item_status, i.type_key,
                  i.inspection_keys as own_keys
           from equipment.defect d join equipment.item i on i.id = d.item_id
           where d.id = $1 for update of d, i"#,
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(not_found)?;
    let department: String = row.get("department_id");
    if !(can_in(&user, READ, &department) || can_in(&user, BREATHING_WRITE, &department)) {
        return Err(not_found());
    }
    let item_id: Uuid = row.get("item_id");
    require_may(&user, Action::Write, &department, is_breathing(&mut tx, &row.get::<String, _>("category_key")).await?)?;
    if body.status == "fixed" && resolution.is_empty() {
        return Err(bad("equipment.resolutionRequired", json!({})));
    }
    let mut item_status: String = row.get("item_status");
    let before = history::load_fields(&mut tx, DEFECT, id, &[("itemId", "item")], &[]).await?.unwrap_or_default();
    let resolved = body.status == "fixed" || body.status == "retired";
    sqlx::query(
        "update equipment.defect set status = $2, resolution = $3, resolved_at = case when $4 then now() else null end where id = $1",
    )
    .bind(id)
    .bind(&body.status)
    .bind(&resolution)
    .bind(resolved)
    .execute(&mut *tx)
    .await?;
    // Nest `setStatus(…, after)`: collect status moves and publish after commit.
    let mut status_events: Vec<(String, String)> = Vec::new();
    if body.status == "in-progress" && item_status != "retired" {
        if let Some(previous) = set_status(&mut tx, &actor, item_id, &mut item_status, "in-repair").await? {
            status_events.push((previous, item_status.clone()));
        }
    }
    if body.status == "fixed" && (item_status == "defective" || item_status == "in-repair") {
        let others: i64 = sqlx::query_scalar(
            "select count(*) from equipment.defect where item_id = $1 and status in ('reported', 'in-progress') and id <> $2",
        )
        .bind(item_id)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        let own: Option<Value> = row.get("own_keys");
        let keys = match own {
            Some(list) => json_string_keys(list),
            None => match row.get::<Option<String>, _>("type_key") {
                Some(type_key) => {
                    let v: Option<Value> =
                        sqlx::query_scalar("select inspection_keys from equipment.equipment_type where key = $1")
                            .bind(type_key)
                            .fetch_optional(&mut *tx)
                            .await?;
                    v.map(json_string_keys).unwrap_or_default()
                }
                None => vec![],
            },
        };
        let to_inspect = !keys.is_empty();
        if others == 0 {
            if let Some(previous) = set_status(
                &mut tx,
                &actor,
                item_id,
                &mut item_status,
                if to_inspect { "in-inspection" } else { "ready" },
            )
            .await?
            {
                status_events.push((previous, item_status.clone()));
            }
        }
    }
    if history::record_updated(&mut tx, &actor, DEFECT, id, Some(HistoryParent::new(ITEM, item_id)), &before, &[("itemId", "item")]).await? {
        history::bump_version(&mut tx, DEFECT, id).await?;
    }
    let dto = defect_dto(&mut tx, id).await?;
    tx.commit().await?;
    for (previous, status) in status_events {
        events::publish(
            &EventContext::from(&auth),
            names::EQUIPMENT_ITEM_STATUS_CHANGED,
            json!({ "itemId": item_id.to_string(), "previous": previous, "status": status }),
        )
        .await;
    }
    Ok((StatusCode::OK, Json(dto)))
}
