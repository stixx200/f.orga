//! Equipment HTTP routes (Nest `ItemsController` / `CatalogController`).

mod audit_references;
mod catalog;
mod digest;
mod due;
mod events;
mod export;
pub mod import_inventory;
mod lists;
mod ops;
mod person_data;
mod resolve;
mod search;
mod vehicle_mirror;
mod write;

use forga_core::auth::AuthState;
use uuid::Uuid;

pub use events::register_events as register_item_events;
pub use vehicle_mirror::{blocking_references as vehicle_blocking_references, VEHICLE_DOCUMENTS};

/// Registers the event handlers of the module (item events and the vehicle mirror).
pub fn register_events() {
    events::register_events();
    vehicle_mirror::register_events();
}

/// Registers digest deadlines (Nest `EquipmentData` on module init).
pub fn register_jobs() {
    digest::register();
}

/// Registers equipment `describePerson` / erasure handlers.
pub fn register_person_data() {
    person_data::register_person_data();
}

/// Registers equipment search + code lookup (Nest `SearchRegistry` / `CodeRegistry`).
pub fn register_search() {
    search::register_search();
}

/// Nest `ExportRegistry.register('equipment', …)`.
pub fn register_export() {
    export::register_export();
}

/// Registers equipment ListRegistry templates.
pub fn register_lists() {
    lists::register_lists();
}

/// Registers equipment audit reference resolvers.
pub fn register_audit_references() {
    audit_references::register_audit_references();
}

/// Nest attachment access for equipment inspections / defects / items / inspection types.
pub fn register_attachments() {
    use forga_core::access::grant;
    use forga_core::auth::AuthState;
    use resolve::{INSPECTION_TYPE_ATTACHMENTS, READ, SETTINGS};

    // Protocols and photos of inspections: readable like the item, written by inspectors.
    forga_core::attachments::register(
        "equipment.inspection",
        |auth, user, id| Box::pin(attachment_inspection_read(auth, user, id)),
        |auth, user, id| Box::pin(attachment_inspection_write(auth, user, id)),
        None,
        false,
    );

    // Photos of defects: readers of the item (or the reporter); writers like item write, or the reporter while open.
    forga_core::attachments::register(
        "equipment.defect",
        |auth, user, id| Box::pin(attachment_defect_read(auth, user, id)),
        |auth, user, id| Box::pin(attachment_defect_write(auth, user, id)),
        None,
        false,
    );

    // Photo and documents belong to the kind of device (category, type, name), not one inventory number.
    forga_core::attachments::register_with_locate(
        "equipment.item",
        |auth, user, id| Box::pin(attachment_item_read(auth, user, id)),
        |auth, user, id| Box::pin(attachment_item_write(auth, user, id)),
        Some(1),
        true,
        |auth, id| Box::pin(attachment_item_locate(auth, id)),
    );
    forga_core::attachments::register_with_locate(
        "equipment.item-document",
        |auth, user, id| Box::pin(attachment_item_read(auth, user, id)),
        |auth, user, id| Box::pin(attachment_item_write(auth, user, id)),
        None,
        false,
        |auth, id| Box::pin(attachment_item_locate(auth, id)),
    );

    // Documents of a vehicle belong to the one item of the vehicle (no `locate`): vehicles with the same designation
    // never share files.
    forga_core::attachments::register(
        VEHICLE_DOCUMENTS,
        |auth, user, id| Box::pin(attachment_vehicle_document_read(auth, user, id)),
        |auth, user, id| Box::pin(attachment_vehicle_document_write(auth, user, id)),
        None,
        false,
    );

    // Document of an inspection type: read like equipment, written in the settings.
    forga_core::attachments::register(
        INSPECTION_TYPE_ATTACHMENTS,
        |_auth, user, _id| Box::pin(async move { grant(&user, READ).is_some() }),
        |_auth, user, _id| Box::pin(async move { AuthState::can(&user, SETTINGS) }),
        Some(1),
        false,
    );
}

