//! Equipment inventory import (`equipment.inventory`) – Nest `InventoryImport.run`.
//!
//! One row per item and inspection type. Existing inventory numbers are updated, and only the columns of the file are
//! taken over (an existing item keeps the fields whose columns the file lacks). A blank or unknown department and an
//! unknown equipment type are reported as unmatched. A "last inspection" is recorded for the inspection type of the
//! row (key or name), without one for the first periodic inspection type of the equipment type.
//!
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::http::StatusCode;
use chrono::Utc;
use chrono_tz::Europe::Berlin;
use forga_core::access::can_in;
use forga_core::history::{self, HistoryActor, HistoryParent};
use forga_core::import_normalize::{normalize_heading, parse_date};
use forga_core::import_run::{
    ImportProfileRunner, ImportRow, ImportRunError, ImportRunFuture, ImportRunInput, ImportRunResult,
    SharedRunner, ValueMappings,
};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::resolve::{INSPECTION, ITEM};

pub fn runner() -> SharedRunner {
    Arc::new(InventoryRunner)
}

struct InventoryRunner;

impl ImportProfileRunner for InventoryRunner {
    fn run<'a>(
        &'a self,
        pool: &'a PgPool,
        rows: Vec<ImportRow>,
        input: ImportRunInput,
    ) -> ImportRunFuture<'a> {
        Box::pin(async move { run_inventory(pool, rows, input).await })
    }
}

fn internal<E: std::fmt::Debug>(error: E) -> ImportRunError {
    tracing::error!(?error, "import step failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal")
}

const KIND_DEPARTMENT: &str = "department";
const KIND_TYPE: &str = "equipment-type";
const WRITE: &str = "equipment.write";

fn berlin_today() -> String {
    Utc::now()
        .with_timezone(&Berlin)
        .format("%Y-%m-%d")
        .to_string()
}

/// `normalizeRfid`: whitespace, `:` and `-` removed, uppercase.
fn normalize_rfid(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':' && *c != '-')
        .collect::<String>()
        .to_uppercase()
}

/// The first element whose names equal the value (compared like headings).
fn match_by<'a, T>(list: &'a [T], value: &str, names: impl Fn(&T) -> Vec<String>) -> Option<&'a T> {
    let wanted = normalize_heading(value);
    if wanted.is_empty() {
        return None;
    }
    list.iter()
        .find(|x| names(x).iter().any(|n| normalize_heading(n) == wanted))
}

fn text_of(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

struct Category {
    key: String,
    name_de: String,
    name_en: String,
}

struct EquipmentType {
    key: String,
    name_de: String,
    name_en: String,
    category_key: String,
    inspections: Vec<Inspection>,
}

#[derive(Clone)]
struct Inspection {
    key: String,
    name_de: String,
    name_en: String,
    trigger: String,
    interval_months: Option<i64>,
}

struct Department {
    id: String,
    name: String,
    short_name: String,
}

struct Vehicle {
    id: String,
    radio_call_sign: String,
    designation: String,
}

struct Stored {
    id: Uuid,
    type_key: Option<String>,
    category_key: String,
    department_id: String,
}

/// `^(abteilung|abt\.?)\s*` removed (text is lowercase).
fn strip_department_prefix(text: &str) -> String {
    let rest = if let Some(r) = text.strip_prefix("abteilung") {
        r
    } else if let Some(r) = text.strip_prefix("abt") {
        r.strip_prefix('.').unwrap_or(r)
    } else {
        text
    };
    rest.trim_start().to_string()
}

/// The department of a cell: by name or short name (a leading "Abteilung" is ignored), then by a chosen mapping.
/// A blank cell and a missing column are the value `""`. `None` reports the value as unmatched.
fn find_department<'a>(
    departments: &'a [Department],
    raw: &str,
    mappings: &mut ValueMappings,
) -> Option<&'a Department> {
    let text = raw.trim();
    let stripped = strip_department_prefix(&text.to_lowercase());
    let names = |d: &Department| vec![d.name.clone(), d.short_name.clone()];
    let first = if stripped.is_empty() { text } else { stripped.as_str() };
    let found = match_by(departments, first, names).or_else(|| {
        if !stripped.is_empty() && stripped != text.to_lowercase() {
            match_by(departments, text, names)
        } else {
            None
        }
    });
    if found.is_some() {
        return found;
    }
    if let Some(id) = mappings.mapped(KIND_DEPARTMENT, text) {
        if let Some(d) = departments.iter().find(|d| d.id == id) {
            return Some(d);
        }
    }
    mappings.unmatch(KIND_DEPARTMENT, text);
    None
}

