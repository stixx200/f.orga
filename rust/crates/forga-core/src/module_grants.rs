//! Nest `ModuleStateService.onApplicationBootstrap`: once per module permission from role templates,
//! track progress in `core.module.granted_templates` so upgrades add new rights without restoring ones
//! an administrator removed (`dokumentation/technik/architektur.md`).

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::ApiResult;
use crate::history::{self, HistoryActor};
use crate::modules_api::installed_ids;

const ROLE: &str = "core.role";

#[derive(Debug, Clone, Deserialize)]
struct TemplateGrant {
    key: String,
    #[serde(default)]
    permissions: Vec<String>,
    #[serde(default, rename = "permissionsAllDepartments")]
    permissions_all_departments: Vec<String>,
}

fn module_grants() -> &'static BTreeMap<String, Vec<TemplateGrant>> {
    static GRANTS: OnceLock<BTreeMap<String, Vec<TemplateGrant>>> = OnceLock::new();
    GRANTS.get_or_init(|| {
        serde_json::from_str(include_str!("module_role_grants.json")).unwrap_or_default()
    })
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn merge_unique(existing: &[String], added: &[String]) -> Vec<String> {
    let mut out = existing.to_vec();
    for p in added {
        if !out.iter().any(|e| e == p) {
            out.push(p.clone());
        }
    }
    out
}

/// Nest `ModuleStateService.onApplicationBootstrap`.
///
/// Returns how many role rows received at least one new permission.
pub async fn propagate_granted_templates(pool: &PgPool) -> ApiResult<u64> {
    let grants = module_grants();
    let actor = HistoryActor::system();
    let mut roles_updated: u64 = 0;

    for module_id in installed_ids() {
        let templates = grants.get(module_id).map(Vec::as_slice).unwrap_or(&[]);
        let row = sqlx::query(r#"select granted_templates from core.module where id = $1"#)
            .bind(module_id)
            .fetch_optional(pool)
            .await?;

        let (existing_granted, had_row) = match &row {
            Some(r) => (r.try_get::<Option<Value>, _>("granted_templates").ok().flatten(), true),
            None => (None, false),
        };
        // Nest: existing row without `grantedTemplates` only records the baseline (no role changes).
        let baseline = had_row && existing_granted.is_none();
        let mut granted: BTreeMap<String, Value> = existing_granted
            .as_ref()
            .and_then(Value::as_object)
            .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();

        for template in templates {
            let before = granted.get(&template.key).cloned().unwrap_or_else(|| {
                json!({ "permissions": [], "permissionsAllDepartments": [] })
            });
            let before_perms = string_list(before.get("permissions"));
            let before_all = string_list(before.get("permissionsAllDepartments"));
            let added: Vec<String> = template
                .permissions
                .iter()
                .filter(|p| !before_perms.iter().any(|e| e == *p))
                .cloned()
                .collect();
            let added_all: Vec<String> = template
                .permissions_all_departments
                .iter()
                .filter(|p| !before_all.iter().any(|e| e == *p))
                .cloned()
                .collect();
            if added.is_empty() && added_all.is_empty() {
                continue;
            }
            if !baseline {
                let role_ids: Vec<Uuid> = sqlx::query_scalar(
                    r#"select id from core.role where template_key = $1"#,
                )
                .bind(&template.key)
                .fetch_all(pool)
                .await?;
                for id in role_ids {
                    let mut tx = pool.begin().await?;
                    let before_fields = history::load_fields(&mut *tx, ROLE, id, &[], &[])
                        .await?
                        .unwrap_or_default();
                    let live = sqlx::query(
                        r#"select permissions, permissions_all_departments from core.role where id = $1 for update"#,
                    )
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?;
                    let live_perms = string_list(Some(&live.get::<Value, _>("permissions")));
                    let live_all = string_list(Some(&live.get::<Value, _>("permissions_all_departments")));
                    let new_perms = merge_unique(&live_perms, &added);
                    let new_all = merge_unique(&live_all, &added_all);
                    if new_perms == live_perms && new_all == live_all {
                        tx.commit().await?;
                        continue;
                    }
                    sqlx::query(
                        r#"update core.role
                           set permissions = $2, permissions_all_departments = $3, version = version + 1
                           where id = $1"#,
                    )
                    .bind(id)
                    .bind(json!(&new_perms))
                    .bind(json!(&new_all))
                    .execute(&mut *tx)
                    .await?;
                    history::record_updated(&mut *tx, &actor, ROLE, id, None, &before_fields, &[]).await?;
                    tx.commit().await?;
                    roles_updated += 1;
                }
            }
            granted.insert(
                template.key.clone(),
                json!({
                    "permissions": merge_unique(&before_perms, &added),
                    "permissionsAllDepartments": merge_unique(&before_all, &added_all),
                }),
            );
        }

        let granted_json = Value::Object(granted.into_iter().collect());
        if had_row {
            sqlx::query(
                r#"update core.module set granted_templates = $2, updated_at = now() where id = $1"#,
            )
            .bind(module_id)
            .bind(&granted_json)
            .execute(pool)
            .await?;
        } else {
            sqlx::query(
                r#"insert into core.module (id, active, granted_templates, updated_at)
                   values ($1, $3, $2, now())
                   on conflict (id) do update
                   set granted_templates = excluded.granted_templates, updated_at = excluded.updated_at"#,
            )
            .bind(module_id)
            .bind(&granted_json)
            .bind(crate::modules_api::default_active(module_id))
            .execute(pool)
            .await?;
        }
    }

    Ok(roles_updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_grants_include_clothing_self_and_privacy_consents() {
        let grants = module_grants();
        let clothing = grants.get("clothing").expect("clothing");
        let commander = clothing.iter().find(|t| t.key == "commander").expect("commander");
        assert!(commander.permissions.iter().any(|p| p == "clothing.self"));
        assert!(commander.permissions.iter().any(|p| p == "clothing.read"));
        let privacy = grants.get("privacy").expect("privacy");
        let commander = privacy.iter().find(|t| t.key == "commander").expect("commander");
        assert_eq!(commander.permissions, vec!["privacy.consents".to_string()]);
    }

    #[test]
    fn leaves_recording_evidence_and_its_deadlines_out_of_the_respiratory_commander_template() {
        let respiratory = module_grants().get("respiratory-protection").expect("respiratory-protection");
        let commander: Vec<&str> = respiratory
            .iter()
            .filter(|t| t.key == "commander")
            .flat_map(|t| t.permissions.iter().map(String::as_str))
            .collect();
        assert_eq!(commander, vec!["respiratory-protection.read"]);
    }

    #[test]
    fn merge_unique_keeps_order_and_skips_duplicates() {
        let merged = merge_unique(
            &[String::from("a"), String::from("b")],
            &[String::from("b"), String::from("c")],
        );
        assert_eq!(merged, vec![String::from("a"), String::from("b"), String::from("c")]);
    }
}
