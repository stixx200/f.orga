//! Nest mp-feuer audit reference resolvers.

use std::collections::HashMap;

use forga_core::audit_references::register;
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

/// Registers `mp-feuer.run`.
pub fn register_audit_references() {
    register(
        "mp-feuer.run",
        &["runId"],
        Some(&["mp-feuer.", "imports.applied"]),
        true,
        |auth, user, ids| async move {
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            if uuids.is_empty() {
                return Ok(HashMap::new());
            }
            let read = user.permissions.contains_key("mp-feuer.read");
            let rows = sqlx::query(r#"select id, created_at from mp_feuer.run where id = any($1)"#)
                .bind(&uuids)
                .fetch_all(&auth.db.pool)
                .await?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    let id = r.get::<Uuid, _>("id").to_string();
                    let created: chrono::DateTime<chrono::Utc> = r.get("created_at");
                    let de = created
                        .with_timezone(&chrono_tz::Europe::Berlin)
                        .format("%d.%m.%Y, %H:%M")
                        .to_string();
                    let en = created
                        .with_timezone(&chrono_tz::Europe::Berlin)
                        .format("%d/%m/%Y, %H:%M")
                        .to_string();
                    let mut target = json!({
                        "label": {
                            "de": format!("Übertragung vom {de}"),
                            "en": format!("Transfer of {en}")
                        }
                    });
                    if read {
                        target["to"] = json!(format!("/mp-feuer/runs/{id}"));
                    }
                    (id, target)
                })
                .collect())
        },
    );
}
