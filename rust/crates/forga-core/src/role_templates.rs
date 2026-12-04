//! Standard roles of core and modules (Nest `RoleTemplates` / `CORE_ROLE_TEMPLATES`).

use std::sync::OnceLock;

use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::ApiResult;
use crate::history::{self, HistoryActor};

#[derive(Debug, Clone, Deserialize)]
pub struct RoleTemplate {
    pub key: String,
    pub name: Value,
    #[serde(default)]
    pub description: Option<Value>,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default, rename = "permissionsAllDepartments")]
    pub permissions_all_departments: Vec<String>,
}

fn templates() -> &'static [RoleTemplate] {
    static TEMPLATES: OnceLock<Vec<RoleTemplate>> = OnceLock::new();
    TEMPLATES
        .get_or_init(|| serde_json::from_str(include_str!("role_templates.json")).unwrap_or_default())
        .as_slice()
}

pub fn all() -> &'static [RoleTemplate] {
    templates()
}

pub fn as_json() -> Value {
    Value::Array(
        templates()
            .iter()
            .map(|t| {
                json!({
                    "key": t.key,
                    "name": t.name,
                    "description": t.description.clone().unwrap_or_else(|| json!({"de":"","en":""})),
                    "permissions": t.permissions,
                    "permissionsAllDepartments": t.permissions_all_departments,
                })
            })
            .collect(),
    )
}

/// Lower-cased names in every language (Nest `roleNames`).
pub fn role_names(name: &Value) -> Vec<String> {
    ["de", "en"]
        .iter()
        .filter_map(|lang| name.get(lang).and_then(Value::as_str))
        .map(|s| s.trim().to_lowercase())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect()
}

/// Nest `RoleTemplates.createMissing` (historized `core.role` like `HistorySubscriber`).
pub async fn create_missing(pool: &PgPool, actor: &HistoryActor) -> ApiResult<(Vec<String>, Vec<String>)> {
    let existing = sqlx::query(r#"select template_key, name from core.role"#)
        .fetch_all(pool)
        .await?;
    let mut keys: std::collections::HashSet<String> = existing
        .iter()
        .filter_map(|r| r.get::<Option<String>, _>("template_key"))
        .collect();
    let mut names: std::collections::HashSet<String> = existing
        .iter()
        .flat_map(|r| role_names(&r.get::<Value, _>("name")))
        .collect();
    let mut created = Vec::new();
    let mut skipped = Vec::new();
    for template in templates() {
        if keys.contains(&template.key) {
            continue;
        }
        let wanted = role_names(&template.name);
        if wanted.iter().any(|n| names.contains(n)) {
            skipped.push(template.key.clone());
            continue;
        }
        for n in &wanted {
            names.insert(n.clone());
        }
        keys.insert(template.key.clone());
        let description = template
            .description
            .clone()
            .unwrap_or_else(|| json!({"de":"","en":""}));
        let id = Uuid::now_v7();
        let mut tx = pool.begin().await?;
        sqlx::query(
            r#"insert into core.role
               (id, name, template_key, description, permissions, permissions_all_departments, version)
               values ($1, $2, $3, $4, $5, $6, 1)"#,
        )
        .bind(id)
        .bind(&template.name)
        .bind(&template.key)
        .bind(description)
        .bind(json!(template.permissions))
        .bind(json!(template.permissions_all_departments))
        .execute(&mut *tx)
        .await?;
        history::record_created(&mut *tx, actor, "core.role", id, None, &[]).await?;
        tx.commit().await?;
        created.push(template.key.clone());
    }
    Ok((created, skipped))
}
