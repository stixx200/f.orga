//! Nest incidents audit reference resolvers.

use std::collections::HashMap;

use forga_core::audit_references::register;
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

fn can(user: &forga_core::auth::AuthedUser, permission: &str) -> bool {
    user.permissions.contains_key(permission)
}

/// Registers incidents kinds.
pub fn register_audit_references() {
    register(
        "incidents.report",
        &["reportId"],
        None,
        true,
        |auth, user, ids| async move {
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            if uuids.is_empty() {
                return Ok(HashMap::new());
            }
            let read = can(&user, "incidents.reports.read");
            let rows = sqlx::query(
                r#"select r.id, r.number, r.department_id, r.unit, d.name as department_name
                   from incidents.report r
                   left join masterdata.department d on d.id::text = r.department_id
                   where r.id = any($1)"#,
            )
            .bind(&uuids)
            .fetch_all(&auth.db.pool)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    let id = r.get::<Uuid, _>("id").to_string();
                    let number: String = r.get("number");
                    let owner = r
                        .get::<Option<String>, _>("department_name")
                        .or_else(|| r.get::<Option<String>, _>("unit"));
                    let label = match owner {
                        Some(o) => format!("{number} · {o}"),
                        None => number,
                    };
                    let mut target = json!({ "label": label });
                    if read {
                        target["to"] = json!(format!("/incidents/reports/{id}"));
                    }
                    (id, target)
                })
                .collect())
        },
    );

    register(
        "incidents.incident",
        &["incidentId"],
        None,
        true,
        |auth, user, ids| async move {
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            if uuids.is_empty() {
                return Ok(HashMap::new());
            }
            let read = can(&user, "incidents.reports.read");
            let rows = sqlx::query(
                r#"select id, dispatch_number from incidents.incident where id = any($1)"#,
            )
            .bind(&uuids)
            .fetch_all(&auth.db.pool)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    let id = r.get::<Uuid, _>("id").to_string();
                    let mut target = json!({ "label": r.get::<String, _>("dispatch_number") });
                    if read {
                        target["to"] = json!(format!("/incidents/incidents/{id}"));
                    }
                    (id, target)
                })
                .collect())
        },
    );
}