async fn attachment_inspection_read(auth: AuthState, user: forga_core::auth::AuthedUser, id: String) -> bool {
    use forga_core::access::can_in;
    use resolve::READ;
    use sqlx::Row;

    let Ok(uuid) = Uuid::parse_str(&id) else {
        return false;
    };
    let row = sqlx::query(
        r#"select i.department_id
           from equipment.inspection insp
           join equipment.item i on i.id = insp.item_id
           where insp.id = $1"#,
    )
    .bind(uuid)
    .fetch_optional(&auth.db.pool)
    .await
    .ok()
    .flatten();
    row.is_some_and(|r| can_in(&user, READ, &r.get::<String, _>("department_id")))
}

async fn attachment_inspection_write(auth: AuthState, user: forga_core::auth::AuthedUser, id: String) -> bool {
    use resolve::{breathing_categories, may, Action};
    use sqlx::Row;

    let Ok(uuid) = Uuid::parse_str(&id) else {
        return false;
    };
    let row = sqlx::query(
        r#"select i.department_id, i.category_key
           from equipment.inspection insp
           join equipment.item i on i.id = insp.item_id
           where insp.id = $1"#,
    )
    .bind(uuid)
    .fetch_optional(&auth.db.pool)
    .await
    .ok()
    .flatten();
    let Some(row) = row else {
        return false;
    };
    let dept: String = row.get("department_id");
    let category: String = row.get("category_key");
    let Ok(breathing) = breathing_categories(&auth.db.pool).await else {
        return false;
    };
    may(&user, Action::Inspect, &dept, breathing.contains(&category))
}

async fn attachment_defect_read(auth: AuthState, user: forga_core::auth::AuthedUser, id: String) -> bool {
    use forga_core::access::can_in;
    use resolve::READ;
    use sqlx::Row;

    let Ok(uuid) = Uuid::parse_str(&id) else {
        return false;
    };
    let row = sqlx::query(
        r#"select i.department_id, d.reported_by_user_id
           from equipment.defect d
           join equipment.item i on i.id = d.item_id
           where d.id = $1"#,
    )
    .bind(uuid)
    .fetch_optional(&auth.db.pool)
    .await
    .ok()
    .flatten();
    let Some(row) = row else {
        return false;
    };
    let dept: String = row.get("department_id");
    let reporter: Option<String> = row.get("reported_by_user_id");
    can_in(&user, READ, &dept) || reporter.as_deref() == Some(&user.id.to_string())
}

async fn attachment_defect_write(auth: AuthState, user: forga_core::auth::AuthedUser, id: String) -> bool {
    use resolve::{breathing_categories, may, Action};
    use sqlx::Row;

    let Ok(uuid) = Uuid::parse_str(&id) else {
        return false;
    };
    let row = sqlx::query(
        r#"select i.department_id, i.category_key, d.reported_by_user_id, d.status
           from equipment.defect d
           join equipment.item i on i.id = d.item_id
           where d.id = $1"#,
    )
    .bind(uuid)
    .fetch_optional(&auth.db.pool)
    .await
    .ok()
    .flatten();
    let Some(row) = row else {
        return false;
    };
    let dept: String = row.get("department_id");
    let category: String = row.get("category_key");
    let reporter: Option<String> = row.get("reported_by_user_id");
    let status: String = row.get("status");
    let Ok(breathing) = breathing_categories(&auth.db.pool).await else {
        return false;
    };
    may(&user, Action::Write, &dept, breathing.contains(&category))
        || (reporter.as_deref() == Some(&user.id.to_string()) && status == "reported")
}

async fn attachment_item_read(auth: AuthState, user: forga_core::auth::AuthedUser, id: String) -> bool {
    use forga_core::access::can_in;
    use resolve::READ;

    item_candidates(&auth, &id)
        .await
        .into_iter()
        .any(|(_, dept, _)| can_in(&user, READ, &dept))
}

