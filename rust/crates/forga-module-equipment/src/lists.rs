//! Nest `EquipmentLists` – ListRegistry templates.

use std::collections::HashMap;

use forga_core::lists::{
    list_column, list_param, list_param_select, list_title, meta_from_catalog, register_choice_parameter, register_list,
    ListData, ListParamDef,
};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::resolve::{defect_text, visible_depts, READ, WRITE};
use crate::{item_dtos_filtered, ItemFilter};

const BLOCKED_DE: &str = "gesperrt (Prüfung überfällig)";
const BLOCKED_EN: &str = "blocked (inspection overdue)";

fn department_param() -> ListParamDef {
    list_param("departmentId", "Abteilung", "Department", "department")
}

fn period_params() -> Vec<ListParamDef> {
    vec![
        list_param("from", "Von", "From", "date"),
        list_param("to", "Bis", "To", "date"),
        department_param(),
    ]
}

fn status_label(status: &str, language: &str) -> String {
    let (de, en) = match status {
        "ready" => ("einsatzbereit", "ready"),
        "in-inspection" => ("in Prüfung", "in inspection"),
        "defective" => ("defekt", "defective"),
        "in-repair" => ("in Reparatur", "in repair"),
        "retired" => ("ausgesondert", "retired"),
        other => return other.to_string(),
    };
    if language == "en" { en } else { de }.into()
}

fn result_label(result: &str, language: &str) -> String {
    let (de, en) = match result {
        "passed" => ("bestanden", "passed"),
        "passed-with-defects" => ("bestanden mit Mängeln", "passed with defects"),
        "failed" => ("nicht bestanden", "failed"),
        other => return other.to_string(),
    };
    if language == "en" { en } else { de }.into()
}

fn berlin_today() -> String {
    chrono::Utc::now()
        .with_timezone(&chrono_tz::Europe::Berlin)
        .format("%Y-%m-%d")
        .to_string()
}

fn year_bounds(params: &Value) -> (String, String) {
    let year = berlin_today()[..4].to_string();
    let from = params
        .get("from")
        .and_then(Value::as_str)
        .unwrap_or(&format!("{year}-01-01"))
        .to_string();
    let to = params
        .get("to")
        .and_then(Value::as_str)
        .unwrap_or(&format!("{year}-12-31"))
        .to_string();
    (from, to)
}

