//! Nest backup audit reference resolvers.

use std::collections::HashMap;

use forga_core::audit_references::register;
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

/// Registers `backup.run`.
pub fn register_audit_references() {
    register(
        "backup.run",
        &["backupId"],
        None,
        true,
        |auth, user, ids| async move {
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            if uuids.is_empty() {
                return Ok(HashMap::new());
            }
            let to = user
                .permissions
                .contains_key("backup.manage")
                .then_some("/backup/backups");
            let rows = sqlx::query(
                r#"select id, file_name, started_at from backup.run where id = any($1)"#,
            )
            .bind(&uuids)
            .fetch_all(&auth.db.pool)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    let id = r.get::<Uuid, _>("id").to_string();
                    let file: Option<String> = r.get("file_name");
                    let started: chrono::DateTime<chrono::Utc> = r.get("started_at");
                    let label = file.unwrap_or_else(|| {
                        started.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                    });
                    let mut target = json!({ "label": label });
                    if let Some(to) = to {
                        target["to"] = json!(to);
                    }
                    (id, target)
                })
                .collect())
        },
    );
}
