//! Event subscribers of the equipment module (Nest `ItemsService.onModuleInit`).

use std::collections::HashSet;

use anyhow::Context;
use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::events::{self, names, EventContext};
use forga_core::history::{self, HistoryActor};
use serde_json::{json, Map, Value};
use sqlx::Row;
use uuid::Uuid;

use forga_core::auth::AuthState;
use forga_core::notifications::{self, Notification};

use crate::resolve::{
    defect_text, inspections_from_keys, json_string_keys, load_catalog_conn, type_inspection_keys_conn,
    BREATHING_NOTIFY, ITEM, NOTIFY_DEFECTS,
};

const ITEM_ENTITY: &str = ITEM;

/// Registers the subscribers on the process-wide bus; call once at startup (repeated calls are ignored).
pub fn register_events() {
    events::subscribe(names::INCIDENTS_REPORT_RELEASED, "equipment.afterIncident", |ctx, payload| async move {
        after_incident(&ctx, &payload).await
    });
    events::subscribe(names::EQUIPMENT_DEFECT_REPORTED, "equipment.notifyDefect", |ctx, payload| async move {
        notify_defect(&ctx, &payload).await
    });
    events::subscribe(names::TRAINING_SESSION_CLOSED, "equipment.afterSession", |ctx, payload| async move {
        after_session(&ctx, &payload).await
    });
}

async fn notify_defect(ctx: &EventContext, event: &Value) -> anyhow::Result<()> {
    let defect_id = event.get("defectId").and_then(Value::as_str).unwrap_or("");
    let row = sqlx::query(
        r#"select d.description, d.finding_name, d.finding_result, d.reported_by,
                  i.id as item_id, i.name, i.inventory_number, i.department_id,
                  c.breathing_apparatus
           from equipment.defect d
           join equipment.item i on i.id = d.item_id
           left join equipment.category c on c.key = i.category_key
           where d.id = $1::uuid"#,
    )
    .bind(defect_id)
    .fetch_optional(ctx.pool())
    .await?;
    let Some(r) = row else { return Ok(()) };
    let breathing: bool = r.try_get("breathing_apparatus").unwrap_or(false);
    let permission = if breathing { BREATHING_NOTIFY } else { NOTIFY_DEFECTS };
    let dept: String = r.get("department_id");
    let name: String = r.get("name");
    let inv: String = r.get("inventory_number");
    let reported_by: String = r.get("reported_by");
    let description: String = r.get("description");
    let finding_name: Option<Value> = r.get("finding_name");
    let finding_result: Option<String> = r.get("finding_result");
    let item_id: Uuid = r.get("item_id");
    let path = format!("/equipment/items/{item_id}?tab=defects");
    let auth = AuthState {
        db: ctx.db.clone(),
        config: ctx.config.clone(),
    };
    let name_c = name.clone();
    let inv_c = inv.clone();
    let reported_c = reported_by.clone();
    let text_de = defect_text(
        &description,
        finding_name.as_ref(),
        finding_result.as_deref(),
        "de",
    );
    let text_en = defect_text(
        &description,
        finding_name.as_ref(),
        finding_result.as_deref(),
        "en",
    );
    notifications::notify(
        &auth,
        &Notification {
            permission,
            department_id: Some(dept.as_str()),
            action: "equipment.defect-notified",
            details: json!({ "defectId": defect_id, "itemId": item_id.to_string() }),
            path: Some(path.as_str()),
            compose: &move |language, display| {
                if language == forga_core::digest::Language::De {
                    (
                        format!("Neuer Mangel: {name_c} ({inv_c})"),
                        format!("Hallo {display},\n\n{reported_c} hat einen Mangel gemeldet:\n\n{name_c} ({inv_c})\n{text_de}"),
                    )
                } else {
                    (
                        format!("New defect: {name_c} ({inv_c})"),
                        format!("Hello {display},\n\n{reported_c} reported a defect:\n\n{name_c} ({inv_c})\n{text_en}"),
                    )
                }
            },
        },
    )
    .await;
    Ok(())
}

/// Keys of the inspection types a released report makes due for an item.
fn triggered_keys(inspections: &[Value], used: bool) -> Vec<String> {
    inspections
        .iter()
        .filter(|t| {
            let trigger = t.get("trigger").and_then(Value::as_str);
            trigger == Some("after-incident") || (trigger == Some("after-use") && used)
        })
        .filter_map(|t| t.get("key").and_then(Value::as_str).map(str::to_string))
        .collect()
}

/// Keys with trigger `after-use` (Nest `afterSession`).
fn after_use_keys(inspections: &[Value]) -> Vec<String> {
    inspections
        .iter()
        .filter(|t| t.get("trigger").and_then(Value::as_str) == Some("after-use"))
        .filter_map(|t| t.get("key").and_then(Value::as_str).map(str::to_string))
        .collect()
}

