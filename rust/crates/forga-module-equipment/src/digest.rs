//! Deadline provider for the weekly digest (Nest `EquipmentData.deadlines`).

use std::collections::HashMap;

use forga_core::db::Db;
use forga_core::digest::{self, DeadlineInput, Text};
use forga_core::validate::berlin_today;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::due::{compute_dues, LastInspection};
use crate::resolve::{inspections_from_keys, json_string_keys, load_catalog, type_inspection_keys};

const INSPECT: &str = "equipment.inspect";
const WRITE: &str = "equipment.write";
const BREATHING_INSPECT: &str = "equipment.breathing.inspect";
const BREATHING_WRITE: &str = "equipment.breathing.write";

/// Registers equipment deadlines with the digest registry.
pub fn register() {
    digest::register_deadline_provider("equipment", "equipment.items", |db, as_of| async move {
        deadlines(db, as_of).await
    });
}

async fn deadlines(db: Db, as_of: String) -> anyhow::Result<Vec<DeadlineInput>> {
    let pool = &db.pool;
    let today = if as_of.is_empty() { berlin_today() } else { as_of };
    let settings = sqlx::query_scalar::<_, Value>("select value from core.setting where section = 'equipment.general'")
        .fetch_optional(pool)
        .await?
        .unwrap_or(json!({}));
    let inspection_lead = settings.get("inspectionLeadDays").and_then(Value::as_i64).unwrap_or(30);
    let expiry_lead = settings.get("expiryLeadDays").and_then(Value::as_i64).unwrap_or(90);

    let categories: HashMap<String, (Value, bool)> = sqlx::query("select key, name, breathing_apparatus from equipment.category")
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|r| (r.get("key"), (r.get("name"), r.get("breathing_apparatus"))))
        .collect();

    let vehicles: HashMap<String, String> = sqlx::query(
        r#"select id::text as id, coalesce(nullif(radio_call_sign, ''), designation) as label from masterdata.vehicle"#,
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| (r.get("id"), r.get("label")))
    .collect();

    let catalog = load_catalog(pool).await.map_err(|e| anyhow::anyhow!("{}", e.body.code))?;
    let type_keys = type_inspection_keys(pool).await.map_err(|e| anyhow::anyhow!("{}", e.body.code))?;

    let item_rows = sqlx::query(
        r#"select id, inventory_number, name, type_key, category_key, department_id, vehicle_id, expires_on,
                  inspection_keys, interval_overrides, status, triggered, for_vehicle_id, purchased_on, created_on
           from equipment.item where status <> 'retired' order by inventory_number limit 5000"#,
    )
    .fetch_all(pool)
    .await?;

    let ids: Vec<Uuid> = item_rows.iter().map(|r| r.get("id")).collect();
    let mut last_by_item: HashMap<Uuid, HashMap<String, LastInspection>> = HashMap::new();
    if !ids.is_empty() {
        let insp = sqlx::query(
            r#"select item_id, inspection_key, date, next_due_on, result
               from equipment.inspection
               where cancelled = false and item_id = any($1)
               order by date desc, id desc"#,
        )
        .bind(&ids)
        .fetch_all(pool)
        .await?;
        for r in insp {
            let item_id: Uuid = r.get("item_id");
            let key: String = r.get("inspection_key");
            last_by_item.entry(item_id).or_default().entry(key).or_insert(LastInspection {
                date: r.get("date"),
                next_due_on: r.get("next_due_on"),
                result: r.get("result"),
            });
        }
    }

    let mut out = Vec::new();
    let empty_last = HashMap::new();
    for r in &item_rows {
        let id: Uuid = r.get("id");
        let inventory: String = r.get("inventory_number");
        let name: String = r.get("name");
        let category_key: String = r.get("category_key");
        let department_id: String = r.get("department_id");
        let vehicle_id: Option<String> = r.get("vehicle_id");
        let breathing = categories.get(&category_key).map(|(_, b)| *b).unwrap_or(false);
        let inspect = if breathing { BREATHING_INSPECT } else { INSPECT };
        let write = if breathing { BREATHING_WRITE } else { WRITE };
        let label = format!("{inventory} {name}");
        let group = group_text(categories.get(&category_key).map(|(n, _)| n), vehicle_id.as_deref().and_then(|v| vehicles.get(v)));

        let type_key: Option<String> = r.get("type_key");
        let own: Option<Value> = r.get("inspection_keys");
        let keys = match &own {
            Some(v) if !v.is_null() => json_string_keys(v.clone()),
            _ => type_key.as_ref().and_then(|k| type_keys.get(k).cloned()).unwrap_or_default(),
        };
        let overrides: Value = r.get("interval_overrides");
        let override_map = overrides.as_object().cloned().unwrap_or_default();
        let inspections = inspections_from_keys(&keys, &catalog, &override_map);
        let triggered: Value = r.get("triggered");
        let triggered_map = triggered.as_object().cloned().unwrap_or_default();
        let for_vehicle: Option<String> = r.get("for_vehicle_id");
        let purchased_on: Option<String> = r.get("purchased_on");
        let created_on: String = r.get("created_on");
        let last = last_by_item.get(&id).unwrap_or(&empty_last);
        let dues = compute_dues(
            &inspections,
            last,
            &triggered_map,
            &today,
            purchased_on.as_deref(),
            &created_on,
            for_vehicle.is_none(),
        );

        for due in &dues {
            let Some(due_on) = due.get("dueOn").and_then(Value::as_str) else { continue };
            let key = due.get("key").and_then(Value::as_str).unwrap_or("inspection");
            let due_name = due.get("name").cloned().unwrap_or(Value::Null);
            let (de, en) = localized(&due_name);
            out.push(DeadlineInput {
                id: format!("inspection:{id}:{key}"),
                kind: "equipment-inspection".into(),
                title: Text::new(format!("Prüfung: {de}"), format!("Inspection: {en}")),
                subject_type: "equipment.item".into(),
                subject_id: id.to_string(),
                subject_label: label.clone(),
                due_on: due_on.to_string(),
                lead_days: inspection_lead,
                department_ids: vec![department_id.clone()],
                permissions: vec![inspect.into()],
                person_ids: None,
                group: Some(group.clone()),
                health: false,
                person_id: None,
                to: Some(format!("/equipment/items/{id}?tab=inspections")),
                held: false,
            });
        }

        if let Some(expires_on) = r.get::<Option<String>, _>("expires_on") {
            out.push(DeadlineInput {
                id: format!("expires:{id}"),
                kind: "equipment-expires".into(),
                title: Text::new("Gerät läuft ab (aussondern)", "Item expires (retire)"),
                subject_type: "equipment.item".into(),
                subject_id: id.to_string(),
                subject_label: label.clone(),
                due_on: expires_on,
                lead_days: expiry_lead,
                department_ids: vec![department_id.clone()],
                permissions: vec![write.into()],
                person_ids: None,
                group: Some(group.clone()),
                health: false,
                person_id: None,
                to: Some(format!("/equipment/items/{id}")),
                held: false,
            });
        }
    }

    let defects = sqlx::query(
        r#"select d.id, d.description, d.reported_at, i.id as item_id, i.inventory_number, i.name as item_name,
                  i.department_id, i.category_key
           from equipment.defect d
           join equipment.item i on i.id = d.item_id
           where d.status = 'reported'"#,
    )
    .fetch_all(pool)
    .await?;
    for r in defects {
        let defect_id: Uuid = r.get("id");
        let item_id: Uuid = r.get("item_id");
        let inventory: String = r.get("inventory_number");
        let item_name: String = r.get("item_name");
        let description: String = r.get("description");
        let department_id: String = r.get("department_id");
        let category_key: String = r.get("category_key");
        let breathing = categories.get(&category_key).map(|(_, b)| *b).unwrap_or(false);
        let write = if breathing { BREATHING_WRITE } else { WRITE };
        let reported_at: chrono::DateTime<chrono::Utc> = r.get("reported_at");
        let due_on = reported_at.with_timezone(&chrono_tz::Europe::Berlin).format("%Y-%m-%d").to_string();
        let label = {
            let base = format!("{inventory} {item_name}");
            if description.is_empty() {
                base
            } else {
                format!("{base}: {description}")
            }
        };
        out.push(DeadlineInput {
            id: format!("defect:{defect_id}"),
            kind: "equipment-defect".into(),
            title: Text::new("Mangel bearbeiten", "Handle defect"),
            subject_type: "equipment.item".into(),
            subject_id: item_id.to_string(),
            subject_label: label,
            due_on,
            lead_days: 0,
            department_ids: vec![department_id],
            permissions: vec![write.into()],
            person_ids: None,
            group: None,
            health: false,
            person_id: None,
            to: Some(format!("/equipment/items/{item_id}?tab=defects")),
            held: false,
        });
    }

    Ok(out)
}

fn group_text(category_name: Option<&Value>, vehicle: Option<&String>) -> Text {
    let (de, en) = match category_name {
        Some(v) => localized(v),
        None => (String::new(), String::new()),
    };
    match vehicle {
        Some(v) => Text::new(format!("{de} · {v}"), format!("{} · {v}", if en.is_empty() { &de } else { &en })),
        None => Text::new(de.clone(), if en.is_empty() { de } else { en }),
    }
}

fn localized(value: &Value) -> (String, String) {
    match value {
        Value::Object(map) => (
            map.get("de").and_then(Value::as_str).unwrap_or("").to_string(),
            map.get("en").and_then(Value::as_str).unwrap_or("").to_string(),
        ),
        Value::String(s) => (s.clone(), s.clone()),
        _ => (String::new(), String::new()),
    }
}