async fn places(auth: &forga_core::auth::AuthState) -> forga_core::error::ApiResult<(HashMap<String, String>, HashMap<String, String>)> {
    let vehicles: HashMap<String, String> = sqlx::query(
        r#"select id::text as id, coalesce(nullif(radio_call_sign, ''), designation) as label
           from masterdata.vehicle"#,
    )
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .map(|r| (r.get("id"), r.get("label")))
    .collect();
    let stations: HashMap<String, String> = sqlx::query(r#"select id::text as id, name from masterdata.station"#)
        .fetch_all(&auth.db.pool)
        .await?
        .into_iter()
        .map(|r| (r.get("id"), r.get("name")))
        .collect();
    Ok((vehicles, stations))
}

fn place_of(item: &Value, vehicles: &HashMap<String, String>, stations: &HashMap<String, String>) -> String {
    let location = item.get("location").and_then(Value::as_str).unwrap_or("");
    let loading = item.get("loadingPlace").and_then(Value::as_str).unwrap_or("");
    let assigned = if let Some(vid) = item.get("vehicleId").and_then(Value::as_str) {
        let v = vehicles.get(vid).cloned().unwrap_or_default();
        if loading.is_empty() {
            v
        } else {
            format!("{v} · {loading}")
        }
    } else if let Some(sid) = item.get("stationId").and_then(Value::as_str) {
        stations.get(sid).cloned().unwrap_or_default()
    } else {
        loading.to_string()
    };
    [location, assigned.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

async fn category_names(auth: &forga_core::auth::AuthState, language: &str) -> forga_core::error::ApiResult<HashMap<String, String>> {
    Ok(sqlx::query(r#"select key, name from equipment.category"#)
        .fetch_all(&auth.db.pool)
        .await?
        .into_iter()
        .map(|r| {
            let key: String = r.get("key");
            let name: Value = r.get("name");
            let label = name
                .get(language)
                .or_else(|| name.get("de"))
                .and_then(Value::as_str)
                .unwrap_or(&key)
                .to_string();
            (key, label)
        })
        .collect())
}

async fn list_items(
    auth: &forga_core::auth::AuthState,
    user: &forga_core::auth::AuthedUser,
    department_id: Option<&str>,
    include_retired: bool,
    status: Option<&str>,
) -> forga_core::error::ApiResult<Vec<Value>> {
    let Some(visible) = visible_depts(user, WRITE) else {
        return Ok(vec![]);
    };
    item_dtos_filtered(
        auth,
        visible.as_ref(),
        ItemFilter {
            category_key: None,
            type_key: None,
            for_vehicle_id: None,
            department_id,
            vehicle_id: None,
            status,
            q: "",
            include_retired,
            without_label: false,
            only: None,
        },
    )
    .await
}

fn form_text(form: &Value, language: &str) -> String {
    let Some(kind) = form.get("kind").and_then(Value::as_str) else {
        return String::new();
    };
    if kind == "approval" {
        let by = form.get("approvedBy").and_then(Value::as_str).unwrap_or("");
        let at = form
            .get("approvedAt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(10)
            .collect::<String>();
        return if language == "en" {
            format!("Approved by {by} on {at}")
        } else {
            format!("Bestätigt von {by} am {at}")
        };
    }
    let Some(fields) = form.get("fields").and_then(Value::as_array) else {
        return String::new();
    };
    fields
        .iter()
        .map(|field| {
            let label = field
                .get("label")
                .and_then(|l| l.get(language).or_else(|| l.get("de")))
                .and_then(Value::as_str)
                .unwrap_or("");
            let typ = field.get("type").and_then(Value::as_str).unwrap_or("");
            if typ == "checkbox" {
                let yes = field.get("value").and_then(Value::as_bool).unwrap_or(false);
                let v = if language == "en" {
                    if yes { "yes" } else { "no" }
                } else if yes {
                    "ja"
                } else {
                    "nein"
                };
                return format!("{label}: {v}");
            }
            let value = match field.get("value") {
                None | Some(Value::Null) => "–".into(),
                Some(Value::String(s)) if s.is_empty() => "–".into(),
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
            };
            let unit = field.get("unit").and_then(Value::as_str).unwrap_or("");
            if unit.is_empty() {
                format!("{label}: {value}")
            } else {
                format!("{label}: {value} {unit}")
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn checklist_text(checklist: &Value, language: &str) -> String {
    let Some(points) = checklist.as_array() else {
        return String::new();
    };
    let ok = if language == "en" { "OK" } else { "i. O." };
    let not_ok = if language == "en" { "not OK" } else { "n. i. O." };
    points
        .iter()
        .map(|c| {
            let point = c.get("point").and_then(Value::as_str).unwrap_or("");
            let state = c.get("state").and_then(Value::as_str).unwrap_or("");
            let value = c.get("value").and_then(Value::as_str).unwrap_or("");
            let shown = match state {
                "ok" => ok,
                "not-ok" => not_ok,
                _ => value,
            };
            format!("{point}: {shown}")
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Registers equipment list templates.
pub fn register_lists() {
    register_inventory();
    register_counts();
    register_due();
    register_loading();
    register_inspections();
    register_inspection_report();
    register_inspection_sheet();
    register_defects();
    register_retired();
    register_stock();
}

const SORTS: [(&str, &str, &str); 6] = [
    ("number", "Inventarnummer", "Inventory number"),
    ("name", "Bezeichnung", "Name"),
    ("type", "Gerätetyp", "Equipment type"),
    ("department", "Abteilung", "Department"),
    ("location", "Standort", "Location"),
    ("vehicle", "Fahrzeug", "Vehicle"),
];

/// Compares texts like `localeCompare` with `numeric: true` (digit runs by value, otherwise case-insensitive).
fn natural_cmp(a: &str, b: &str, numeric: bool) -> std::cmp::Ordering {
    // `localeCompare`: umlauts sort with their base letter.
    let fold = |t: &str| t.to_lowercase().replace('ä', "a").replace('ö', "o").replace('ü', "u");
    let (a, b) = (fold(a), fold(b));
    if !numeric {
        return a.cmp(&b);
    }
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, _) => return std::cmp::Ordering::Less,
            (_, None) => return std::cmp::Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let mut n = String::new();
                while let Some(&c) = x.peek() {
                    if c.is_ascii_digit() { n.push(c); x.next(); } else { break; }
                }
                let mut m = String::new();
                while let Some(&d) = y.peek() {
                    if d.is_ascii_digit() { m.push(d); y.next(); } else { break; }
                }
                let (n, m) = (n.trim_start_matches('0'), m.trim_start_matches('0'));
                let ord = n.len().cmp(&m.len()).then_with(|| n.cmp(m));
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(c), Some(d)) => {
                if c != d {
                    return c.cmp(&d);
                }
                x.next();
                y.next();
            }
        }
    }
}

/// Municipal asset number: a property "Anlagennummer" (or "Asset number") of the equipment type, when it has one.
fn asset_number(item: &Value) -> String {
    item.get("properties")
        .and_then(Value::as_object)
        .and_then(|props| {
            props.iter().find(|(name, _)| {
                let n = name.trim().to_lowercase();
                n == "anlagennummer" || n == "asset number"
            })
        })
        .and_then(|(_, v)| v.as_str())
        .unwrap_or("")
        .to_string()
}

struct InventoryRow {
    item: Value,
    place: String,
    category: String,
    type_name: String,
    department: String,
    vehicle: String,
}

/// The items of the filters, with the names the sort and the columns need (Nest `inventoryItems`).
async fn inventory_rows(
    auth: &forga_core::auth::AuthState,
    user: &forga_core::auth::AuthedUser,
    params: &Value,
    language: &str,
) -> forga_core::error::ApiResult<Vec<InventoryRow>> {
    let Some(visible) = visible_depts(user, WRITE) else {
        return Ok(vec![]);
    };
    let get = |key: &str| params.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    let items = item_dtos_filtered(
        auth,
        visible.as_ref(),
        ItemFilter {
            category_key: get("categoryKey"),
            type_key: get("typeKey"),
            for_vehicle_id: None,
            department_id: get("departmentId"),
            vehicle_id: get("vehicleId"),
            status: None,
            q: "",
            include_retired: false,
            without_label: false,
            only: None,
        },
    )
    .await?;
    let (vehicles, stations) = places(auth).await?;
    let categories = category_names(auth, language).await?;
    let type_names: HashMap<String, String> = sqlx::query("select key, name from equipment.equipment_type")
        .fetch_all(&auth.db.pool)
        .await?
        .into_iter()
        .map(|r| {
            let name: Value = r.get("name");
            let label = name
                .get(language)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| name.get("de").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            (r.get::<String, _>("key"), label)
        })
        .collect();
    let departments: HashMap<String, String> = sqlx::query("select id::text as id, short_name, name from masterdata.department")
        .fetch_all(&auth.db.pool)
        .await?
        .into_iter()
        .map(|r| {
            let short: String = r.get("short_name");
            (r.get("id"), if short.is_empty() { r.get("name") } else { short })
        })
        .collect();
    let station = get("stationId");
    Ok(items
        .into_iter()
        .filter(|i| station.is_none_or(|s| i.get("stationId").and_then(Value::as_str) == Some(s)))
        .map(|item| {
            let cat = item.get("categoryKey").and_then(Value::as_str).unwrap_or("").to_string();
            let type_name = item
                .get("typeKey")
                .and_then(Value::as_str)
                .and_then(|k| type_names.get(k))
                .cloned()
                .unwrap_or_default();
            let department = item
                .get("departmentId")
                .and_then(Value::as_str)
                .and_then(|d| departments.get(d))
                .cloned()
                .unwrap_or_default();
            let vehicle = item
                .get("vehicleId")
                .and_then(Value::as_str)
                .map(|v| vehicles.get(v).cloned().unwrap_or_default())
                .unwrap_or_default();
            InventoryRow {
                place: place_of(&item, &vehicles, &stations),
                category: categories.get(&cat).cloned().unwrap_or(cat),
                type_name,
                department,
                vehicle,
                item,
            }
        })
        .collect())
}

/// Filter choices: what the visible items actually have, filtered by the typed text (Nest `parameters`).
fn register_inventory_choices(list_id: &'static str) {
    async fn present(
        auth: &forga_core::auth::AuthState,
        user: &forga_core::auth::AuthedUser,
        field: &str,
    ) -> forga_core::error::ApiResult<std::collections::HashSet<String>> {
        let Some(visible) = visible_depts(user, WRITE) else {
            return Ok(Default::default());
        };
        let items = item_dtos_filtered(
            auth,
            visible.as_ref(),
            ItemFilter {
                category_key: None,
                type_key: None,
                for_vehicle_id: None,
                department_id: None,
                vehicle_id: None,
                status: None,
                q: "",
                include_retired: false,
                without_label: false,
                only: None,
            },
        )
        .await?;
        Ok(items.iter().filter_map(|i| i.get(field).and_then(Value::as_str).map(str::to_string)).collect())
    }
    fn options(mut found: Vec<(String, String)>, query: &str, language: &str) -> Value {
        let query = query.trim().to_lowercase();
        found.retain(|(_, label)| query.is_empty() || label.to_lowercase().contains(&query));
        found.sort_by(|a, b| natural_cmp(&a.1, &b.1, false));
        let _ = language;
        Value::Array(found.into_iter().map(|(value, label)| json!({ "value": value, "label": label })).collect())
    }
    register_choice_parameter(list_id, "categoryKey", |auth, user, query, language| async move {
        let keys = present(&auth, &user, "categoryKey").await?;
        let names = category_names(&auth, &language).await?;
        Ok(options(keys.into_iter().map(|k| { let label = names.get(&k).cloned().unwrap_or_else(|| k.clone()); (k, label) }).collect(), &query, &language))
    });
    register_choice_parameter(list_id, "typeKey", |auth, user, query, language| async move {
        let keys = present(&auth, &user, "typeKey").await?;
        let rows = sqlx::query("select key, name from equipment.equipment_type").fetch_all(&auth.db.pool).await?;
        let found = rows
            .into_iter()
            .filter(|r| keys.contains(&r.get::<String, _>("key")))
            .map(|r| {
                let name: Value = r.get("name");
                let label = name.get(language.as_str()).and_then(Value::as_str).filter(|s| !s.is_empty()).or_else(|| name.get("de").and_then(Value::as_str)).unwrap_or("").to_string();
                (r.get::<String, _>("key"), label)
            })
            .collect();
        Ok(options(found, &query, &language))
    });
    register_choice_parameter(list_id, "stationId", |auth, user, query, language| async move {
        let ids = present(&auth, &user, "stationId").await?;
        let rows = sqlx::query("select id::text as id, name from masterdata.station").fetch_all(&auth.db.pool).await?;
        let found = rows.into_iter().filter(|r| ids.contains(&r.get::<String, _>("id"))).map(|r| (r.get("id"), r.get("name"))).collect();
        Ok(options(found, &query, &language))
    });
    register_choice_parameter(list_id, "vehicleId", |auth, user, query, language| async move {
        let ids = present(&auth, &user, "vehicleId").await?;
        let rows = sqlx::query("select id::text as id, coalesce(nullif(radio_call_sign, ''), designation) as label from masterdata.vehicle where status <> 'retired'")
            .fetch_all(&auth.db.pool)
            .await?;
        let found = rows.into_iter().filter(|r| ids.contains(&r.get::<String, _>("id"))).map(|r| (r.get("id"), r.get("label"))).collect();
        Ok(options(found, &query, &language))
    });
}

fn inventory_params(with_view_options: bool) -> Vec<ListParamDef> {
    let mut params = vec![
        department_param(),
        list_param("categoryKey", "Kategorie", "Category", "choice"),
        list_param("typeKey", "Gerätetyp", "Equipment type", "choice"),
        list_param("stationId", "Wache", "Station", "choice"),
        list_param("vehicleId", "Fahrzeug", "Vehicle", "choice"),
    ];
    if with_view_options {
        params.push(list_param_select("sort", "Sortierung", "Sort by", &SORTS));
        params.push(list_param_select(
            "checklist",
            "Mit Spalten zum Abhaken",
            "With columns to tick off",
            &[("yes", "Ja (Geprüft, Bemerkung)", "Yes (checked, remark)")],
        ));
    }
    params
}

fn register_inventory() {
    let meta = meta_from_catalog("equipment.inventory", WRITE, false)
        .expect("catalog")
        .with_description(
            "Bestandsliste für die Inventur, filterbar und sortierbar, auf Wunsch mit Spalten zum Abhaken",
            "Stock list for the stocktaking, filterable and sortable, with columns to tick off on request",
        )
        .with_orientation("landscape")
        .with_parameters(inventory_params(true));
    let name = meta.name.clone();
    let base = json!([
        list_column("number", "Inventar-Nr.", "Inventory no.", None, None),
        list_column("asset", "Anlagen-Nr.", "Asset no.", None, None),
        list_column("name", "Gerät", "Item", Some(2.0), None),
        list_column("type", "Gerätetyp", "Equipment type", Some(1.5), None),
        list_column("category", "Kategorie", "Category", None, None),
        list_column("department", "Abteilung", "Department", None, None),
        list_column("serial", "Seriennr.", "Serial no.", None, None),
        list_column("place", "Standort", "Location", Some(1.5), None),
        list_column("quantity", "Menge", "Qty", Some(0.6), Some("right")),
        list_column("purchasedOn", "Angeschafft", "Purchased", None, None),
        list_column("price", "Preis", "Price", Some(0.8), Some("right")),
        list_column("status", "Status", "Status", None, None),
        list_column("next", "Nächste Prüfung", "Next inspection", None, None),
    ]);
    let tick = json!([
        list_column("checked", "Geprüft", "Checked", Some(0.7), Some("center")),
        list_column("remark", "Bemerkung", "Remark", Some(2.0), None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let base = base.clone();
        let tick = tick.clone();
        let name = name.clone();
        async move {
            let rows = inventory_rows(&auth, &user, &params, &language).await?;
            let sort = params.get("sort").and_then(Value::as_str).filter(|s| SORTS.iter().any(|(k, _, _)| k == s)).unwrap_or("number");
            let key = |r: &InventoryRow| -> String {
                match sort {
                    "name" => r.item.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                    "type" => r.type_name.clone(),
                    "department" => r.department.clone(),
                    "location" => r.place.clone(),
                    "vehicle" => r.vehicle.clone(),
                    _ => r.item.get("inventoryNumber").and_then(Value::as_str).unwrap_or("").to_string(),
                }
            };
            let number = |r: &InventoryRow| r.item.get("inventoryNumber").and_then(Value::as_str).unwrap_or("").to_string();
            let mut sorted = rows;
            sorted.sort_by(|a, b| natural_cmp(&key(a), &key(b), true).then_with(|| natural_cmp(&number(a), &number(b), true)));
            let sort_label = SORTS.iter().find(|(k, _, _)| *k == sort).map(|(_, de, en)| if language == "en" { *en } else { *de }).unwrap_or("");
            let with_ticks = params.get("checklist").and_then(Value::as_str) == Some("yes");
            let columns = if with_ticks {
                let mut all = base.as_array().cloned().unwrap_or_default();
                all.extend(tick.as_array().cloned().unwrap_or_default());
                Value::Array(all)
            } else {
                base
            };
            let out: Vec<Value> = sorted
                .iter()
                .map(|r| {
                    let i = &r.item;
                    let status = i.get("status").and_then(Value::as_str).unwrap_or("");
                    let blocked = i.get("blocked").and_then(Value::as_bool).unwrap_or(false);
                    let status_text = if blocked {
                        if language == "en" { BLOCKED_EN } else { BLOCKED_DE }.to_string()
                    } else {
                        status_label(status, &language)
                    };
                    json!({
                        "number": i.get("inventoryNumber"),
                        "asset": asset_number(i),
                        "name": i.get("name"),
                        "type": r.type_name,
                        "category": r.category,
                        "department": r.department,
                        "serial": i.get("serialNumber"),
                        "place": r.place,
                        "quantity": i.get("quantity"),
                        "purchasedOn": i.get("purchasedOn"),
                        "price": i.get("price"),
                        "status": status_text,
                        "next": i.get("nextDue"),
                        "checked": "",
                        "remark": "",
                    })
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(format!("{sort_label} · {}", out.len())),
                columns,
                rows: Value::Array(out),
                personal_data: false,
                purpose: None,
                person_ids: None,
            })
        }
    });
    register_inventory_choices("equipment.inventory");
}

/// How many items of which type are where (sum of the quantities), with the totals per type and overall.
fn register_counts() {
    let meta = meta_from_catalog("equipment.counts", WRITE, false)
        .expect("catalog")
        .with_description(
            "Anzahl je Gerätetyp und Standort mit Summen, zum Vergleich bei der Inventur",
            "Count per equipment type and location with totals, for comparison at the stocktaking",
        )
        .with_orientation("portrait")
        .with_parameters(inventory_params(false));
    let name = meta.name.clone();
    let columns = json!([
        list_column("type", "Gerätetyp", "Equipment type", Some(2.0), None),
        list_column("category", "Kategorie", "Category", None, None),
        list_column("place", "Standort", "Location", Some(2.0), None),
        list_column("count", "Anzahl", "Count", Some(0.7), Some("right")),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let items = inventory_rows(&auth, &user, &params, &language).await?;
            let de = language != "en";
            let none = if de { "(ohne Typ)" } else { "(no type)" };
            let nowhere = if de { "(ohne Standort)" } else { "(no location)" };
            // (type, category, place) → count, keeping the key of Nest: category key, name and place.
            let mut order: Vec<String> = Vec::new();
            let mut groups: HashMap<String, (String, String, String, i64)> = HashMap::new();
            for r in &items {
                let item_name = r.item.get("name").and_then(Value::as_str).unwrap_or("");
                let label = if !r.type_name.is_empty() { r.type_name.as_str() } else if !item_name.is_empty() { item_name } else { none };
                let category_key = r.item.get("categoryKey").and_then(Value::as_str).unwrap_or("");
                let key = format!("{category_key}\u{0}{label}\u{0}{}", r.place);
                let quantity = r.item.get("quantity").and_then(Value::as_i64).unwrap_or(1);
                let entry = groups.entry(key.clone()).or_insert_with(|| {
                    order.push(key.clone());
                    (
                        if r.type_name.is_empty() { none.to_string() } else { r.type_name.clone() },
                        r.category.clone(),
                        if r.place.is_empty() { nowhere.to_string() } else { r.place.clone() },
                        0,
                    )
                });
                entry.3 += quantity;
            }
            let mut sorted: Vec<(String, String, String, i64)> = order.iter().filter_map(|k| groups.get(k).cloned()).collect();
            let lang_en = !de;
            let _ = lang_en;
            sorted.sort_by(|a, b| {
                natural_cmp(&a.1, &b.1, false)
                    .then_with(|| natural_cmp(&a.0, &b.0, false))
                    .then_with(|| natural_cmp(&a.2, &b.2, false))
            });
            let total = if de { "Summe" } else { "Total" };
            let mut rows: Vec<Value> = Vec::new();
            for (i, group) in sorted.iter().enumerate() {
                rows.push(json!({ "type": group.0, "category": group.1, "place": group.2, "count": group.3 }));
                let last_of_kind = sorted.get(i + 1).is_none_or(|next| next.0 != group.0 || next.1 != group.1);
                if last_of_kind {
                    let same: Vec<&(String, String, String, i64)> = sorted.iter().filter(|g| g.0 == group.0 && g.1 == group.1).collect();
                    if same.len() > 1 {
                        rows.push(json!({ "type": format!("{total} {}", group.0), "category": "", "place": "", "count": same.iter().map(|g| g.3).sum::<i64>() }));
                    }
                }
            }
            rows.push(json!({ "type": total, "category": "", "place": "", "count": sorted.iter().map(|g| g.3).sum::<i64>() }));
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(items.len().to_string()),
                columns,
                rows: Value::Array(rows),
                personal_data: false,
                purpose: None,
                person_ids: None,
            })
        }
    });
    register_inventory_choices("equipment.counts");
}

fn register_due() {
    let meta = meta_from_catalog("equipment.due", WRITE, false)
        .expect("catalog")
        .with_orientation("landscape")
        .with_signature_column()
        .with_parameters(vec![
            list_param("until", "Fällig bis", "Due until", "date"),
            department_param(),
        ]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("due", "Fällig", "Due", None, None),
        list_column("inspection", "Prüfung", "Inspection", Some(2.0), None),
        list_column("number", "Inventar-Nr.", "Inventory no.", None, None),
        list_column("name", "Gerät", "Item", Some(2.0), None),
        list_column("place", "Standort", "Location", Some(1.5), None),
        list_column("last", "Zuletzt", "Last", None, None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let settings: Option<Value> =
                sqlx::query_scalar("select value from core.setting where section = 'equipment.settings'")
                    .fetch_optional(&auth.db.pool)
                    .await?;
            let due_soon = settings
                .as_ref()
                .and_then(|v| v.get("dueSoonDays"))
                .and_then(Value::as_i64)
                .unwrap_or(30);
            let until = params
                .get("until")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    (chrono::Utc::now() + chrono::Duration::days(due_soon))
                        .with_timezone(&chrono_tz::Europe::Berlin)
                        .format("%Y-%m-%d")
                        .to_string()
                });
            let items = list_items(&auth, &user, department_id, false, None).await?;
            let (vehicles, stations) = places(&auth).await?;
            let mut rows = Vec::new();
            for i in items {
                let dues = i.get("dues").and_then(Value::as_array).cloned().unwrap_or_default();
                for d in dues {
                    let due_on = d.get("dueOn").and_then(Value::as_str);
                    let Some(due) = due_on.filter(|d| *d <= until.as_str()) else {
                        continue;
                    };
                    let insp_name = d
                        .get("name")
                        .and_then(|n| n.get(&language).or_else(|| n.get("de")))
                        .and_then(Value::as_str)
                        .unwrap_or_else(|| d.get("key").and_then(Value::as_str).unwrap_or(""));
                    rows.push(json!({
                        "due": due,
                        "inspection": insp_name,
                        "number": i.get("inventoryNumber"),
                        "name": i.get("name"),
                        "place": place_of(&i, &vehicles, &stations),
                        "last": d.get("lastDate"),
                    }));
                }
            }
            rows.sort_by(|a, b| {
                a.get("due")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.get("due").and_then(Value::as_str).unwrap_or(""))
            });
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(format!("≤ {until}")),
                columns,
                rows: Value::Array(rows),
                personal_data: false,
                purpose: None,
                person_ids: None,
            })
        }
    });
}

