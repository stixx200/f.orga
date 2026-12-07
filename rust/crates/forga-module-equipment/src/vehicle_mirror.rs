//! One equipment item per vehicle of the master data (Nest `vehicles/vehicle-mirror.service.ts` and
//! `equipment-contracts/vehicle-mirror.ts`): the item carries inspections (HU, UVV), defects and documents of the
//! vehicle. `POST equipment/vehicles/sync` reconciles all vehicles, `masterdata.vehicle.changed` reconciles one.
//!
//! Without a request user (the event handler) the history entries are written for the system actor; in Nest the
//! request context stays active for in-process events, so the user shows up there (see `rust-port-abweichungen.md`).

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::events::{self, names, EventContext};
use forga_core::guard::{require_csrf_for, require_user};
use forga_core::history::{self, HistoryActor, HistoryParent};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::catalog::{ensure_vehicle_equipment, require_settings, vehicle_template_type};
use crate::resolve::{not_found, DEFECT, ITEM};

/// Attachments of a vehicle item (registration papers, HU reports, insurance): per item, not shared per group.
pub const VEHICLE_DOCUMENTS: &str = "equipment.vehicle-document";
/// Marks a retirement made by the mirror (the vehicle was retired); only such a retirement is undone again.
pub const VEHICLE_RETIREMENT_DISPOSITION: &str = "vehicle-retired";
const VEHICLE_ITEM_TYPES: [&str; 3] = ["fire-vehicle", "fire-vehicle-light", "fire-vehicle-medium"];
const VEHICLE_CATEGORY_KEY: &str = "vehicles";

/// Fields of a master data vehicle that the equipment item of the vehicle mirrors.
#[derive(Debug, Clone)]
pub struct MirrorVehicle {
    pub id: String,
    pub designation: String,
    pub radio_call_sign: String,
    pub license_plate: String,
    pub vehicle_type: String,
    pub department_id: String,
    pub station_id: Option<String>,
    pub status: String,
}