async fn attachment_item_write(auth: AuthState, user: forga_core::auth::AuthedUser, id: String) -> bool {
    use resolve::{breathing_categories, may, Action};

    let Ok(breathing) = breathing_categories(&auth.db.pool).await else {
        return false;
    };
    for (_, dept, category) in item_candidates(&auth, &id).await {
        if may(&user, Action::Write, &dept, breathing.contains(&category)) {
            return true;
        }
    }
    false
}

async fn attachment_vehicle_document_read(auth: AuthState, user: forga_core::auth::AuthedUser, id: String) -> bool {
    use sqlx::Row;
    let Ok(uuid) = Uuid::parse_str(&id) else { return false };
    let row = sqlx::query("select department_id from equipment.item where id = $1")
        .bind(uuid)
        .fetch_optional(&auth.db.pool)
        .await
        .ok()
        .flatten();
    row.is_some_and(|r| forga_core::access::can_in(&user, resolve::READ, &r.get::<String, _>("department_id")))
}

async fn attachment_vehicle_document_write(auth: AuthState, user: forga_core::auth::AuthedUser, id: String) -> bool {
    use resolve::{breathing_categories, may, Action};
    use sqlx::Row;
    let Ok(uuid) = Uuid::parse_str(&id) else { return false };
    let row = sqlx::query("select department_id, category_key from equipment.item where id = $1")
        .bind(uuid)
        .fetch_optional(&auth.db.pool)
        .await
        .ok()
        .flatten();
    let Some(row) = row else { return false };
    let Ok(breathing) = breathing_categories(&auth.db.pool).await else { return false };
    let category: String = row.get("category_key");
    may(&user, Action::Write, &row.get::<String, _>("department_id"), breathing.contains(&category))
}

async fn attachment_item_locate(auth: AuthState, id: String) -> String {
    use resolve::equipment_group_key;
    use sqlx::Row;

    if let Ok(uuid) = Uuid::parse_str(&id) {
        if let Ok(Some(row)) = sqlx::query("select category_key, type_key, name from equipment.item where id = $1")
            .bind(uuid)
            .fetch_optional(&auth.db.pool)
            .await
        {
            return equipment_group_key(
                &row.get::<String, _>("category_key"),
                row.get::<Option<String>, _>("type_key").as_deref(),
                &row.get::<String, _>("name"),
            );
        }
    }
    id
}

/// Item UUID or Nest `group:…` storage id → (id, department, category) candidates.
async fn item_candidates(auth: &AuthState, id: &str) -> Vec<(Uuid, String, String)> {
    use resolve::equipment_group_key;
    use sqlx::Row;

    if let Ok(uuid) = Uuid::parse_str(id) {
        let row = sqlx::query("select department_id, category_key from equipment.item where id = $1")
            .bind(uuid)
            .fetch_optional(&auth.db.pool)
            .await
            .ok()
            .flatten();
        return row
            .map(|r| {
                vec![(
                    uuid,
                    r.get::<String, _>("department_id"),
                    r.get::<String, _>("category_key"),
                )]
            })
            .unwrap_or_default();
    }
    if !id.starts_with("group:") {
        return Vec::new();
    }
    let rows = sqlx::query("select id, category_key, type_key, name, department_id from equipment.item")
        .fetch_all(&auth.db.pool)
        .await
        .unwrap_or_else(forga_core::error::log_default);
    rows.into_iter()
        .filter(|r| {
            equipment_group_key(
                &r.get::<String, _>("category_key"),
                r.get::<Option<String>, _>("type_key").as_deref(),
                &r.get::<String, _>("name"),
            ) == id
        })
        .map(|r| {
            (
                r.get::<Uuid, _>("id"),
                r.get::<String, _>("department_id"),
                r.get::<String, _>("category_key"),
            )
        })
        .collect()
}

