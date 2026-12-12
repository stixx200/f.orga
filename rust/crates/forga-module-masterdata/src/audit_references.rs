//! Nest masterdata audit reference resolvers.

use std::collections::HashMap;

use forga_core::audit_references::register;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

fn can(user: &forga_core::auth::AuthedUser, permission: &str) -> bool {
    user.permissions.contains_key(permission)
}

/// Registers masterdata kinds with the audit reference registry.
pub fn register_audit_references() {
    register(
        "masterdata.person",
        &["personId", "previousPersonId"],
        None,
        true,
        |auth, user, ids| async move {
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            if uuids.is_empty() {
                return Ok(HashMap::new());
            }
            let read = can(&user, "masterdata.persons.read");
            let rows = sqlx::query(
                r#"select id, first_name, last_name, anonymized_at from masterdata.person where id = any($1)"#,
            )
            .bind(&uuids)
            .fetch_all(&auth.db.pool)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    let id = r.get::<Uuid, _>("id").to_string();
                    let anonymized: Option<chrono::DateTime<chrono::Utc>> = r.get("anonymized_at");
                    let target = if anonymized.is_some() {
                        json!({ "label": null, "anonymized": true })
                    } else {
                        let mut t = json!({
                            "label": format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                        });
                        if read {
                            t["to"] = json!(format!("/masterdata/persons/{id}"));
                        }
                        t
                    };
                    (id, target)
                })
                .collect())
        },
    );

    register(
        "masterdata.department",
        &["departmentId", "departmentIds", "departmentsBefore", "departmentsAfter"],
        None,
        true,
        |auth, user, ids| async move {
            resolve_named(
                &auth,
                &ids,
                r#"select id, name from masterdata.department where id = any($1)"#,
                can(&user, "masterdata.organization.manage").then_some("/masterdata/organization"),
            )
            .await
        },
    );

    register(
        "masterdata.parent-department",
        &["from", "to"],
        Some(&["masterdata.department-moved"]),
        true,
        |auth, user, ids| async move {
            resolve_named(
                &auth,
                &ids,
                r#"select id, name from masterdata.department where id = any($1)"#,
                can(&user, "masterdata.organization.manage").then_some("/masterdata/organization"),
            )
            .await
        },
    );

    register(
        "masterdata.station",
        &["stationId"],
        None,
        true,
        |auth, user, ids| async move {
            resolve_named(
                &auth,
                &ids,
                r#"select id, name from masterdata.station where id = any($1)"#,
                can(&user, "masterdata.organization.manage").then_some("/masterdata/organization"),
            )
            .await
        },
    );

    register(
        "masterdata.vehicle",
        &["vehicleId"],
        None,
        true,
        |auth, user, ids| async move {
            let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
            if uuids.is_empty() {
                return Ok(HashMap::new());
            }
            let to = can(&user, "masterdata.organization.manage").then_some("/masterdata/vehicles");
            let rows = sqlx::query(
                r#"select id, designation, radio_call_sign from masterdata.vehicle where id = any($1)"#,
            )
            .bind(&uuids)
            .fetch_all(&auth.db.pool)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    let id = r.get::<Uuid, _>("id").to_string();
                    let designation: String = r.get("designation");
                    let call: Option<String> = r.get("radio_call_sign");
                    let label = match call {
                        Some(c) if !c.is_empty() => format!("{designation} ({c})"),
                        _ => designation,
                    };
                    let mut target = json!({ "label": label });
                    if let Some(to) = to {
                        target["to"] = json!(to);
                    }
                    (id, target)
                })
                .collect())
        },
    );

    register(
        "masterdata.license-token",
        &["tokenId", "replaced"],
        Some(&[
            "masterdata.license-token-registered",
            "masterdata.license-token-revoked",
        ]),
        true,
        |auth, _user, ids| async move {
            resolve_suffix(&auth, &ids, "masterdata.driver_license_token").await
        },
    );

    register(
        "masterdata.person-token",
        &["tokenId", "replaced"],
        Some(&[
            "masterdata.person-token-registered",
            "masterdata.person-token-revoked",
        ]),
        true,
        |auth, _user, ids| async move {
            resolve_suffix(&auth, &ids, "masterdata.person_device_token").await
        },
    );
}

async fn resolve_named(
    auth: &forga_core::auth::AuthState,
    ids: &[String],
    sql: &'static str,
    to: Option<&str>,
) -> forga_core::error::ApiResult<HashMap<String, Value>> {
    let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
    if uuids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(sql).bind(&uuids).fetch_all(&auth.db.pool).await?;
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
}

async fn resolve_suffix(
    auth: &forga_core::auth::AuthState,
    ids: &[String],
    table: &str,
) -> forga_core::error::ApiResult<HashMap<String, Value>> {
    let uuids: Vec<Uuid> = ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
    if uuids.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = format!("select id, suffix from {table} where id = any($1)");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(&uuids).fetch_all(&auth.db.pool).await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            (
                r.get::<Uuid, _>("id").to_string(),
                json!({ "label": format!("…{}", r.get::<String, _>("suffix")) }),
            )
        })
        .collect())
}