/// Fields of an equipment item that matter for the mirror.
#[derive(Debug, Clone)]
pub struct MirrorItem {
    pub id: String,
    pub inventory_number: String,
    pub name: String,
    pub type_key: Option<String>,
    pub category_key: String,
    pub department_id: String,
    pub station_id: Option<String>,
    pub for_vehicle_id: Option<String>,
    pub status: String,
    /// Inspections, defects, usages or documents exist: the item may not be deleted any more.
    pub has_history: bool,
    pub retirement_disposition: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Changes {
    pub name: Option<String>,
    pub type_key: Option<String>,
    pub category_key: Option<String>,
    pub department_id: Option<String>,
    /// `Some(None)` clears the station.
    pub station_id: Option<Option<String>>,
}

impl Changes {
    fn is_empty(&self) -> bool {
        *self == Changes::default()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum MirrorAction {
    Create { vehicle_id: String, inventory_number: String, name: String, type_key: String, department_id: String, station_id: Option<String> },
    Update { item_id: String, changes: Changes },
    Retire { item_id: String, date: String },
    Reactivate { item_id: String },
    /// The vehicle is gone: an empty item is deleted, one with history is retired.
    Remove { item_id: String },
    RetireOrphan { item_id: String, date: String },
}

/// Name of the item: designation and radio call sign, e.g. "LF 10 · Florian Musterstadt 1/44".
pub fn mirror_name(designation: &str, radio_call_sign: &str) -> String {
    [designation, radio_call_sign].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
}

fn slug(value: &str) -> String {
    value.trim().split_whitespace().collect::<Vec<_>>().join("-")
}

/// Inventory number of a new vehicle item: `FZ-<radio call sign or designation>`. Designations repeat ("Anhänger"),
/// so a taken number gets the license plate, then the first 8 characters of the vehicle ID.
pub fn mirror_inventory_number(vehicle: &MirrorVehicle, taken: &HashSet<String>) -> String {
    let base = format!(
        "FZ-{}",
        slug(if vehicle.radio_call_sign.is_empty() { &vehicle.designation } else { &vehicle.radio_call_sign })
    );
    let mut candidates = vec![base.clone()];
    if !vehicle.license_plate.trim().is_empty() {
        candidates.push(format!("{base}-{}", slug(&vehicle.license_plate)));
    }
    candidates.push(format!("{base}-{}", vehicle.id.chars().take(8).collect::<String>()));
    candidates
        .into_iter()
        .find(|c| !taken.contains(c))
        .unwrap_or_else(|| format!("{base}-{}", vehicle.id))
}

/// Compares master data vehicles with the vehicle items and returns what is to be done so every vehicle has exactly
/// one item that mirrors it (Nest `planVehicleMirror`). `taken_extra` adds inventory numbers of items not in `items`.
pub fn plan_vehicle_mirror(
    vehicles: &[MirrorVehicle],
    items: &[MirrorItem],
    today: &str,
    category_of: &(dyn Fn(&str) -> String + Sync),
    taken_extra: &[String],
) -> Vec<MirrorAction> {
    let mut actions = Vec::new();
    let by_vehicle: HashMap<&str, &MirrorItem> = items
        .iter()
        .filter_map(|i| i.for_vehicle_id.as_deref().map(|v| (v, i)))
        .collect();
    let mut taken: HashSet<String> = items.iter().map(|i| i.inventory_number.clone()).collect();
    taken.extend(taken_extra.iter().cloned());
    let mut sorted: Vec<&MirrorVehicle> = vehicles.iter().collect();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));
    for vehicle in sorted {
        let type_key = vehicle_template_type(&vehicle.vehicle_type);
        let name = mirror_name(&vehicle.designation, &vehicle.radio_call_sign);
        let Some(item) = by_vehicle.get(vehicle.id.as_str()) else {
            if vehicle.status == "retired" {
                continue;
            }
            let inventory_number = mirror_inventory_number(vehicle, &taken);
            taken.insert(inventory_number.clone());
            actions.push(MirrorAction::Create {
                vehicle_id: vehicle.id.clone(),
                inventory_number,
                name,
                type_key: type_key.to_string(),
                department_id: vehicle.department_id.clone(),
                station_id: vehicle.station_id.clone(),
            });
            continue;
        };
        if vehicle.status == "retired" {
            if item.status != "retired" {
                actions.push(MirrorAction::Retire { item_id: item.id.clone(), date: today.to_string() });
            }
            continue;
        }
        if item.status == "retired" {
            if item.retirement_disposition.as_deref() == Some(VEHICLE_RETIREMENT_DISPOSITION) {
                actions.push(MirrorAction::Reactivate { item_id: item.id.clone() });
            } else {
                continue;
            }
        }
        let mut changes = Changes::default();
        if item.name != name {
            changes.name = Some(name);
        }
        if item.department_id != vehicle.department_id {
            changes.department_id = Some(vehicle.department_id.clone());
        }
        if item.station_id != vehicle.station_id {
            changes.station_id = Some(vehicle.station_id.clone());
        }
        let own_type = item.type_key.as_deref().map(|t| VEHICLE_ITEM_TYPES.contains(&t)).unwrap_or(false);
        if own_type && item.type_key.as_deref() != Some(type_key) {
            changes.type_key = Some(type_key.to_string());
            changes.category_key = Some(category_of(type_key));
        }
        if !changes.is_empty() {
            actions.push(MirrorAction::Update { item_id: item.id.clone(), changes });
        }
    }
    let known: HashSet<&str> = vehicles.iter().map(|v| v.id.as_str()).collect();
    for item in items {
        let Some(vehicle_id) = item.for_vehicle_id.as_deref() else { continue };
        if known.contains(vehicle_id) {
            continue;
        }
        if !item.has_history {
            actions.push(MirrorAction::Remove { item_id: item.id.clone() });
        } else if item.status != "retired" {
            actions.push(MirrorAction::RetireOrphan { item_id: item.id.clone(), date: today.to_string() });
        }
    }
    actions
}

/// Result of a reconciliation (Nest `MirrorResult`).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct MirrorResult {
    pub created: i64,
    pub updated: i64,
    pub retired: i64,
    pub reactivated: i64,
    pub removed: i64,
}

impl MirrorResult {
    fn to_json(&self) -> Value {
        json!({
            "created": self.created,
            "updated": self.updated,
            "retired": self.retired,
            "reactivated": self.reactivated,
            "removed": self.removed,
        })
    }
}

fn berlin_today() -> String {
    crate::berlin_today()
}

/// Number of references of the vehicle item for the deletion check of the master data: 1 while it has history
/// (Nest `VehicleMirror.blockingReferences`).
pub async fn blocking_references(pool: &sqlx::PgPool, vehicle_id: &str) -> ApiResult<i64> {
    let item: Option<String> = sqlx::query_scalar("select id::text from equipment.item where for_vehicle_id = $1")
        .bind(vehicle_id)
        .fetch_optional(pool)
        .await?;
    let Some(item) = item else { return Ok(0) };
    let with_history = items_with_history(pool, &[item]).await?;
    Ok(i64::from(!with_history.is_empty()))
}