/// Closed training session: items marked "inspect after use" get their `after-use` inspections due (Nest `afterSession`).
pub async fn after_session(ctx: &EventContext, event: &Value) -> anyhow::Result<()> {
    let session_id = event.get("sessionId").and_then(Value::as_str).context("sessionId missing")?;
    let starts_at = DateTime::parse_from_rfc3339(event.get("startsAt").and_then(Value::as_str).context("startsAt missing")?)?
        .with_timezone(&Utc);
    let date = starts_at.with_timezone(&Berlin).format("%Y-%m-%d").to_string();
    let mut tx = ctx.pool().begin().await?;
    let ids: Vec<Uuid> = sqlx::query_scalar(
        r#"select u.item_id from equipment.usage u
           join equipment.item i on i.id = u.item_id
           where u.report_id = $1 and u.source = 'training' and u.inspect_after
             and i.status <> 'retired'"#,
    )
    .bind(session_id)
    .fetch_all(&mut *tx)
    .await?;
    if ids.is_empty() {
        return Ok(());
    }
    let catalog = load_catalog_conn(&mut tx).await.map_err(api_error)?;
    let type_keys = type_inspection_keys_conn(&mut tx).await.map_err(api_error)?;
    let rows = sqlx::query("select id, type_key, inspection_keys, triggered from equipment.item where id = any($1)")
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await?;
    let actor = HistoryActor::system();
    for row in rows {
        let id: Uuid = row.get("id");
        let own: Option<Value> = row.get("inspection_keys");
        let type_key: Option<String> = row.get("type_key");
        let keys = match &own {
            Some(v) if !v.is_null() => json_string_keys(v.clone()),
            _ => type_key.and_then(|k| type_keys.get(&k).cloned()).unwrap_or_default(),
        };
        let inspections = inspections_from_keys(&keys, &catalog, &Map::new());
        let trigger_keys = after_use_keys(&inspections);
        if trigger_keys.is_empty() {
            continue;
        }
        let mut triggered: Map<String, Value> = row.get::<Value, _>("triggered").as_object().cloned().unwrap_or_default();
        for key in trigger_keys {
            triggered.insert(key, Value::String(date.clone()));
        }
        let before = history::load_fields(&mut tx, ITEM_ENTITY, id, &[], &[]).await.map_err(api_error)?.unwrap_or_default();
        sqlx::query("update equipment.item set triggered = $2 where id = $1")
            .bind(id)
            .bind(Value::Object(triggered))
            .execute(&mut *tx)
            .await?;
        if history::record_updated(&mut tx, &actor, ITEM_ENTITY, id, None, &before, &[]).await.map_err(api_error)? {
            history::bump_version(&mut tx, ITEM_ENTITY, id).await.map_err(api_error)?;
        }
    }
    tx.commit().await?;
    Ok(())
}

pub async fn after_incident(ctx: &EventContext, event: &Value) -> anyhow::Result<()> {
    let report_id = event.get("reportId").and_then(Value::as_str).context("reportId missing")?;
    let alarmed_at = DateTime::parse_from_rfc3339(event.get("alarmedAt").and_then(Value::as_str).context("alarmedAt missing")?)?
        .with_timezone(&Utc);
    let date = alarmed_at.with_timezone(&Berlin).format("%Y-%m-%d").to_string();
    let vehicle_ids: Vec<String> = event
        .get("vehicleIds")
        .and_then(Value::as_array)
        .map(|v| v.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let mut tx = ctx.pool().begin().await?;
    let used: HashSet<Uuid> = sqlx::query_scalar(
        "select item_id from equipment.usage where report_id = $1 and source = 'incidents' and inspect_after",
    )
    .bind(report_id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    let on_vehicles: Vec<Uuid> = if vehicle_ids.is_empty() {
        vec![]
    } else {
        sqlx::query_scalar("select id from equipment.item where vehicle_id = any($1) and status <> 'retired'")
            .bind(&vehicle_ids)
            .fetch_all(&mut *tx)
            .await?
    };
    let mut ids: Vec<Uuid> = used.iter().copied().collect();
    ids.extend(on_vehicles);
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return Ok(());
    }
    let catalog = load_catalog_conn(&mut tx).await.map_err(api_error)?;
    let type_keys = type_inspection_keys_conn(&mut tx).await.map_err(api_error)?;
    let rows = sqlx::query("select id, type_key, inspection_keys, triggered from equipment.item where id = any($1)")
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await?;
    let actor = HistoryActor::system();
    for row in rows {
        let id: Uuid = row.get("id");
        let own: Option<Value> = row.get("inspection_keys");
        let type_key: Option<String> = row.get("type_key");
        let keys = match &own {
            Some(v) if !v.is_null() => json_string_keys(v.clone()),
            _ => type_key.and_then(|k| type_keys.get(&k).cloned()).unwrap_or_default(),
        };
        let inspections = inspections_from_keys(&keys, &catalog, &Map::new());
        let trigger_keys = triggered_keys(&inspections, used.contains(&id));
        if trigger_keys.is_empty() {
            continue;
        }
        let mut triggered: Map<String, Value> = row.get::<Value, _>("triggered").as_object().cloned().unwrap_or_default();
        for key in trigger_keys {
            triggered.insert(key, Value::String(date.clone()));
        }
        let before = history::load_fields(&mut tx, ITEM_ENTITY, id, &[], &[]).await.map_err(api_error)?.unwrap_or_default();
        sqlx::query("update equipment.item set triggered = $2 where id = $1")
            .bind(id)
            .bind(Value::Object(triggered))
            .execute(&mut *tx)
            .await?;
        if history::record_updated(&mut tx, &actor, ITEM_ENTITY, id, None, &before, &[]).await.map_err(api_error)? {
            history::bump_version(&mut tx, ITEM_ENTITY, id).await.map_err(api_error)?;
        }
    }
    tx.commit().await?;
    Ok(())
}

fn api_error(error: forga_core::error::ForgaError) -> anyhow::Error {
    anyhow::anyhow!("{}", error.body.code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn after_use_counts_only_for_used_items() {
        let types = vec![
            json!({ "key": "visual", "trigger": "after-incident" }),
            json!({ "key": "cleaning", "trigger": "after-use" }),
            json!({ "key": "yearly", "trigger": "interval" }),
        ];
        assert_eq!(triggered_keys(&types, false), ["visual"]);
        assert_eq!(triggered_keys(&types, true), ["visual", "cleaning"]);
        assert!(triggered_keys(&[], true).is_empty());
        assert_eq!(after_use_keys(&types), ["cleaning"]);
    }
}
