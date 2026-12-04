//! Nest promotions audit reference resolvers.

use std::collections::HashMap;

use forga_core::audit_references::register;
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

/// Registers `promotions.list` (action-scoped, wins over `core.list` for promotions.*).
pub fn register_audit_references() {
    register(
        "promotions.list",
        &["listId"],
        Some(&["promotions."]),
        true,
        |auth, user, ids| async move {
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            if uuids.is_empty() {
                return Ok(HashMap::new());
            }
            let read = user.permissions.contains_key("promotions.read");
            let rows = sqlx::query(
                r#"select id, title from promotions.promotion_list where id = any($1)"#,
            )
            .bind(&uuids)
            .fetch_all(&auth.db.pool)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    let id = r.get::<Uuid, _>("id").to_string();
                    let mut target = json!({ "label": r.get::<String, _>("title") });
                    if read {
                        target["to"] = json!(format!("/promotions/lists/{id}"));
                    }
                    (id, target)
                })
                .collect())
        },
    );
}