/// Items with inspections, defects, usages or documents may not be deleted.
async fn items_with_history(pool: &sqlx::PgPool, ids: &[String]) -> ApiResult<HashSet<String>> {
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let rows: Vec<String> = sqlx::query_scalar(
        r#"select item_id::text from equipment.inspection where item_id::text = any($1)
           union select item_id::text from equipment.defect where item_id::text = any($1)
           union select item_id::text from equipment.usage where item_id::text = any($1)
           union select owner_id from core.attachment where owner_type = $2 and owner_id = any($1)"#,
    )
    .bind(ids)
    .bind(VEHICLE_DOCUMENTS)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Reconciles one vehicle (`vehicle_id`) or all vehicles with their items (Nest `VehicleMirror.reconcile`).
pub async fn reconcile(ctx: &EventContext, actor: &HistoryActor, vehicle_id: Option<&str>) -> ApiResult<MirrorResult> {
    let pool = ctx.pool();
    let mut tx = pool.begin().await?;
    ensure_vehicle_equipment(&mut tx, actor).await?;
    let vehicle_rows = sqlx::query(
        r#"select id::text as id, designation, radio_call_sign, license_plate, vehicle_type,
                  department_id::text as department_id, station_id::text as station_id, status
           from masterdata.vehicle where ($1::text is null or id::text = $1)"#,
    )
    .bind(vehicle_id)
    .fetch_all(&mut *tx)
    .await?;
    let vehicles: Vec<MirrorVehicle> = vehicle_rows
        .iter()
        .map(|r| MirrorVehicle {
            id: r.get("id"),
            designation: r.get("designation"),
            radio_call_sign: r.get("radio_call_sign"),
            license_plate: r.get("license_plate"),
            vehicle_type: r.get("vehicle_type"),
            department_id: r.get("department_id"),
            station_id: r.get("station_id"),
            status: r.get("status"),
        })
        .collect();
    let item_rows = sqlx::query(
        r#"select id::text as id, inventory_number, name, type_key, category_key, department_id, station_id,
                  for_vehicle_id, status, retirement
           from equipment.item
           where case when $1::text is null then for_vehicle_id is not null else for_vehicle_id = $1 end"#,
    )
    .bind(vehicle_id)
    .fetch_all(&mut *tx)
    .await?;
    let ids: Vec<String> = item_rows.iter().map(|r| r.get::<String, _>("id")).collect();
    let with_history = items_with_history(pool, &ids).await?;
    let items: Vec<MirrorItem> = item_rows
        .iter()
        .map(|r| {
            let id: String = r.get("id");
            let retirement: Option<Value> = r.get("retirement");
            MirrorItem {
                has_history: with_history.contains(&id),
                id,
                inventory_number: r.get("inventory_number"),
                name: r.get("name"),
                type_key: r.get("type_key"),
                category_key: r.get("category_key"),
                department_id: r.get("department_id"),
                station_id: r.get("station_id"),
                for_vehicle_id: r.get("for_vehicle_id"),
                status: r.get("status"),
                retirement_disposition: retirement
                    .as_ref()
                    .and_then(|v| v.get("disposition"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
            }
        })
        .collect();
    // Inventory numbers are unique over all items, so a full sync has to know them too.
    let taken: Vec<String> = sqlx::query_scalar("select inventory_number from equipment.item").fetch_all(&mut *tx).await?;
    let type_rows = sqlx::query("select key, category_key from equipment.equipment_type where key = any($1)")
        .bind(&VEHICLE_ITEM_TYPES[..])
        .fetch_all(&mut *tx)
        .await?;
    let categories: HashMap<String, String> = type_rows
        .iter()
        .map(|r| (r.get::<String, _>("key"), r.get::<String, _>("category_key")))
        .collect();
    let category_of = |type_key: &str| categories.get(type_key).cloned().unwrap_or_else(|| VEHICLE_CATEGORY_KEY.to_string());
    let today = berlin_today();
    let actions = plan_vehicle_mirror(&vehicles, &items, &today, &category_of, &taken);

    let mut result = MirrorResult::default();
    let mut after: Vec<Value> = Vec::new();
    let mut removed_items: Vec<String> = Vec::new();
    for action in &actions {
        apply(&mut tx, actor, action, &items, &category_of, &mut result, &mut after, &mut removed_items).await?;
    }
    tx.commit().await?;
    for event in after {
        events::publish(ctx, names::EQUIPMENT_ITEM_STATUS_CHANGED, event).await;
    }
    for item_id in removed_items {
        remove_documents(pool, &item_id).await?;
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
async fn apply(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    actor: &HistoryActor,
    action: &MirrorAction,
    items: &[MirrorItem],
    category_of: &(dyn Fn(&str) -> String + Sync),
    result: &mut MirrorResult,
    after: &mut Vec<Value>,
    removed: &mut Vec<String>,
) -> ApiResult<()> {
    let find = |id: &str| items.iter().find(|i| i.id == id);
    match action {
        MirrorAction::Create { vehicle_id, inventory_number, name, type_key, department_id, station_id } => {
            let item_id = Uuid::now_v7();
            sqlx::query(
                r#"insert into equipment.item
                   (id, inventory_number, name, type_key, category_key, serial_number, barcode, rfid, manufacturer,
                    year_built, purchased_on, price, properties, department_id, vehicle_id, station_id, loading_place,
                    location, quantity, expires_on, inspection_keys, interval_overrides, status, triggered, retirement,
                    for_vehicle_id, label_printed_at, notes, created_on, version)
                   values ($1, $2, $3, $4, $5, '', null, null, '', null, null, null, '{}'::jsonb, $6, null, $7, '', '',
                           1, null, null, '{}'::jsonb, 'ready', '{}'::jsonb, null, $8, null, '',
                           to_char((now() at time zone 'Europe/Berlin')::date, 'YYYY-MM-DD'), 1)"#,
            )
            .bind(item_id)
            .bind(inventory_number)
            .bind(name)
            .bind(type_key)
            .bind(category_of(type_key))
            .bind(department_id)
            .bind(station_id)
            .bind(vehicle_id)
            .execute(&mut **tx)
            .await?;
            history::record_created_skipping(&mut **tx, actor, ITEM, item_id, None, &[], &["retirement", "labelPrintedAt"]).await?;
            result.created += 1;
        }
        MirrorAction::Update { item_id, changes } => {
            if find(item_id).is_some() {
                let id = Uuid::parse_str(item_id).map_err(|_| not_found())?;
                let before = history::load_fields(&mut **tx, ITEM, id, &[], &[]).await?.unwrap_or_default();
                sqlx::query(
                    r#"update equipment.item set
                         name = coalesce($2, name),
                         department_id = coalesce($3, department_id),
                         station_id = case when $4 then $5 else station_id end,
                         type_key = coalesce($6, type_key),
                         category_key = coalesce($7, category_key)
                       where id = $1"#,
                )
                .bind(id)
                .bind(&changes.name)
                .bind(&changes.department_id)
                .bind(changes.station_id.is_some())
                .bind(changes.station_id.clone().flatten())
                .bind(&changes.type_key)
                .bind(&changes.category_key)
                .execute(&mut **tx)
                .await?;
                if history::record_updated(&mut **tx, actor, ITEM, id, None, &before, &[]).await? {
                    history::bump_version(&mut **tx, ITEM, id).await?;
                }
            }
            result.updated += 1;
        }
        MirrorAction::Retire { item_id, date } | MirrorAction::RetireOrphan { item_id, date } => {
            let Some(item) = find(item_id) else { return Ok(()) };
            let reason = if matches!(action, MirrorAction::Retire { .. }) { VEHICLE_RETIREMENT_DISPOSITION } else { "vehicle-deleted" };
            let id = Uuid::parse_str(item_id).map_err(|_| not_found())?;
            let retirement = json!({ "date": date, "reason": reason, "disposition": reason });
            let before = history::load_fields(&mut **tx, ITEM, id, &[], &[]).await?.unwrap_or_default();
            sqlx::query("update equipment.item set status = 'retired', retirement = $2 where id = $1")
                .bind(id)
                .bind(&retirement)
                .execute(&mut **tx)
                .await?;
            if history::record_updated(&mut **tx, actor, ITEM, id, None, &before, &[]).await? {
                history::bump_version(&mut **tx, ITEM, id).await?;
            }
            after.push(json!({ "itemId": item_id, "previous": item.status, "status": "retired" }));
            // Open defects end with the retirement, like when the item is retired by hand.
            let open: Vec<Uuid> = sqlx::query_scalar("select id from equipment.defect where item_id = $1 and status in ('reported', 'in-progress')")
                .bind(id)
                .fetch_all(&mut **tx)
                .await?;
            for defect_id in open {
                let defect_before = history::load_fields(&mut **tx, DEFECT, defect_id, &[("itemId", "item")], &[]).await?.unwrap_or_default();
                sqlx::query("update equipment.defect set status = 'retired', resolved_at = now() where id = $1")
                    .bind(defect_id)
                    .execute(&mut **tx)
                    .await?;
                if history::record_updated(&mut **tx, actor, DEFECT, defect_id, Some(HistoryParent::new(ITEM, id)), &defect_before, &[("itemId", "item")]).await? {
                    history::bump_version(&mut **tx, DEFECT, defect_id).await?;
                }
            }
            result.retired += 1;
        }
        MirrorAction::Reactivate { item_id } => {
            let Some(item) = find(item_id) else { return Ok(()) };
            let id = Uuid::parse_str(item_id).map_err(|_| not_found())?;
            let before = history::load_fields(&mut **tx, ITEM, id, &[], &[]).await?.unwrap_or_default();
            after.push(json!({ "itemId": item_id, "previous": item.status, "status": "ready" }));
            sqlx::query("update equipment.item set status = 'ready', retirement = null where id = $1").bind(id).execute(&mut **tx).await?;
            if history::record_updated(&mut **tx, actor, ITEM, id, None, &before, &[]).await? {
                history::bump_version(&mut **tx, ITEM, id).await?;
            }
            result.reactivated += 1;
        }
        MirrorAction::Remove { item_id } => {
            if find(item_id).is_some() {
                let id = Uuid::parse_str(item_id).map_err(|_| not_found())?;
                sqlx::query("delete from equipment.item where id = $1").bind(id).execute(&mut **tx).await?;
                removed.push(item_id.clone());
            }
            result.removed += 1;
        }
    }
    Ok(())
}

/// The documents and the whole history of a deleted vehicle item go with it (Nest `removeDocuments`).
async fn remove_documents(pool: &sqlx::PgPool, item_id: &str) -> ApiResult<()> {
    sqlx::query("delete from core.attachment where owner_type = $1 and owner_id = $2")
        .bind(VEHICLE_DOCUMENTS)
        .bind(item_id)
        .execute(pool)
        .await?;
    sqlx::query(
        r#"delete from core.history where (entity = 'equipment.item' and entity_id = $1)
           or (parent_entity = 'equipment.item' and parent_id = $1)"#,
    )
    .bind(item_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Registers the handler that follows `masterdata.vehicle.changed` (Nest `VehicleMirror.onModuleInit`).
pub fn register_events() {
    events::subscribe(names::MASTERDATA_VEHICLE_CHANGED, "equipment.vehicleMirror", |ctx, payload| async move {
        let vehicle_id = payload.get("vehicleId").and_then(Value::as_str).unwrap_or_default().to_string();
        if vehicle_id.is_empty() {
            return Ok(());
        }
        reconcile(&ctx, &HistoryActor::system(), Some(&vehicle_id))
            .await
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("{e}"))
    });
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/equipment/vehicles/sync", post(sync))
        .route("/api/equipment/vehicles/{vehicle_id}/item", get(item).post(ensure))
        .with_state(auth)
}

async fn sync(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = require_settings(&auth, &jar, &headers).await?;
    let result = reconcile(&EventContext::from(&auth), &HistoryActor::from(&user), None).await?;
    Ok((StatusCode::OK, Json(result.to_json())))
}

/// The item of a vehicle (`forVehicleId`); 404 while it has none or the user may not read it.
async fn item_of(auth: &AuthState, user: &AuthedUser, vehicle_id: &str) -> ApiResult<Value> {
    let row = sqlx::query("select id::text as id, department_id from equipment.item where for_vehicle_id = $1")
        .bind(vehicle_id)
        .fetch_optional(&auth.db.pool)
        .await?;
    let Some(row) = row else { return Err(not_found()) };
    let department: String = row.get("department_id");
    if !forga_core::access::can_in(user, crate::resolve::READ, &department) {
        return Err(not_found());
    }
    let id = Uuid::parse_str(&row.get::<String, _>("id")).map_err(|_| not_found())?;
    crate::item_dtos(auth, Some(&[id])).await?.into_iter().next().ok_or_else(not_found)
}

async fn item(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(vehicle_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    if !forga_core::auth::AuthState::can(&user, crate::resolve::READ) {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden").with_params(json!({ "permissions": [crate::resolve::READ] })));
    }
    Ok(Json(item_of(&auth, &user, &vehicle_id).await?))
}

/// Creates the item of a vehicle that has none (idempotent) and returns it; `equipment.write` in the vehicle's department.
async fn ensure(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(vehicle_id): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    let department: Option<String> = sqlx::query_scalar("select department_id::text from masterdata.vehicle where id::text = $1")
        .bind(&vehicle_id)
        .fetch_optional(&auth.db.pool)
        .await?;
    let Some(department) = department else { return Err(not_found()) };
    if !forga_core::access::can_in(&user, crate::resolve::WRITE, &department) {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden").with_params(json!({ "permissions": [crate::resolve::WRITE] })));
    }
    reconcile(&EventContext::from(&auth), &HistoryActor::from(&user), Some(&vehicle_id)).await?;
    Ok((StatusCode::OK, Json(item_of(&auth, &user, &vehicle_id).await?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vehicle(id: &str, designation: &str, radio: &str, plate: &str, vehicle_type: &str, status: &str) -> MirrorVehicle {
        MirrorVehicle {
            id: id.to_string(),
            designation: designation.to_string(),
            radio_call_sign: radio.to_string(),
            license_plate: plate.to_string(),
            vehicle_type: vehicle_type.to_string(),
            department_id: "d1".to_string(),
            station_id: None,
            status: status.to_string(),
        }
    }

    fn item(id: &str, number: &str, vehicle_id: &str, status: &str) -> MirrorItem {
        MirrorItem {
            id: id.to_string(),
            inventory_number: number.to_string(),
            name: "x".to_string(),
            type_key: Some("fire-vehicle".to_string()),
            category_key: "vehicles".to_string(),
            department_id: "d1".to_string(),
            station_id: None,
            for_vehicle_id: Some(vehicle_id.to_string()),
            status: status.to_string(),
            has_history: false,
            retirement_disposition: None,
        }
    }

    #[test]
    fn inventory_numbers_stay_unique() {
        let a = vehicle("aaaaaaaa-1", "Anhänger", "", "", "trailer", "in-service");
        let b = vehicle("bbbbbbbb-2", "Anhänger", "", "WN-X 1", "trailer", "in-service");
        let c = vehicle("cccccccc-3", "Anhänger", "", "", "trailer", "in-service");
        let actions = plan_vehicle_mirror(&[c, b, a], &[], "2026-12-04", &|_| "vehicles".to_string(), &[]);
        let numbers: Vec<String> = actions
            .iter()
            .filter_map(|a| match a {
                MirrorAction::Create { inventory_number, .. } => Some(inventory_number.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(numbers, vec!["FZ-Anhänger", "FZ-Anhänger-WN-X-1", "FZ-Anhänger-cccccccc"]);
    }

    #[test]
    fn retired_vehicles_retire_their_item_and_orphans_are_removed() {
        let retired = vehicle("v1", "LF", "Florian 1", "", "lf", "retired");
        let mut orphan_with_history = item("i3", "FZ-3", "gone-2", "ready");
        orphan_with_history.has_history = true;
        let items = vec![item("i1", "FZ-1", "v1", "ready"), item("i2", "FZ-2", "gone-1", "ready"), orphan_with_history];
        let actions = plan_vehicle_mirror(&[retired], &items, "2026-12-04", &|_| "vehicles".to_string(), &[]);
        assert!(actions.contains(&MirrorAction::Retire { item_id: "i1".into(), date: "2026-12-04".into() }));
        assert!(actions.contains(&MirrorAction::Remove { item_id: "i2".into() }));
        assert!(actions.contains(&MirrorAction::RetireOrphan { item_id: "i3".into(), date: "2026-12-04".into() }));
    }

    #[test]
    fn only_a_mirror_retirement_is_undone() {
        let active = vehicle("v1", "LF", "Florian 1", "", "lf", "in-service");
        let mut by_hand = item("i1", "FZ-1", "v1", "retired");
        by_hand.name = mirror_name("LF", "Florian 1");
        let mut by_mirror = by_hand.clone();
        by_mirror.retirement_disposition = Some(VEHICLE_RETIREMENT_DISPOSITION.to_string());
        assert!(plan_vehicle_mirror(&[active.clone()], &[by_hand], "2026-12-04", &|_| "vehicles".to_string(), &[]).is_empty());
        assert_eq!(
            plan_vehicle_mirror(&[active], &[by_mirror], "2026-12-04", &|_| "vehicles".to_string(), &[]),
            vec![MirrorAction::Reactivate { item_id: "i1".into() }]
        );
    }
}