/// Nest `EquipmentModule` history access for top-level historized entities (catalog + items).
/// Inspections/defects are children of `equipment.item` and appear in the item history.
pub fn register_history_access() {
    use forga_core::access::can_in;
    use forga_core::history_api::{self, HistoryAccess};
    use resolve::{CATEGORY, EQUIPMENT_TYPE, INSPECTION_TYPE, ITEM, READ, SETTINGS};

    history_api::register_permission(CATEGORY, SETTINGS);
    history_api::register_permission(EQUIPMENT_TYPE, SETTINGS);
    history_api::register_permission(INSPECTION_TYPE, SETTINGS);
    history_api::register(ITEM, |auth, user, id| async move {
        let Ok(uuid) = Uuid::parse_str(&id) else {
            return Ok(HistoryAccess {
                allowed: false,
                hidden_fields: vec![],
            });
        };
        let dept: Option<String> = sqlx::query_scalar("select department_id from equipment.item where id = $1")
            .bind(uuid)
            .fetch_optional(&auth.db.pool)
            .await?;
        let allowed = dept.is_some_and(|d| can_in(&user, READ, &d));
        Ok(HistoryAccess {
            allowed,
            hidden_fields: vec![],
        })
    });
}

use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use axum::http::HeaderMap;
use chrono::Utc;
use chrono_tz::Europe::Berlin;
use forga_core::error::ApiResult;
use forga_core::guard::require_user;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;

use due::{compute_dues, expiry_due, is_blocked};
use resolve::{
    forbidden, inspections_from_keys, last_inspections, load_catalog, open_defect_counts, resolve_keys,
    type_inspection_keys, visible_depts, READ,
};

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/equipment/items", get(items))
        .route("/api/equipment/item-photos", get(item_photos))
        .route("/api/equipment/defects", get(defects))
        .with_state(auth.clone())
        .merge(catalog::routes(auth.clone()))
        .merge(write::routes(auth.clone()))
        .merge(ops::routes(auth.clone()))
        .merge(vehicle_mirror::routes(auth))
}