fn register_loading() {
    let meta = meta_from_catalog("equipment.loading", WRITE, false)
        .expect("catalog")
        .with_description(
            "Beladung je Fahrzeug nach Beladeplatz",
            "Equipment per vehicle by loading place",
        )
        .with_signature_column()
        .with_parameters(vec![department_param()]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("vehicle", "Fahrzeug", "Vehicle", None, None),
        list_column("place", "Beladeplatz", "Loading place", None, None),
        list_column("name", "Gerät", "Item", Some(2.0), None),
        list_column("number", "Inventar-Nr.", "Inventory no.", None, None),
        list_column("quantity", "Menge", "Qty", Some(0.6), Some("right")),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let items = list_items(&auth, &user, department_id, false, None).await?;
            let (vehicles, _) = places(&auth).await?;
            let mut rows: Vec<Value> = items
                .into_iter()
                .filter(|i| i.get("vehicleId").and_then(Value::as_str).is_some())
                .map(|i| {
                    let vid = i.get("vehicleId").and_then(Value::as_str).unwrap_or("");
                    json!({
                        "vehicle": vehicles.get(vid).cloned().unwrap_or_default(),
                        "place": i.get("loadingPlace").and_then(Value::as_str).unwrap_or(""),
                        "name": i.get("name"),
                        "number": i.get("inventoryNumber"),
                        "quantity": i.get("quantity"),
                    })
                })
                .collect();
            rows.sort_by(|a, b| {
                let av = a.get("vehicle").and_then(Value::as_str).unwrap_or("");
                let bv = b.get("vehicle").and_then(Value::as_str).unwrap_or("");
                av.cmp(bv)
                    .then_with(|| {
                        a.get("place")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .cmp(b.get("place").and_then(Value::as_str).unwrap_or(""))
                    })
                    .then_with(|| {
                        a.get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
                    })
            });
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: None,
                columns,
                rows: Value::Array(rows),
                personal_data: false,
                purpose: None,
                person_ids: None,
            })
        }
    });
}