/// `Number(text || 1) || 1` for the quantity column (whole numbers only in the database).
fn parse_quantity(text: &str) -> i32 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 1;
    }
    match trimmed.replace(',', ".").parse::<f64>() {
        Ok(n) if n.is_finite() && n.trunc() != 0.0 && n.abs() < i32::MAX as f64 => n.trunc() as i32,
        _ => 1,
    }
}

/// The code if another item (stored or earlier in the file) already carries it.
async fn code_taken(
    tx: &mut sqlx::PgConnection,
    barcode: Option<&str>,
    rfid: Option<&str>,
    inventory_number: &str,
    claimed: &mut HashMap<String, String>,
) -> Result<Option<String>, ImportRunError> {
    for (kind, value) in [("barcode", barcode), ("rfid", rfid)] {
        let Some(value) = value else { continue };
        let key = format!("{kind}:{value}");
        let owner = match claimed.get(&key) {
            Some(o) => Some(o.clone()),
            None => {
                let sql = format!("select inventory_number from equipment.item where {kind} = $1");
                sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql.as_str()))
                    .bind(value)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(internal)?
            }
        };
        if owner.as_deref().is_some_and(|o| o != inventory_number) {
            return Ok(Some(value.to_string()));
        }
        claimed.insert(key, inventory_number.to_string());
    }
    Ok(None)
}

