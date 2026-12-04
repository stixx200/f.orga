//! Nest info-terminal audit reference resolvers.

use std::collections::HashMap;

use forga_core::audit_references::register;
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

/// Registers `info-terminal.terminal`.
pub fn register_audit_references() {
    register(
        "info-terminal.terminal",
        &["terminalId"],
        None,
        true,
        |auth, user, ids| async move {
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            if uuids.is_empty() {
                return Ok(HashMap::new());
            }
            let to = user
                .permissions
                .contains_key("info-terminal.read")
                .then_some("/info-terminal/terminals");
            let rows = sqlx::query(
                r#"select id, name from info_terminal.terminal where id = any($1)"#,
            )
            .bind(&uuids)
            .fetch_all(&auth.db.pool)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    let id = r.get::<Uuid, _>("id").to_string();
                    let mut target = json!({ "label": r.get::<String, _>("name") });
                    if let Some(to) = to {
                        target["to"] = json!(to);
                    }
                    (id, target)
                })
                .collect())
        },
    );
}