fn register_inspections() {
    let meta = meta_from_catalog("equipment.inspections", WRITE, true)
        .expect("catalog")
        .with_orientation("landscape")
        .with_parameters(period_params());
    let name = meta.name.clone();
    let columns = json!([
        list_column("date", "Datum", "Date", None, None),
        list_column("number", "Inventar-Nr.", "Inventory no.", None, None),
        list_column("name", "Gerät", "Item", Some(2.0), None),
        list_column("inspection", "Prüfung", "Inspection", Some(1.5), None),
        list_column("result", "Ergebnis", "Result", None, None),
        list_column("by", "Prüfer", "Inspector", Some(1.2), None),
        list_column("next", "Nächste", "Next", None, None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let Some(visible) = visible_depts(&user, WRITE) else {
                return empty(&name, &language, columns, true);
            };
            let (from, to) = year_bounds(&params);
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let rows_db = sqlx::query(
                r#"select insp.date, insp.inspection_key, insp.result, insp.next_due_on,
                          insp.inspector_person_id, insp.inspector_company, insp.recorded_by,
                          i.inventory_number, i.name, i.department_id, i.id as item_id
                   from equipment.inspection insp
                   join equipment.item i on i.id = insp.item_id
                   where insp.cancelled = false
                     and insp.date >= $1 and insp.date <= $2
                     and ($3::text[] is null or i.department_id = any($3))
                     and ($4::text is null or i.department_id = $4)
                   order by insp.date"#,
            )
            .bind(&from)
            .bind(&to)
            .bind(visible.as_ref())
            .bind(department_id)
            .fetch_all(&auth.db.pool)
            .await?;
            let item_ids: Vec<Uuid> = rows_db.iter().map(|r| r.get("item_id")).collect();
            let items = if item_ids.is_empty() {
                vec![]
            } else {
                crate::item_dtos(&auth, Some(&item_ids)).await?
            };
            let insp_name = |item_id: &str, key: &str| -> String {
                items
                    .iter()
                    .find(|i| i.get("id").and_then(Value::as_str) == Some(item_id))
                    .and_then(|i| i.get("inspections").and_then(Value::as_array))
                    .and_then(|arr| {
                        arr.iter().find(|t| t.get("key").and_then(Value::as_str) == Some(key))
                    })
                    .and_then(|t| {
                        t.get("name")
                            .and_then(|n| n.get(&language).or_else(|| n.get("de")))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or(key)
                    .to_string()
            };
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = rows_db
                .into_iter()
                .map(|r| {
                    let item_id: Uuid = r.get("item_id");
                    let key: String = r.get("inspection_key");
                    let result: String = r.get("result");
                    if let Some(pid) = r.get::<Option<String>, _>("inspector_person_id") {
                        person_ids.push(pid);
                    }
                    let company: String = r.get("inspector_company");
                    let recorded: String = r.get("recorded_by");
                    let by = if !company.is_empty() {
                        company
                    } else {
                        recorded
                    };
                    json!({
                        "date": r.get::<String, _>("date"),
                        "number": r.get::<String, _>("inventory_number"),
                        "name": r.get::<String, _>("name"),
                        "inspection": insp_name(&item_id.to_string(), &key),
                        "result": result_label(&result, &language),
                        "by": by,
                        "next": r.get::<Option<String>, _>("next_due_on"),
                    })
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(format!("{from} – {to}")),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

/// The procedure of one inspection of one item as a printable sheet to take along and fill in by hand (Nest
/// `EquipmentLists.sheet`): the check points with boxes for "OK" / "not OK", lines for measurements, the result, the
/// next due date and the signature.
fn register_inspection_sheet() {
    let meta = meta_from_catalog("equipment.inspection-sheet", READ, false)
        .expect("catalog")
        .with_description(
            "Leerer Prüfablauf mit den Prüfpunkten einer Prüfart für ein Gerät, zum Ausdrucken und Ausfüllen",
            "Blank procedure with the check points of an inspection type for one item, to print and fill in",
        )
        .with_orientation("portrait")
        .with_signature_column()
        .with_parameters(vec![
            list_param("itemId", "Gerät", "Item", "choice"),
            list_param("inspectionKey", "Prüfart (Schlüssel)", "Inspection type (key)", "text"),
        ])
        .with_schema_required(&["itemId", "inspectionKey"]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("point", "Prüfpunkt", "Check point", Some(4.0), None),
        list_column("ok", "i. O.", "OK", Some(0.7), Some("center")),
        list_column("notOk", "n. i. O.", "not OK", Some(0.7), Some("center")),
        list_column("note", "Bemerkung", "Remark", Some(3.0), None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let Some(visible) = visible_depts(&user, READ) else {
                return empty(&name, &language, columns, false);
            };
            let item_id = params.get("itemId").and_then(Value::as_str).and_then(|id| Uuid::parse_str(id).ok());
            let inspection_key = params.get("inspectionKey").and_then(Value::as_str).unwrap_or_default().to_string();
            let Some(item_id) = item_id else {
                return empty(&name, &language, columns, false);
            };
            let dtos = item_dtos_filtered(
                &auth,
                visible.as_ref(),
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
                    only: Some(&[item_id]),
                },
            )
            .await?;
            let Some(item) = dtos.into_iter().next() else {
                return empty(&name, &language, columns, false);
            };
            let Some(kind) = item
                .get("inspections")
                .and_then(Value::as_array)
                .and_then(|list| list.iter().find(|t| t.get("key").and_then(Value::as_str) == Some(inspection_key.as_str())))
                .cloned()
            else {
                return empty(&name, &language, columns, false);
            };
            // `only` bypasses the department filter: the item must be visible to the user.
            let department = item.get("departmentId").and_then(Value::as_str).unwrap_or_default();
            if let Some(departments) = visible.as_ref() {
                if !departments.iter().any(|d| d == department) {
                    return empty(&name, &language, columns, false);
                }
            }
            let de = language == "de";
            let boxed = "[   ]";
            let type_name = kind
                .get("name")
                .and_then(|n| n.get(language.as_str()))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| kind.get("name").and_then(|n| n.get("de")).and_then(Value::as_str))
                .unwrap_or_default()
                .to_string();
            let due = item
                .get("dues")
                .and_then(Value::as_array)
                .and_then(|dues| dues.iter().find(|d| d.get("key").and_then(Value::as_str) == Some(inspection_key.as_str())))
                .and_then(|d| d.get("dueOn"))
                .and_then(Value::as_str)
                .map(|d| format!("{} {d}", if de { "fällig" } else { "due" }))
                .unwrap_or_default();
            let subtitle = [
                format!(
                    "{} {}",
                    item.get("inventoryNumber").and_then(Value::as_str).unwrap_or_default(),
                    item.get("name").and_then(Value::as_str).unwrap_or_default()
                ),
                type_name,
                due,
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
            let mut rows: Vec<Value> = kind
                .get("checklist")
                .and_then(Value::as_array)
                .map(|points| {
                    points
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|point| json!({ "point": point, "ok": boxed, "notOk": boxed, "note": "" }))
                        .collect()
                })
                .unwrap_or_default();
            for point in [
                if de { "Messwerte" } else { "Measurements" },
                if de { "Gesamtergebnis: bestanden / mit Mängeln / nicht bestanden" } else { "Overall result: passed / with defects / failed" },
                if de { "Datum der Prüfung / nächste Prüfung fällig am" } else { "Date of inspection / next inspection due" },
            ] {
                rows.push(json!({ "point": point, "ok": "", "notOk": "", "note": "" }));
            }
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(subtitle),
                columns,
                rows: Value::Array(rows),
                personal_data: false,
                purpose: None,
                person_ids: None,
            })
        }
    });
    register_choice_parameter("equipment.inspection-sheet", "itemId", |auth, user, query, _language| async move {
        let Some(visible) = visible_depts(&user, READ) else {
            return Ok(json!([]));
        };
        let rows = sqlx::query(
            r#"select id::text as id, inventory_number, name from equipment.item
               where ($1::text[] is null or department_id = any($1))
               order by inventory_number limit 5000"#,
        )
        .bind(visible.as_ref())
        .fetch_all(&auth.db.pool)
        .await?;
        let words: Vec<String> = query.split_whitespace().map(|w| w.to_lowercase()).collect();
        let options: Vec<Value> = rows
            .into_iter()
            .filter(|r| {
                let hay = format!("{} {}", r.get::<String, _>("inventory_number"), r.get::<String, _>("name")).to_lowercase();
                words.iter().all(|w| hay.contains(w))
            })
            .take(50)
            .map(|r| json!({ "value": r.get::<String, _>("id"), "label": format!("{} {}", r.get::<String, _>("inventory_number"), r.get::<String, _>("name")) }))
            .collect();
        Ok(Value::Array(options))
    });
}

fn register_inspection_report() {
    let meta = meta_from_catalog("equipment.inspection-report", WRITE, true)
        .expect("catalog")
        .with_description(
            "Eine Prüfung oder alle Prüfungen eines Tages mit Checkliste, Messwerten und Unterschrift",
            "One inspection or all inspections of a day with checklist, measurements and signature",
        )
        .with_orientation("landscape")
        .with_signature_column()
        .with_parameters(vec![
            list_param("date", "Tag", "Day", "date"),
            department_param(),
            list_param("inspectionId", "Einzelne Prüfung", "Single inspection", "choice"),
        ]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("item", "Gerät", "Item", Some(2.0), None),
        list_column("inspection", "Prüfung", "Inspection", Some(1.3), None),
        list_column("result", "Ergebnis", "Result", None, None),
        list_column("checklist", "Checkliste", "Checklist", Some(3.0), None),
        list_column("form", "Formular / Bestätigung", "Form / approval", Some(2.0), None),
        list_column("measurements", "Messwerte / Bemerkung", "Measurements / notes", Some(2.0), None),
        list_column("by", "Prüfer", "Inspector", Some(1.3), None),
        list_column("next", "Nächste", "Next", None, None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let Some(visible) = visible_depts(&user, WRITE) else {
                return empty(&name, &language, columns, true);
            };
            let inspection_id = params.get("inspectionId").and_then(Value::as_str);
            let date = params
                .get("date")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(berlin_today);
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let rows_db = if let Some(id) = inspection_id {
                let Ok(uuid) = Uuid::parse_str(id) else {
                    return empty(&name, &language, columns, true);
                };
                sqlx::query(
                    r#"select insp.id, insp.date, insp.inspection_key, insp.result, insp.next_due_on,
                              insp.inspector_person_id, insp.inspector_company, insp.recorded_by,
                              insp.checklist, insp.form, insp.measurements, insp.notes,
                              i.inventory_number, i.name, i.id as item_id
                       from equipment.inspection insp
                       join equipment.item i on i.id = insp.item_id
                       where insp.id = $1
                         and ($2::text[] is null or i.department_id = any($2))"#,
                )
                .bind(uuid)
                .bind(visible.as_ref())
                .fetch_all(&auth.db.pool)
                .await?
            } else {
                sqlx::query(
                    r#"select insp.id, insp.date, insp.inspection_key, insp.result, insp.next_due_on,
                              insp.inspector_person_id, insp.inspector_company, insp.recorded_by,
                              insp.checklist, insp.form, insp.measurements, insp.notes,
                              i.inventory_number, i.name, i.id as item_id
                       from equipment.inspection insp
                       join equipment.item i on i.id = insp.item_id
                       where insp.cancelled = false and insp.date = $1
                         and ($2::text[] is null or i.department_id = any($2))
                         and ($3::text is null or i.department_id = $3)
                       order by insp.date, i.inventory_number"#,
                )
                .bind(&date)
                .bind(visible.as_ref())
                .bind(department_id)
                .fetch_all(&auth.db.pool)
                .await?
            };
            let item_ids: Vec<Uuid> = rows_db.iter().map(|r| r.get("item_id")).collect();
            let items = if item_ids.is_empty() {
                vec![]
            } else {
                crate::item_dtos(&auth, Some(&item_ids)).await?
            };
            let insp_name = |item_id: &str, key: &str| -> String {
                items
                    .iter()
                    .find(|i| i.get("id").and_then(Value::as_str) == Some(item_id))
                    .and_then(|i| i.get("inspections").and_then(Value::as_array))
                    .and_then(|arr| {
                        arr.iter().find(|t| t.get("key").and_then(Value::as_str) == Some(key))
                    })
                    .and_then(|t| {
                        t.get("name")
                            .and_then(|n| n.get(&language).or_else(|| n.get("de")))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or(key)
                    .to_string()
            };
            let inspector_ids: Vec<String> = rows_db
                .iter()
                .filter_map(|r| r.get::<Option<String>, _>("inspector_person_id"))
                .collect();
            let names: HashMap<String, String> = if inspector_ids.is_empty() {
                HashMap::new()
            } else {
                sqlx::query(
                    r#"select id::text as id, last_name, first_name from masterdata.person where id::text = any($1)"#,
                )
                .bind(&inspector_ids)
                .fetch_all(&auth.db.pool)
                .await?
                .into_iter()
                .map(|r| {
                    (
                        r.get("id"),
                        format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                    )
                })
                .collect()
            };
            let subtitle = if inspection_id.is_some() {
                rows_db
                    .first()
                    .map(|r| r.get::<String, _>("date"))
                    .unwrap_or_default()
            } else {
                date.clone()
            };
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = rows_db
                .into_iter()
                .map(|r| {
                    let item_id: Uuid = r.get("item_id");
                    let key: String = r.get("inspection_key");
                    let result: String = r.get("result");
                    let checklist: Value = r.get("checklist");
                    let form: Value = r.get::<Option<Value>, _>("form").unwrap_or_else(|| json!({}));
                    let measurements: String = r.get("measurements");
                    let notes: String = r.get("notes");
                    let company: String = r.get("inspector_company");
                    let recorded: String = r.get("recorded_by");
                    let pid = r.get::<Option<String>, _>("inspector_person_id");
                    if let Some(ref p) = pid {
                        person_ids.push(p.clone());
                    }
                    let by = if !company.is_empty() {
                        company
                    } else if let Some(p) = pid.as_ref().and_then(|id| names.get(id)) {
                        p.clone()
                    } else {
                        recorded
                    };
                    let meas = [measurements.as_str(), notes.as_str()]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · ");
                    json!({
                        "item": format!("{} {}", r.get::<String, _>("inventory_number"), r.get::<String, _>("name")),
                        "inspection": insp_name(&item_id.to_string(), &key),
                        "result": result_label(&result, &language),
                        "checklist": checklist_text(&checklist, &language),
                        "form": form_text(&form, &language),
                        "measurements": meas,
                        "by": by,
                        "next": r.get::<Option<String>, _>("next_due_on"),
                    })
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(subtitle),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
    register_choice_parameter("equipment.inspection-report", "inspectionId", |auth, user, query, _language| async move {
        let Some(visible) = visible_depts(&user, WRITE) else {
            return Ok(json!([]));
        };
        let words: Vec<String> = query
            .split_whitespace()
            .filter(|w| !w.is_empty())
            .map(|w| w.to_lowercase())
            .collect();
        let rows = sqlx::query(
            r#"select insp.id::text as id, insp.date, insp.inspection_key,
                      i.inventory_number, i.name
               from equipment.inspection insp
               join equipment.item i on i.id = insp.item_id
               where insp.cancelled = false
                 and ($1::text[] is null or i.department_id = any($1))
               order by insp.date desc
               limit 200"#,
        )
        .bind(visible.as_ref())
        .fetch_all(&auth.db.pool)
        .await?;
        let mut options = Vec::new();
        for r in rows {
            let number: String = r.get("inventory_number");
            let name: String = r.get("name");
            let hay = format!("{} {}", number.to_lowercase(), name.to_lowercase());
            if !words.is_empty() && !words.iter().all(|w| hay.contains(w)) {
                continue;
            }
            let date: String = r.get("date");
            let key: String = r.get("inspection_key");
            options.push(json!({
                "value": r.get::<String, _>("id"),
                "label": format!("{number} {name}"),
                "description": format!("{date} · {key}"),
            }));
            if options.len() >= 50 {
                break;
            }
        }
        Ok(Value::Array(options))
    });
}

fn register_defects() {
    let meta = meta_from_catalog("equipment.defects", WRITE, true)
        .expect("catalog")
        .with_parameters(vec![department_param()]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("date", "Gemeldet", "Reported", None, None),
        list_column("number", "Inventar-Nr.", "Inventory no.", None, None),
        list_column("name", "Gerät", "Item", Some(1.5), None),
        list_column("description", "Mangel", "Defect", Some(2.5), None),
        list_column("by", "Von", "By", None, None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let Some(visible) = visible_depts(&user, WRITE) else {
                return empty(&name, &language, columns, true);
            };
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let rows_db = sqlx::query(
                r#"select d.description, d.finding_name, d.finding_result, d.reported_by, d.reported_at,
                          i.inventory_number, i.name, i.department_id
                   from equipment.defect d
                   join equipment.item i on i.id = d.item_id
                   where d.status in ('reported', 'in-progress')
                     and ($1::text[] is null or i.department_id = any($1))
                     and ($2::text is null or i.department_id = $2)
                   order by d.reported_at desc"#,
            )
            .bind(visible.as_ref())
            .bind(department_id)
            .fetch_all(&auth.db.pool)
            .await?;
            let rows: Vec<Value> = rows_db
                .into_iter()
                .map(|r| {
                    let reported: chrono::DateTime<chrono::Utc> = r.get("reported_at");
                    let finding_name: Option<Value> = r.get("finding_name");
                    let finding_result: Option<String> = r.get("finding_result");
                    let description: String = r.get("description");
                    let text = defect_text(
                        &description,
                        finding_name.as_ref(),
                        finding_result.as_deref(),
                        &language,
                    );
                    json!({
                        "date": reported.with_timezone(&chrono_tz::Europe::Berlin).format("%Y-%m-%d").to_string(),
                        "number": r.get::<String, _>("inventory_number"),
                        "name": r.get::<String, _>("name"),
                        "description": text,
                        "by": r.get::<String, _>("reported_by"),
                    })
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: None,
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: None,
            })
        }
    });
}

fn register_retired() {
    let meta = meta_from_catalog("equipment.retired", WRITE, false)
        .expect("catalog")
        .with_parameters(period_params());
    let name = meta.name.clone();
    let columns = json!([
        list_column("date", "Datum", "Date", None, None),
        list_column("number", "Inventar-Nr.", "Inventory no.", None, None),
        list_column("name", "Gerät", "Item", Some(2.0), None),
        list_column("reason", "Grund", "Reason", Some(2.0), None),
        list_column("disposition", "Verbleib", "Disposition", Some(1.5), None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let from = params
                .get("from")
                .and_then(Value::as_str)
                .unwrap_or("1900-01-01");
            let to = params
                .get("to")
                .and_then(Value::as_str)
                .unwrap_or("2999-12-31");
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let items = list_items(&auth, &user, department_id, true, Some("retired")).await?;
            let rows: Vec<Value> = items
                .into_iter()
                .filter_map(|i| {
                    let retirement = i.get("retirement")?;
                    let date = retirement.get("date").and_then(Value::as_str)?;
                    if date < from || date > to {
                        return None;
                    }
                    Some(json!({
                        "date": date,
                        "number": i.get("inventoryNumber"),
                        "name": i.get("name"),
                        "reason": retirement.get("reason").and_then(Value::as_str).unwrap_or(""),
                        "disposition": retirement.get("disposition").and_then(Value::as_str).unwrap_or(""),
                    }))
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: None,
                columns,
                rows: Value::Array(rows),
                personal_data: false,
                purpose: None,
                person_ids: None,
            })
        }
    });
}

fn register_stock() {
    let meta = meta_from_catalog("equipment.stock", WRITE, false)
        .expect("catalog")
        .with_parameters(vec![department_param()]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("category", "Kategorie", "Category", None, None),
        list_column("name", "Art", "Kind", Some(2.0), None),
        list_column("place", "Standort", "Location", Some(1.5), None),
        list_column("quantity", "Menge", "Qty", Some(0.7), Some("right")),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let stock: HashMap<String, String> = sqlx::query(
                r#"select key, name from equipment.category where tracking = 'stock'"#,
            )
            .fetch_all(&auth.db.pool)
            .await?
            .into_iter()
            .map(|r| {
                let key: String = r.get("key");
                let name: Value = r.get("name");
                let label = name
                    .get(&language)
                    .or_else(|| name.get("de"))
                    .and_then(Value::as_str)
                    .unwrap_or(&key)
                    .to_string();
                (key, label)
            })
            .collect();
            let items = list_items(&auth, &user, department_id, false, None).await?;
            let (vehicles, stations) = places(&auth).await?;
            let mut rows: Vec<Value> = items
                .into_iter()
                .filter(|i| {
                    i.get("categoryKey")
                        .and_then(Value::as_str)
                        .is_some_and(|k| stock.contains_key(k))
                })
                .map(|i| {
                    let cat = i.get("categoryKey").and_then(Value::as_str).unwrap_or("");
                    json!({
                        "category": stock.get(cat).cloned().unwrap_or_default(),
                        "name": i.get("name"),
                        "place": place_of(&i, &vehicles, &stations),
                        "quantity": i.get("quantity"),
                    })
                })
                .collect();
            rows.sort_by(|a, b| {
                a.get("category")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.get("category").and_then(Value::as_str).unwrap_or(""))
                    .then_with(|| {
                        a.get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
                    })
            });
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: None,
                columns,
                rows: Value::Array(rows),
                personal_data: false,
                purpose: None,
                person_ids: None,
            })
        }
    });
}

fn empty(
    name: &Value,
    language: &str,
    columns: Value,
    personal: bool,
) -> forga_core::error::ApiResult<ListData> {
    Ok(ListData {
        title: list_title(name, language),
        subtitle: None,
        columns,
        rows: json!([]),
        personal_data: personal,
        purpose: None,
        person_ids: None,
    })
}
