//! Deadline provider for the weekly digest (Nest `ClothingData.deadlines`).

use forga_core::db::Db;
use forga_core::digest::{self, DeadlineInput, Text};
use serde_json::{json, Value};
use sqlx::Row;

use crate::{load_item_rows, to_item_dtos_from_pool};

const ISSUE: &str = "clothing.issue";

/// Registers clothing deadlines with the digest registry.
pub fn register_digest() {
    digest::register_deadline_provider("clothing", "clothing.items", |db, _as_of| async move {
        deadlines(db).await
    });
}

fn add_days(date: &str, days: i64) -> Option<String> {
    let d = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    Some((d + chrono::Duration::days(days)).format("%Y-%m-%d").to_string())
}

fn localized(name: &Value, fallback: &str) -> (String, String) {
    match name {
        Value::Object(map) => (
            map.get("de").and_then(Value::as_str).unwrap_or(fallback).to_string(),
            map.get("en").and_then(Value::as_str).unwrap_or(fallback).to_string(),
        ),
        Value::String(s) => (s.clone(), s.clone()),
        _ => (fallback.to_string(), fallback.to_string()),
    }
}

async fn deadlines(db: Db) -> anyhow::Result<Vec<DeadlineInput>> {
    let pool = &db.pool;
    let settings = sqlx::query_scalar::<_, Value>("select value from core.setting where section = 'clothing.settings'")
        .fetch_optional(pool)
        .await?
        .unwrap_or(json!({}));
    let laundry_reminder_days = settings.get("laundryReminderDays").and_then(Value::as_i64).unwrap_or(14);

    let article_names: std::collections::HashMap<String, Value> = sqlx::query("select key, name from clothing.article")
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|r| (r.get("key"), r.get("name")))
        .collect();

    let rows = load_item_rows(pool, false).await?;
    let items = to_item_dtos_from_pool(pool, rows).await.map_err(|e| anyhow::anyhow!("{}", e.body.code))?;

    let laundry_ids: Vec<String> = items
        .iter()
        .filter(|i| {
            i.get("blockedBy")
                .and_then(Value::as_array)
                .map(|a| a.iter().any(|v| v.as_str() == Some("laundry")))
                .unwrap_or(false)
        })
        .filter_map(|i| i.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();

    let mut last_laundry_return: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if laundry_reminder_days > 0 && !laundry_ids.is_empty() {
        let returns = sqlx::query(
            r#"select item_id, date from clothing.issue
               where item_id = any($1) and kind = 'return' and laundry = true and cancelled_at is null"#,
        )
        .bind(&laundry_ids)
        .fetch_all(pool)
        .await?;
        for r in returns {
            let item_id: Option<String> = r.get("item_id");
            let date: String = r.get("date");
            if let Some(id) = item_id {
                let entry = last_laundry_return.entry(id).or_insert(date.clone());
                if date.as_str() > entry.as_str() {
                    *entry = date;
                }
            }
        }
    }

    let mut out = Vec::new();
    for item in &items {
        let id = item.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        let article_key = item.get("articleKey").and_then(Value::as_str).unwrap_or("");
        let inventory = item.get("inventoryNumber").and_then(Value::as_str).unwrap_or("");
        let department_id = item.get("departmentId").and_then(Value::as_str).unwrap_or("").to_string();
        let status = item.get("status").and_then(Value::as_str).unwrap_or("");
        let (de, en) = localized(article_names.get(article_key).unwrap_or(&Value::Null), article_key);
        let label = format!("{inventory} {de}");
        let group = Text::new(de.clone(), if en.is_empty() { de } else { en });
        let blocked = item.get("blockedBy").and_then(Value::as_array).cloned().unwrap_or_default();

        if status == "issued"
            && blocked.iter().any(|v| v.as_str() == Some("inspection"))
            && item.get("lastInspectedOn").and_then(Value::as_str).is_some()
        {
            let due_on = item.get("lastInspectedOn").and_then(Value::as_str).unwrap().to_string();
            out.push(DeadlineInput {
                id: format!("defective:{id}"),
                kind: "clothing-defective".into(),
                title: Text::new("Stück zurückholen und reparieren lassen", "Fetch back the piece and have it repaired"),
                subject_type: "clothing.item".into(),
                subject_id: id.clone(),
                subject_label: label.clone(),
                due_on,
                lead_days: 0,
                department_ids: vec![department_id.clone()],
                permissions: vec![ISSUE.into()],
                person_ids: None,
                group: Some(group.clone()),
                health: false,
                person_id: None,
                to: Some(format!("/clothing/items/{id}")),
                held: false,
            });
        }

        if let Some(returned_on) = last_laundry_return.get(&id) {
            if let Some(due_on) = add_days(returned_on, laundry_reminder_days) {
                out.push(DeadlineInput {
                    id: format!("laundry:{id}"),
                    kind: "clothing-laundry".into(),
                    title: Text::new("Zur Wäsche: Wäsche erfassen", "To the laundry: record the washing"),
                    subject_type: "clothing.item".into(),
                    subject_id: id.clone(),
                    subject_label: label.clone(),
                    due_on,
                    lead_days: 0,
                    department_ids: vec![department_id.clone()],
                    permissions: vec![ISSUE.into()],
                    person_ids: None,
                    group: Some(group.clone()),
                    health: false,
                    person_id: None,
                    to: Some(format!("/clothing/items/{id}")),
                    held: false,
                });
            }
        }

        if let Some(due_on) = item.get("impregnationDueOn").and_then(Value::as_str) {
            out.push(DeadlineInput {
                id: format!("impregnation:{id}"),
                kind: "clothing-impregnation".into(),
                title: Text::new("Waschen und imprägnieren", "Wash and impregnate"),
                subject_type: "clothing.item".into(),
                subject_id: id.clone(),
                subject_label: label.clone(),
                due_on: due_on.to_string(),
                lead_days: 30,
                department_ids: vec![department_id.clone()],
                permissions: vec![ISSUE.into()],
                person_ids: None,
                group: Some(group.clone()),
                health: false,
                person_id: None,
                to: None,
                held: false,
            });
        }

        if let Some(due_on) = item.get("inspectionDueOn").and_then(Value::as_str) {
            out.push(DeadlineInput {
                id: format!("inspection:{id}"),
                kind: "clothing-inspection".into(),
                title: Text::new("Prüfung Schutzausrüstung", "Inspection of protective equipment"),
                subject_type: "clothing.item".into(),
                subject_id: id.clone(),
                subject_label: label,
                due_on: due_on.to_string(),
                lead_days: 30,
                department_ids: vec![department_id],
                permissions: vec![ISSUE.into()],
                person_ids: None,
                group: Some(group),
                health: false,
                person_id: None,
                to: None,
                held: false,
            });
        }
    }

    Ok(out)
}
