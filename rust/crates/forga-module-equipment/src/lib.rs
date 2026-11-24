//! Equipment HTTP routes (Phase 4 – read APIs aligned with Nest DTOs).

mod due;

use std::collections::HashMap;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use chrono_tz::Europe::Berlin;
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use due::{compute_dues, is_blocked, with_intervals, LastInspection};

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/equipment/categories", get(categories))
        .route("/api/equipment/types", get(types))
        .route("/api/equipment/items", get(items))
        .route("/api/equipment/defects", get(defects))
        .with_state(auth)
}

fn berlin_today() -> String {
    let now = Utc::now().with_timezone(&Berlin);
    now.date_naive().format("%Y-%m-%d").to_string()
}

async fn categories(State(auth): State<AuthState>) -> ApiResult<Json<Value>> {
    let rows = sqlx::query(
        r#"select id, key, name, parent_key, tracking, breathing_apparatus, lock_when_overdue, version
           from equipment.category order by key"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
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
        })
        .collect();
    Ok(Json(json!(items)))
}

async fn types(State(auth): State<AuthState>) -> ApiResult<Json<Value>> {
    let rows = sqlx::query(
        r#"select id, key, name, category_key, manufacturer, model, inspections, properties, version
           from equipment.equipment_type order by key"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "key": r.get::<String, _>("key"),
                "name": r.get::<Value, _>("name"),
                "categoryKey": r.get::<String, _>("category_key"),
                "manufacturer": r.get::<String, _>("manufacturer"),
                "model": r.get::<String, _>("model"),
                "inspections": r.get::<Value, _>("inspections"),
                "properties": r.get::<Value, _>("properties"),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

async fn defects(State(auth): State<AuthState>) -> ApiResult<Json<Value>> {
    let rows = sqlx::query(
        r#"select d.id, d.item_id, i.name as item_name, i.inventory_number, i.category_key, i.department_id,
                  d.description, d.inspection_id, d.finding_name, d.finding_result, d.status, d.resolution,
                  d.reported_by, d.reported_at, d.resolved_at
           from equipment.defect d
           join equipment.item i on i.id = d.item_id
           where d.status in ('reported', 'in-progress')
           order by d.reported_at desc"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let finding = match (
                r.get::<Option<String>, _>("inspection_id"),
                r.get::<Option<Value>, _>("finding_name"),
                r.get::<Option<String>, _>("finding_result"),
            ) {
                (Some(inspection_id), Some(name), Some(result)) => json!({
                    "inspectionId": inspection_id,
                    "name": name,
                    "result": result,
                }),
                _ => Value::Null,
            };
            let reported_at: chrono::DateTime<Utc> = r.get("reported_at");
            let resolved_at: Option<chrono::DateTime<Utc>> = r.get("resolved_at");
            json!({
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
                "reportedAt": reported_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "resolvedAt": resolved_at.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

async fn items(State(auth): State<AuthState>) -> ApiResult<Json<Value>> {
    let today = berlin_today();
    let type_rows = sqlx::query(
        r#"select key, inspections from equipment.equipment_type"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let type_inspections: HashMap<String, Value> = type_rows
        .into_iter()
        .map(|r| (r.get::<String, _>("key"), r.get::<Value, _>("inspections")))
        .collect();

    let locking: HashMap<String, bool> = sqlx::query(
        r#"select key, lock_when_overdue from equipment.category"#,
    )
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .map(|r| (r.get::<String, _>("key"), r.get::<bool, _>("lock_when_overdue")))
    .collect();

    let item_rows = sqlx::query(
        r#"select id, inventory_number, name, type_key, category_key, serial_number, barcode, rfid,
                  manufacturer, year_built, purchased_on, price, properties, department_id, vehicle_id,
                  station_id, loading_place, location, quantity, expires_on, inspections, interval_overrides,
                  status, triggered, retirement, for_vehicle_id, label_printed_at, notes, created_on, version
           from equipment.item
           where status <> 'retired'
           order by inventory_number
           limit 5000"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;

    let ids: Vec<Uuid> = item_rows.iter().map(|r| r.get("id")).collect();
    let mut last_by_item: HashMap<Uuid, HashMap<String, LastInspection>> = HashMap::new();
    let mut open_defects: HashMap<Uuid, i64> = HashMap::new();

    if !ids.is_empty() {
        let insp = sqlx::query(
            r#"select item_id, inspection_key, date, next_due_on, result
               from equipment.inspection
               where cancelled = false and item_id = any($1)
               order by date desc, id desc"#,
        )
        .bind(&ids)
        .fetch_all(&auth.db.pool)
        .await?;
        for r in insp {
            let item_id: Uuid = r.get("item_id");
            let key: String = r.get("inspection_key");
            let per = last_by_item.entry(item_id).or_default();
            per.entry(key).or_insert(LastInspection {
                date: r.get("date"),
                next_due_on: r.get("next_due_on"),
                result: r.get("result"),
            });
        }

        let defs = sqlx::query(
            r#"select item_id, count(*)::bigint as n
               from equipment.defect
               where status in ('reported', 'in-progress') and item_id = any($1)
               group by item_id"#,
        )
        .bind(&ids)
        .fetch_all(&auth.db.pool)
        .await?;
        for r in defs {
            open_defects.insert(r.get("item_id"), r.get("n"));
        }
    }

    let items: Vec<Value> = item_rows
        .into_iter()
        .map(|r| {
            let id: Uuid = r.get("id");
            let status: String = r.get("status");
            let type_key: Option<String> = r.get("type_key");
            let category_key: String = r.get("category_key");
            let own: Option<Value> = r.get("inspections");
            let own_inspections = own.is_some();
            let base_inspections = own.unwrap_or_else(|| {
                type_key
                    .as_ref()
                    .and_then(|k| type_inspections.get(k).cloned())
                    .unwrap_or_else(|| json!([]))
            });
            let overrides: Value = r.get("interval_overrides");
            let override_map = overrides.as_object().cloned().unwrap_or_default();
            let insp_list = base_inspections.as_array().cloned().unwrap_or_default();
            let inspections = with_intervals(&insp_list, &override_map);

            let triggered: Value = r.get("triggered");
            let triggered_map = triggered.as_object().cloned().unwrap_or_default();
            let for_vehicle: Option<String> = r.get("for_vehicle_id");
            let purchased_on: Option<String> = r.get("purchased_on");
            let created_on: String = r.get("created_on");
            let empty_last = HashMap::new();
            let last = last_by_item.get(&id).unwrap_or(&empty_last);

            let dues = if status == "retired" {
                vec![]
            } else {
                compute_dues(
                    &inspections,
                    last,
                    &triggered_map,
                    &today,
                    purchased_on.as_deref(),
                    &created_on,
                    for_vehicle.is_none(),
                )
            };
            let mut due_dates: Vec<&str> = dues
                .iter()
                .filter_map(|d| d.get("dueOn").and_then(|v| v.as_str()))
                .collect();
            due_dates.sort();
            let next_due = due_dates.first().map(|s| json!(s)).unwrap_or(Value::Null);
            let lock = locking.get(&category_key).copied().unwrap_or(false);
            let label_printed_at: Option<chrono::DateTime<Utc>> = r.get("label_printed_at");

            json!({
                "id": id.to_string(),
                "inventoryNumber": r.get::<String, _>("inventory_number"),
                "name": r.get::<String, _>("name"),
                "typeKey": type_key,
                "categoryKey": category_key,
                "serialNumber": r.get::<String, _>("serial_number"),
                "barcode": r.get::<Option<String>, _>("barcode"),
                "rfid": r.get::<Option<String>, _>("rfid"),
                "manufacturer": r.get::<String, _>("manufacturer"),
                "yearBuilt": r.get::<Option<i32>, _>("year_built"),
                "purchasedOn": purchased_on,
                "price": r.get::<Option<f64>, _>("price"),
                "properties": r.get::<Value, _>("properties"),
                "departmentId": r.get::<String, _>("department_id"),
                "vehicleId": r.get::<Option<String>, _>("vehicle_id"),
                "stationId": r.get::<Option<String>, _>("station_id"),
                "loadingPlace": r.get::<String, _>("loading_place"),
                "location": r.get::<String, _>("location"),
                "quantity": r.get::<i32, _>("quantity"),
                "expiresOn": r.get::<Option<String>, _>("expires_on"),
                "inspections": inspections,
                "ownInspections": own_inspections,
                "intervalOverrides": overrides,
                "status": status,
                "blocked": is_blocked(&dues, lock, &today),
                "labelPrintedAt": label_printed_at.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                "retirement": r.get::<Option<Value>, _>("retirement"),
                "forVehicleId": for_vehicle,
                "dues": dues,
                "nextDue": next_due,
                "openDefects": open_defects.get(&id).copied().unwrap_or(0),
                "notes": r.get::<String, _>("notes"),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}