async fn run_inventory(
    pool: &PgPool,
    rows: Vec<ImportRow>,
    input: ImportRunInput,
) -> Result<ImportRunResult, ImportRunError> {
    let departments: Vec<Department> =
        sqlx::query(r#"select id::text as id, name, short_name from masterdata.department"#)
            .fetch_all(pool)
            .await
            .map_err(internal)?
            .into_iter()
            .map(|r| Department {
                id: r.get("id"),
                name: r.get("name"),
                short_name: r.get("short_name"),
            })
            .collect();
    let vehicles: Vec<Vehicle> = sqlx::query(
        r#"select id::text as id, radio_call_sign, designation from masterdata.vehicle"#,
    )
    .fetch_all(pool)
    .await
    .map_err(internal)?
    .into_iter()
    .map(|r| Vehicle {
        id: r.get("id"),
        radio_call_sign: r.get("radio_call_sign"),
        designation: r.get("designation"),
    })
    .collect();
    let categories: Vec<Category> = sqlx::query(r#"select key, name from equipment.category"#)
        .fetch_all(pool)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|r| {
            let name: Value = r.get("name");
            Category {
                key: r.get("key"),
                name_de: text_of(&name, "de"),
                name_en: text_of(&name, "en"),
            }
        })
        .collect();
    let catalog: HashMap<String, Inspection> = sqlx::query(
        r#"select key, name, interval_months, trigger from equipment.inspection_type"#,
    )
    .fetch_all(pool)
    .await
    .map_err(internal)?
    .into_iter()
    .map(|r| {
        let name: Value = r.get("name");
        let key: String = r.get("key");
        (
            key.clone(),
            Inspection {
                key,
                name_de: text_of(&name, "de"),
                name_en: text_of(&name, "en"),
                trigger: r.get("trigger"),
                interval_months: r.get::<Option<i32>, _>("interval_months").map(|m| m as i64),
            },
        )
    })
    .collect();
    let types: Vec<EquipmentType> = sqlx::query(
        r#"select key, name, category_key, inspection_keys from equipment.equipment_type"#,
    )
    .fetch_all(pool)
    .await
    .map_err(internal)?
    .into_iter()
    .map(|r| {
        let name: Value = r.get("name");
        let keys: Value = r.get("inspection_keys");
        EquipmentType {
            key: r.get("key"),
            name_de: text_of(&name, "de"),
            name_en: text_of(&name, "en"),
            category_key: r.get("category_key"),
            inspections: keys
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|k| k.as_str().and_then(|key| catalog.get(key).cloned()))
                        .collect()
                })
                .unwrap_or_default(),
        }
    })
    .collect();

    let remembered = if let Some(r) = input.remembered.clone() {
        r
    } else {
        let mut remembered: HashMap<String, HashMap<String, String>> = HashMap::new();
        for r in sqlx::query(
            r#"select kind, normalized, key from core.import_mapping where kind = any($1)"#,
        )
        .bind(vec![KIND_DEPARTMENT.to_string(), KIND_TYPE.to_string()])
        .fetch_all(pool)
        .await
        .map_err(internal)?
        {
            remembered
                .entry(r.get("kind"))
                .or_default()
                .insert(r.get("normalized"), r.get("key"));
        }
        remembered
    };
    let mut mappings = ValueMappings::new(input.mappings.clone(), remembered);

    let today = berlin_today();
    let mut results: Vec<Value> = Vec::new();
    // Codes claimed by earlier rows of the same file; items created by earlier rows (only when saving).
    let mut claimed: HashMap<String, String> = HashMap::new();
    let mut created: HashSet<String> = HashSet::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut tx = pool.begin().await.map_err(internal)?;

    for ImportRow { row, values } in rows {
        let get = |k: &str| values.get(k).map(|v| v.as_str()).unwrap_or("");
        // A column of the file (mapped), even if the cell is empty; `given` = with a value.
        let has = |k: &str| values.contains_key(k);
        let given = |k: &str| !get(k).trim().is_empty();
        let label = format!("{} {}", get("inventoryNumber"), get("name"))
            .trim()
            .to_string();
        let error = |code: &str, params: Value| {
            json!({ "row": row, "action": "error", "label": label, "messages": [{ "code": code, "params": params }] })
        };

        let department_name = if has("department") { get("department").trim() } else { "" };
        let department = find_department(&departments, department_name, &mut mappings);
        let type_text = get("type").trim().to_string();
        let mut named: Option<&EquipmentType> = None;
        if given("type") {
            named = match_by(&types, &type_text, |t| {
                vec![t.key.clone(), t.name_de.clone(), t.name_en.clone()]
            });
            if named.is_none() {
                if let Some(key) = mappings.mapped(KIND_TYPE, &type_text) {
                    named = types.iter().find(|t| t.key == key);
                }
                if named.is_none() {
                    mappings.unmatch(KIND_TYPE, &type_text);
                }
            }
        }
        // Both stay visible in one check, so a blank department and an unknown type can be assigned together.
        let type_unknown = given("type") && named.is_none();
        let department = match department {
            Some(d) if !type_unknown => d,
            _ => {
                let mut messages = Vec::new();
                if department.is_none() {
                    messages.push(json!({ "code": "masterdata.import.unknownDepartment", "params": { "name": department_name } }));
                }
                if type_unknown {
                    messages.push(json!({ "code": "equipment.unknownType", "params": { "key": type_text } }));
                }
                results.push(json!({ "row": row, "action": "error", "label": label, "messages": messages }));
                continue;
            }
        };
        if !can_in(&input.user, WRITE, &department.id) {
            results.push(json!({ "row": row, "action": "error", "label": label, "messages": [{ "code": "auth.forbidden" }] }));
            continue;
        }
        let inventory_number = get("inventoryNumber").to_string();
        let stored = sqlx::query(
            r#"select id, type_key, category_key, department_id::text as department_id from equipment.item where inventory_number = $1"#,
        )
        .bind(&inventory_number)
        .fetch_optional(&mut *tx)
        .await
        .map_err(internal)?
        .map(|r| Stored {
            id: r.get("id"),
            type_key: r.get("type_key"),
            category_key: r.get("category_key"),
            department_id: r.get("department_id"),
        });
        if stored.as_ref().is_some_and(|s| !can_in(&input.user, WRITE, &s.department_id)) {
            results.push(json!({ "row": row, "action": "error", "label": label, "messages": [{ "code": "auth.forbidden" }] }));
            continue;
        }

        let typ = named.or_else(|| {
            stored
                .as_ref()
                .and_then(|s| s.type_key.as_ref())
                .and_then(|k| types.iter().find(|t| &t.key == k))
        });
        let named_category = if given("category") {
            match_by(&categories, get("category"), |c| {
                vec![c.key.clone(), c.name_de.clone(), c.name_en.clone()]
            })
        } else {
            None
        };
        if given("category") && named.is_none() && named_category.is_none() {
            results.push(error("equipment.unknownCategory", json!({ "key": get("category") })));
            continue;
        }
        let category = named
            .and_then(|n| categories.iter().find(|c| c.key == n.category_key))
            .or(named_category)
            .or_else(|| {
                stored
                    .as_ref()
                    .and_then(|s| categories.iter().find(|c| c.key == s.category_key))
            })
            .or_else(|| typ.and_then(|t| categories.iter().find(|c| c.key == t.category_key)));
        let Some(category) = category else {
            results.push(error("equipment.unknownCategory", json!({ "key": get("category") })));
            continue;
        };
        let vehicle = if given("vehicle") {
            match_by(&vehicles, get("vehicle"), |v| {
                vec![v.radio_call_sign.clone(), v.designation.clone()]
            })
        } else {
            None
        };
        if given("vehicle") && vehicle.is_none() {
            results.push(error("equipment.import.unknownVehicle", json!({ "name": get("vehicle") })));
            continue;
        }

        let last_inspection = if given("lastInspection") { parse_date(get("lastInspection")) } else { None };
        let next_inspection = if given("nextInspection") { parse_date(get("nextInspection")) } else { None };
        // The expiry date may lie in the future or the past; a blank cell leaves the stored date unchanged.
        let expires_on = if given("expiresOn") { parse_date(get("expiresOn")) } else { None };
        if (given("lastInspection") && last_inspection.is_none())
            || (given("nextInspection") && next_inspection.is_none())
            || (given("expiresOn") && expires_on.is_none())
        {
            results.push(error("imports.invalidDate", json!({})));
            continue;
        }
        let inspections: &[Inspection] = typ.map(|t| t.inspections.as_slice()).unwrap_or(&[]);
        let inspection_type = if given("inspectionType") {
            match_by(inspections, get("inspectionType"), |t| {
                vec![t.key.clone(), t.name_de.clone(), t.name_en.clone()]
            })
        } else {
            inspections
                .iter()
                .find(|t| t.trigger == "periodic" && t.interval_months.is_some_and(|m| m != 0))
        };
        if given("inspectionType") && inspection_type.is_none() {
            results.push(error("equipment.unknownInspection", json!({ "key": get("inspectionType") })));
            continue;
        }
        if let Some(date) = &last_inspection {
            if *date > today {
                results.push(error("equipment.inspectionInFuture", json!({ "date": date })));
                continue;
            }
            if date.as_str() < "1900-01-01" {
                results.push(error("equipment.dateTooEarly", json!({ "date": date })));
                continue;
            }
            if let Some(next) = &next_inspection {
                if next <= date {
                    results.push(error(
                        "equipment.nextDueNotAfterDate",
                        json!({ "date": date, "nextDueOn": next }),
                    ));
                    continue;
                }
            }
        }
        let messages: Vec<Value> = match (&last_inspection, inspection_type) {
            (Some(date), None) => {
                vec![json!({ "code": "equipment.import.inspectionDiscarded", "params": { "date": date } })]
            }
            _ => Vec::new(),
        };

        // Codes are only set when the file has them, so an import without these columns keeps the stored ones.
        let barcode = if given("barcode") { Some(get("barcode").trim().to_string()) } else { None };
        let rfid = if given("rfid") { Some(normalize_rfid(get("rfid"))) } else { None };
        if let Some(taken) = code_taken(
            &mut tx,
            barcode.as_deref(),
            rfid.as_deref(),
            &inventory_number,
            &mut claimed,
        )
        .await?
        {
            results.push(error("codes.taken", json!({ "value": taken })));
            continue;
        }
        let action = if stored.is_some() || seen.contains(&inventory_number) { "update" } else { "create" };
        seen.insert(inventory_number.clone());

        if !input.dry_run {
            // Nest HistorySubscriber on flush (`EquipmentItemEntity` / `InspectionEntity`).
            let actor = HistoryActor::from(&input.user);
            let is_new_in_file = created.contains(&inventory_number);
            let item_id = match &stored {
                Some(item) => {
                    // Fields of an existing item only where the file has the column.
                    let set_type = named.is_some();
                    let set_vehicle = has("vehicle");
                    let before = history::load_fields(&mut *tx, ITEM, item.id, &[], &[])
                        .await
                        .map_err(internal)?
                        .unwrap_or_default();
                    let mut parts = vec![
                        "name = $2".to_string(),
                        "department_id = $3".to_string(),
                        "category_key = $4".to_string(),
                    ];
                    let mut n = 4u32;
                    let mut push = |column: &str| {
                        n += 1;
                        parts.push(format!("{column} = ${n}"));
                    };
                    if set_type {
                        push("type_key");
                    }
                    if has("serialNumber") {
                        push("serial_number");
                    }
                    if has("manufacturer") {
                        push("manufacturer");
                    }
                    if set_vehicle {
                        push("vehicle_id");
                    }
                    if has("loadingPlace") {
                        push("loading_place");
                    }
                    if has("location") {
                        push("location");
                    }
                    if has("quantity") {
                        push("quantity");
                    }
                    if expires_on.is_some() {
                        push("expires_on");
                    }
                    if barcode.is_some() {
                        push("barcode");
                    }
                    if rfid.is_some() {
                        push("rfid");
                    }
                    if vehicle.is_some() {
                        parts.push("station_id = null".to_string());
                    }
                    let sql = format!(
                        "update equipment.item set {} where id = $1",
                        parts.join(", ")
                    );
                    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                        .bind(item.id)
                        .bind(get("name"))
                        .bind(&department.id)
                        .bind(&category.key);
                    if set_type {
                        q = q.bind(typ.map(|t| t.key.clone()));
                    }
                    if has("serialNumber") {
                        q = q.bind(get("serialNumber"));
                    }
                    if has("manufacturer") {
                        q = q.bind(get("manufacturer"));
                    }
                    if set_vehicle {
                        q = q.bind(vehicle.map(|v| v.id.clone()));
                    }
                    if has("loadingPlace") {
                        q = q.bind(get("loadingPlace"));
                    }
                    if has("location") {
                        q = q.bind(get("location"));
                    }
                    if has("quantity") {
                        q = q.bind(parse_quantity(get("quantity")));
                    }
                    if let Some(e) = &expires_on {
                        q = q.bind(e.clone());
                    }
                    if let Some(b) = &barcode {
                        q = q.bind(b.clone());
                    }
                    if let Some(r) = &rfid {
                        q = q.bind(r.clone());
                    }
                    q.execute(&mut *tx).await.map_err(internal)?;
                    if history::record_updated(&mut *tx, &actor, ITEM, item.id, None, &before, &[])
                        .await
                        .map_err(internal)?
                    {
                        history::bump_version(&mut *tx, ITEM, item.id)
                            .await
                            .map_err(internal)?;
                    }
                    item.id
                }
                None => {
                    let id = Uuid::now_v7();
                    sqlx::query(
                        r#"insert into equipment.item
                           (id, inventory_number, name, type_key, category_key, serial_number, barcode, rfid,
                            manufacturer, properties, department_id, vehicle_id, station_id, loading_place, location,
                            quantity, interval_overrides, status, triggered, for_vehicle_id, notes, created_on, version, expires_on)
                           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, '{}'::jsonb, $10, $11, null, $12, $13, $14,
                                   '{}'::jsonb, 'ready', '{}'::jsonb, null, '', $15, 1, $16)"#,
                    )
                    .bind(id)
                    .bind(&inventory_number)
                    .bind(get("name"))
                    .bind(typ.map(|t| t.key.clone()))
                    .bind(&category.key)
                    .bind(get("serialNumber"))
                    .bind(&barcode)
                    .bind(&rfid)
                    .bind(get("manufacturer"))
                    .bind(&department.id)
                    .bind(vehicle.map(|v| v.id.clone()))
                    .bind(get("loadingPlace"))
                    .bind(get("location"))
                    .bind(parse_quantity(get("quantity")))
                    .bind(&today)
                    .bind(&expires_on)
                    .execute(&mut *tx)
                    .await
                    .map_err(internal)?;
                    history::record_created_skipping(
                        &mut *tx,
                        &actor,
                        ITEM,
                        id,
                        None,
                        &[],
                        &["retirement", "labelPrintedAt"],
                    )
                    .await
                    .map_err(internal)?;
                    created.insert(inventory_number.clone());
                    id
                }
            };
            if let (Some(date), Some(inspection)) = (&last_inspection, inspection_type) {
                // The same inspection is not taken over twice (stored items only; new ones have none yet).
                let known: i64 = if stored.is_some() && !is_new_in_file {
                    sqlx::query_scalar(
                        r#"select count(*) from equipment.inspection
                           where item_id = $1 and inspection_key = $2 and date = $3"#,
                    )
                    .bind(item_id)
                    .bind(&inspection.key)
                    .bind(date)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(internal)?
                } else {
                    0
                };
                if known == 0 {
                    let inspection_id = Uuid::now_v7();
                    sqlx::query(
                        r#"insert into equipment.inspection
                           (id, item_id, inspection_key, date, inspector_person_id, inspector_company, result, checklist,
                            measurements, next_due_on, notes, recorded_by, qualification_warning, cancelled,
                            change_reason, cleared_trigger)
                           values ($1, $2, $3, $4, null, '', 'passed', '[]'::jsonb, '', $5, '', $6, false, false, '', null)"#,
                    )
                    .bind(inspection_id)
                    .bind(item_id)
                    .bind(&inspection.key)
                    .bind(date)
                    .bind(&next_inspection)
                    .bind(format!("Import ({})", input.user_display_name()))
                    .execute(&mut *tx)
                    .await
                    .map_err(internal)?;
                    history::record_created_skipping(
                        &mut *tx,
                        &actor,
                        INSPECTION,
                        inspection_id,
                        Some(HistoryParent::new(ITEM, item_id)),
                        &[("itemId", "item")],
                        &["inspectorPersonId", "clearedTrigger"],
                    )
                    .await
                    .map_err(internal)?;
                }
            }
        }
        results.push(json!({ "row": row, "action": action, "label": label, "messages": messages }));
    }
    tx.commit().await.map_err(internal)?;

    let mut result = ImportRunResult::from_row_actions(input.dry_run, results);
    let (unmatched, used) = mappings.into_unmatched_and_used();
    result.unmatched = unmatched;
    result.used = used;
    Ok(result)
}
