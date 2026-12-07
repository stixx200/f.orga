//! Nest privacy audit reference resolvers (`privacy.breach`, `privacy.request`).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use forga_core::audit_references::register;
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

use crate::write::PRIVACY_MANAGE;

/// Registers privacy.breach / privacy.request: the label names no content (a title may describe what happened).
pub fn register_audit_references() {
    register("privacy.breach", &["breachId"], None, true, |auth, user, ids| async move {
        let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
        if uuids.is_empty() {
            return Ok(HashMap::new());
        }
        let manage = user.permissions.contains_key(PRIVACY_MANAGE);
        let rows = sqlx::query("select id, discovered_at from privacy.breach where id = any($1)")
            .bind(&uuids)
            .fetch_all(&auth.db.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let id = r.get::<Uuid, _>("id").to_string();
                let at: DateTime<Utc> = r.get("discovered_at");
                let mut target = json!({
                    "label": {
                        "de": format!("Datenpanne vom {}", crate::breach_tools::berlin_date_time(at, "de")),
                        "en": format!("Data breach of {}", crate::breach_tools::berlin_date_time(at, "en")),
                    }
                });
                if manage {
                    target["to"] = json!(format!("/privacy/breaches/{id}"));
                }
                (id, target)
            })
            .collect())
    });
    register("privacy.request", &["requestId"], None, true, |auth, user, ids| async move {
        let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
        if uuids.is_empty() {
            return Ok(HashMap::new());
        }
        let manage = user.permissions.contains_key(PRIVACY_MANAGE);
        let rows = sqlx::query("select id, kind, received_on from privacy.request where id = any($1)")
            .bind(&uuids)
            .fetch_all(&auth.db.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let id = r.get::<Uuid, _>("id").to_string();
                let kind: String = r.get("kind");
                let received: String = r.get("received_on");
                let (de, en) = crate::requests::kind_label(&kind);
                let mut target = json!({
                    "label": {
                        "de": format!("{de} vom {}", crate::requests::format_day(&received, "de")),
                        "en": format!("{en} of {}", crate::requests::format_day(&received, "en")),
                    }
                });
                if manage {
                    target["to"] = json!(format!("/privacy/requests/{id}"));
                }
                (id, target)
            })
            .collect())
    });
}
