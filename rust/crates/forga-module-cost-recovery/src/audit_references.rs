//! Nest cost-recovery audit reference resolvers.

use std::collections::HashMap;

use forga_core::audit_references::register;
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

/// Registers `cost-recovery.notice`.
pub fn register_audit_references() {
    register(
        "cost-recovery.notice",
        &["noticeId"],
        None,
        true,
        |auth, user, ids| async move {
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            if uuids.is_empty() {
                return Ok(HashMap::new());
            }
            let read = user.permissions.contains_key("cost-recovery.read");
            let rows = sqlx::query(
                r#"select id, number from cost_recovery.notice where id = any($1)"#,
            )
            .bind(&uuids)
            .fetch_all(&auth.db.pool)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    let id = r.get::<Uuid, _>("id").to_string();
                    let mut target = json!({ "label": r.get::<String, _>("number") });
                    if read {
                        target["to"] = json!(format!("/cost-recovery/notices/{id}"));
                    }
                    (id, target)
                })
                .collect())
        },
    );
}
