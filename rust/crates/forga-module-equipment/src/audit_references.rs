//! Nest equipment audit reference resolvers.

use std::collections::HashMap;

use forga_core::audit_references::register;
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

/// Registers equipment.item / equipment.defect.
pub fn register_audit_references() {
    register(
        "equipment.item",
        &["itemId"],
        None,
        true,
        |auth, user, ids| async move {
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            if uuids.is_empty() {
                return Ok(HashMap::new());
            }
            let read = user.permissions.contains_key("equipment.read");
            let rows = sqlx::query(
                r#"select id, inventory_number, name from equipment.item where id = any($1)"#,
            )
            .bind(&uuids)
            .fetch_all(&auth.db.pool)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    let id = r.get::<Uuid, _>("id").to_string();
                    let mut target = json!({
                        "label": format!("{} {}", r.get::<String, _>("inventory_number"), r.get::<String, _>("name"))
                    });
                    if read {
                        target["to"] = json!(format!("/equipment/items/{id}"));
                    }
                    (id, target)
                })
                .collect())
        },
    );

    register(
        "equipment.defect",
        &["defectId"],
        None,
        true,
        |auth, user, ids| async move {
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            if uuids.is_empty() {
                return Ok(HashMap::new());
            }
            let read = user.permissions.contains_key("equipment.read");
            let rows = sqlx::query(
                r#"select d.id, d.item_id, i.inventory_number, i.name
                   from equipment.defect d
                   join equipment.item i on i.id = d.item_id
                   where d.id = any($1)"#,
            )
            .bind(&uuids)
            .fetch_all(&auth.db.pool)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    let id = r.get::<Uuid, _>("id").to_string();
                    let item_id = r.get::<Uuid, _>("item_id").to_string();
                    let item = format!(
                        "{} {}",
                        r.get::<String, _>("inventory_number"),
                        r.get::<String, _>("name")
                    );
                    let mut target = json!({
                        "label": { "de": format!("Mangel an {item}"), "en": format!("Defect of {item}") }
                    });
                    if read {
                        target["to"] = json!(format!("/equipment/items/{item_id}?tab=defects"));
                    }
                    (id, target)
                })
                .collect())
        },
    );
}