pub(crate) fn berlin_today() -> String {
    let now = Utc::now().with_timezone(&Berlin);
    now.date_naive().format("%Y-%m-%d").to_string()
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ItemsQuery {
    category_key: Option<String>,
    type_key: Option<String>,
    for_vehicle_id: Option<String>,
    department_id: Option<String>,
    vehicle_id: Option<String>,
    status: Option<String>,
    q: Option<String>,
    include_retired: Option<String>,
    due_before: Option<String>,
    without_label: Option<String>,
}

/// The photo of every item the user may see, for thumbnails in tables (photos belong to the kind of device, see
/// `equipment_group_key`; Nest `GET item-photos`).
async fn item_photos(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let Some(depts) = visible_depts(&user, READ) else {
        return Ok(Json(json!([])));
    };
    let photos: HashMap<String, String> = forga_core::attachments::first_images(&auth, "equipment.item")
        .await?
        .into_iter()
        .collect();
    let rows = sqlx::query(
        r#"select id, category_key, type_key, name from equipment.item
           where ($1::text[] is null or department_id = any($1)) order by inventory_number limit 5000"#,
    )
    .bind(depts.as_ref())
    .fetch_all(&auth.db.pool)
    .await?;
    let found: Vec<Value> = rows
        .into_iter()
        .filter_map(|r| {
            let key = resolve::equipment_group_key(
                &r.get::<String, _>("category_key"),
                r.get::<Option<String>, _>("type_key").as_deref(),
                &r.get::<String, _>("name"),
            );
            photos
                .get(&key)
                .map(|id| json!({ "ownerId": r.get::<Uuid, _>("id").to_string(), "id": id }))
        })
        .collect();
    Ok(Json(Value::Array(found)))
}

#[derive(Deserialize, Default)]
struct DefectsQuery {
    open: Option<String>,
    #[serde(rename = "itemId")]
    item_id: Option<String>,
}

async fn defects(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<DefectsQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let depts = match visible_depts(&user, READ) {
        Some(d) => d,
        // Nest `@RequirePermissions(READ)` → 403 when the grant is missing.
        None => return Err(forbidden(&[READ])),
    };
    let open_only = query.open.as_deref() == Some("true");
    let item_id = query.item_id.as_deref().and_then(|s| Uuid::parse_str(s).ok());
    let rows = sqlx::query(
        r#"select d.id, d.item_id, i.name as item_name, i.inventory_number, i.category_key, i.department_id,
                  d.description, d.inspection_id, d.finding_name, d.finding_result, d.status, d.resolution,
                  d.reported_by, d.reported_at, d.resolved_at
           from equipment.defect d
           join equipment.item i on i.id = d.item_id
           where ($1::text[] is null or i.department_id = any($1))
             and (not $2 or d.status in ('reported', 'in-progress'))
             and ($3::uuid is null or d.item_id = $3)
           order by d.reported_at desc"#,
    )
    .bind(depts.as_ref())
    .bind(open_only)
    .bind(item_id)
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

async fn items(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<ItemsQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let depts = match visible_depts(&user, READ) {
        Some(d) => d,
        // Nest `@RequirePermissions(READ)` → 403 when the grant is missing.
        None => return Err(forbidden(&[READ])),
    };
    let include_retired = query.include_retired.as_deref() == Some("true");
    let without_label = query.without_label.as_deref() == Some("true");
    let q = query.q.as_deref().unwrap_or("").trim();
    let mut dtos = item_dtos_filtered(
        &auth,
        depts.as_ref(),
        ItemFilter {
            category_key: query.category_key.as_deref(),
            type_key: query.type_key.as_deref(),
            for_vehicle_id: query.for_vehicle_id.as_deref(),
            department_id: query.department_id.as_deref(),
            vehicle_id: query.vehicle_id.as_deref(),
            status: query.status.as_deref(),
            q,
            include_retired,
            without_label,
            only: None,
        },
    )
    .await?;
    if let Some(due_before) = query.due_before.as_deref() {
        dtos.retain(|i| {
            i.get("nextDue")
                .and_then(Value::as_str)
                .is_some_and(|d| d <= due_before)
        });
    }
    Ok(Json(json!(dtos)))
}

pub(crate) struct ItemFilter<'a> {
    pub category_key: Option<&'a str>,
    pub type_key: Option<&'a str>,
    pub for_vehicle_id: Option<&'a str>,
    pub department_id: Option<&'a str>,
    pub vehicle_id: Option<&'a str>,
    pub status: Option<&'a str>,
    pub q: &'a str,
    pub include_retired: bool,
    pub without_label: bool,
    pub only: Option<&'a [Uuid]>,
}

/// Item DTOs (due dates, blocked, open defects): all matching items, or exactly the items `only` (any status).
pub(crate) async fn item_dtos(auth: &AuthState, only: Option<&[Uuid]>) -> ApiResult<Vec<Value>> {
    item_dtos_filtered(
        auth,
        None,
        ItemFilter {
            category_key: None,
            type_key: None,
            for_vehicle_id: None,
            department_id: None,
            vehicle_id: None,
            status: None,
            q: "",
            include_retired: true,
            without_label: false,
            only,
        },
    )
    .await
}

pub(crate) async fn item_dtos_filtered(
    auth: &AuthState,
    visible: Option<&Vec<String>>,
    filter: ItemFilter<'_>,
) -> ApiResult<Vec<Value>> {
    let today = berlin_today();
    let catalog = load_catalog(&auth.db.pool).await?;
    let type_keys = type_inspection_keys(&auth.db.pool).await?;
    let locking: HashMap<String, bool> = sqlx::query(r#"select key, lock_when_overdue from equipment.category"#)
        .fetch_all(&auth.db.pool)
        .await?
        .into_iter()
        .map(|r| (r.get::<String, _>("key"), r.get::<bool, _>("lock_when_overdue")))
        .collect();

    let q_pat = if filter.q.is_empty() {
        None
    } else {
        Some(format!("%{}%", filter.q))
    };
    let rfid_pat = filter.q.is_empty().then_some(None).unwrap_or_else(|| {
        let n: String = filter
            .q
            .chars()
            .filter(|c| !c.is_whitespace() && *c != ':' && *c != '-')
            .flat_map(|c| c.to_uppercase())
            .collect();
        Some(format!("%{n}%"))
    });

    let item_rows = sqlx::query(
        r#"select id, inventory_number, name, type_key, category_key, serial_number, barcode, rfid,
                  manufacturer, year_built, purchased_on, price, properties, department_id, vehicle_id,
                  station_id, loading_place, location, quantity, expires_on, inspection_keys, interval_overrides,
                  status, triggered, retirement, for_vehicle_id, label_printed_at, notes, created_on, version
           from equipment.item
           where ($1::uuid[] is not null and id = any($1))
              or ($1::uuid[] is null
                  and ($2::text[] is null or department_id = any($2))
                  and ($3::text is null or category_key = $3)
                  and ($4::text is null or department_id = $4)
                  and ($5::text is null or vehicle_id = $5)
                  and ($6::text is null or status = $6)
                  and ($6::text is not null or $7 or status <> 'retired')
                  and (not $8 or label_printed_at is null)
                  and ($11::text is null or type_key = $11)
                  and ($12::text is null or for_vehicle_id = $12)
                  and ($9::text is null
                       or name ilike $9 or inventory_number ilike $9 or serial_number ilike $9
                       or barcode ilike $9 or location ilike $9 or rfid ilike $10))
           order by inventory_number
           limit 5000"#,
    )
    .bind(filter.only)
    .bind(visible)
    .bind(filter.category_key)
    .bind(filter.department_id)
    .bind(filter.vehicle_id)
    .bind(filter.status)
    .bind(filter.include_retired)
    .bind(filter.without_label)
    .bind(q_pat.as_deref())
    .bind(rfid_pat.as_deref())
    .bind(filter.type_key)
    .bind(filter.for_vehicle_id)
    .fetch_all(&auth.db.pool)
    .await?;

    let ids: Vec<Uuid> = item_rows.iter().map(|r| r.get("id")).collect();
    let last_by_item = last_inspections(&auth.db.pool, &ids).await?;
    let open_defects = open_defect_counts(&auth.db.pool, &ids).await?;

    let items: Vec<Value> = item_rows
        .into_iter()
        .map(|r| {
            let id: Uuid = r.get("id");
            let status: String = r.get("status");
            let type_key: Option<String> = r.get("type_key");
            let category_key: String = r.get("category_key");
            let own: Option<Value> = r.get("inspection_keys");
            let (keys, own_inspections) = resolve_keys(own.as_ref(), type_key.as_deref(), &type_keys);
            let overrides: Value = r.get("interval_overrides");
            let override_map = overrides.as_object().cloned().unwrap_or_default();
            let inspections = inspections_from_keys(&keys, &catalog, &override_map);

            let triggered: Value = r.get("triggered");
            let triggered_map = triggered.as_object().cloned().unwrap_or_default();
            let for_vehicle: Option<String> = r.get("for_vehicle_id");
            let purchased_on: Option<String> = r.get("purchased_on");
            let created_on: String = r.get("created_on");
            let empty_last = HashMap::new();
            let last = last_by_item.get(&id).unwrap_or(&empty_last);

            let inspection_dues = if status == "retired" {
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
            // Blocking only follows inspection dues; the expiry entry is informational.
            let blocked = is_blocked(&inspection_dues, locking.get(&category_key).copied().unwrap_or(false), &today);
            let mut dues = inspection_dues;
            let expires_on: Option<String> = r.get("expires_on");
            if status != "retired" {
                if let Some(expires) = expires_on.as_deref() {
                    dues.push(expiry_due(expires, &today));
                }
            }
            let mut due_dates: Vec<&str> = dues.iter().filter_map(|d| d.get("dueOn").and_then(|v| v.as_str())).collect();
            due_dates.sort();
            let next_due = due_dates.first().map(|s| json!(s)).unwrap_or(Value::Null);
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
                "expiresOn": expires_on,
                "inspections": inspections,
                "inspectionKeys": if own_inspections { json!(keys) } else { Value::Null },
                "ownInspections": own_inspections,
                "intervalOverrides": overrides,
                "status": status,
                "blocked": blocked,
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
    Ok(items)
}
