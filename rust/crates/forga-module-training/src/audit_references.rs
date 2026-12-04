//! Nest training audit reference resolvers.

use std::collections::HashMap;

use forga_core::audit_references::register;
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

/// Registers `training.session`.
pub fn register_audit_references() {
    register(
        "training.session",
        &["sessionId"],
        None,
        true,
        |auth, user, ids| async move {
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            if uuids.is_empty() {
                return Ok(HashMap::new());
            }
            let read = user.permissions.contains_key("training.read");
            let rows = sqlx::query(
                r#"select id, title, starts_at from training.session where id = any($1)"#,
            )
            .bind(&uuids)
            .fetch_all(&auth.db.pool)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    let id = r.get::<Uuid, _>("id").to_string();
                    let title: String = r.get("title");
                    let starts: chrono::DateTime<chrono::Utc> = r.get("starts_at");
                    let day_de = starts
                        .with_timezone(&chrono_tz::Europe::Berlin)
                        .format("%d.%m.%Y")
                        .to_string();
                    let day_en = starts
                        .with_timezone(&chrono_tz::Europe::Berlin)
                        .format("%d/%m/%Y")
                        .to_string();
                    let mut target = json!({
                        "label": { "de": format!("{title} ({day_de})"), "en": format!("{title} ({day_en})") }
                    });
                    if read {
                        target["to"] = json!(format!("/training/sessions/{id}"));
                    }
                    (id, target)
                })
                .collect())
        },
    );
}
