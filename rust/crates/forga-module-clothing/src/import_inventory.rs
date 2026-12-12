//! Clothing store import (`clothing.inventory`) – Nest `ClothingInventoryImport.run`.
//!
//! One row per piece of clothing. The article name is matched to an article (mapping, usual aliases, key or name),
//! the department by name or short name (or mapping). A holder and a date issue the piece. Existing inventory numbers
//! stay unchanged.
//!
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::http::StatusCode;
use chrono::Utc;
use forga_core::access::can_in;
use forga_core::history::{self, HistoryActor};
use forga_core::import_normalize::{normalize_heading, parse_date};
use forga_core::import_run::{
    ImportProfileRunner, ImportRow, ImportRunError, ImportRunFuture, ImportRunInput, ImportRunResult,
    SharedRunner, ValueMappings,
};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

const ITEM: &str = "clothing.item";

pub fn runner() -> SharedRunner {
    Arc::new(InventoryRunner)
}

struct InventoryRunner;

impl ImportProfileRunner for InventoryRunner {
    fn run<'a>(
        &'a self,
        pool: &'a PgPool,
        rows: Vec<ImportRow>,
        input: ImportRunInput,
    ) -> ImportRunFuture<'a> {
        Box::pin(async move { run_inventory(pool, rows, input).await })
    }
}

fn internal<E: std::fmt::Debug>(error: E) -> ImportRunError {
    tracing::error!(?error, "import step failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal")
}

const KIND_ARTICLE: &str = "clothing-article";
const KIND_DEPARTMENT: &str = "department";
const MANAGE: &str = "clothing.manage";

/// Usual names from MP-Feuer for the articles of the clothing template (first match wins, text is lowercase).
fn article_alias(text: &str) -> Option<&'static str> {
    let breathing_trousers = text
        .find("atemschutz")
        .is_some_and(|i| text[i + "atemschutz".len()..].contains("hose"))
        || text.contains("ueberhose")
        || text.contains("überhose");
    if breathing_trousers {
        Some("breathing-apparatus-trousers")
    } else if text.contains("jacke") {
        Some("jacket")
    } else if text.contains("hose") {
        Some("trousers")
    } else if text.contains("stiefel") {
        Some("boots")
    } else if text.contains("helm") {
        Some("helmet")
    } else if text.contains("haube") || text.contains("flammschutz") {
        Some("hood")
    } else if text.contains("handschuh") {
        Some("gloves")
    } else if text.contains("mütze") || text.contains("muetze") {
        Some("cap")
    } else if text.contains("tshirt") || text.contains("t-shirt") {
        Some("t-shirt")
    } else {
        None
    }
}

/// Words of a name, lowercase and sorted, so "Mustermann Max" equals "Max, Mustermann".
fn name_key(text: &str) -> String {
    let lower = text.to_lowercase();
    let mut words: Vec<&str> = lower
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| !w.is_empty())
        .collect();
    words.sort_unstable();
    words.join(" ")
}

struct Article {
    key: String,
    name_de: String,
    name_en: String,
    kind: String,
    sizes: Vec<String>,
}

struct Department {
    id: String,
    name: String,
    short_name: String,
}

struct Person {
    id: String,
    key: String,
}

fn find_article<'a>(articles: &'a [Article], name: &str, mappings: &mut ValueMappings) -> Option<&'a Article> {
    if !name.is_empty() {
        if let Some(key) = mappings.mapped(KIND_ARTICLE, name) {
            if let Some(a) = articles.iter().find(|a| a.key == key) {
                return Some(a);
            }
        }
    }
    let lower = name.to_lowercase();
    let wanted = normalize_heading(article_alias(&lower).unwrap_or(name));
    if let Some(a) = articles.iter().find(|a| {
        [&a.key, &a.name_de, &a.name_en]
            .iter()
            .any(|n| normalize_heading(n) == wanted)
    }) {
        return Some(a);
    }
    if !name.is_empty() {
        mappings.unmatch(KIND_ARTICLE, name);
    }
    None
}

fn find_department<'a>(
    departments: &'a [Department],
    name: &str,
    mappings: &mut ValueMappings,
) -> Option<&'a Department> {
    let text = name.trim().to_lowercase();
    let stripped = strip_department_prefix(&text);
    if let Some(d) = departments.iter().find(|d| {
        [&d.name, &d.short_name]
            .iter()
            .any(|n| n.to_lowercase() == text || n.to_lowercase() == stripped)
    }) {
        return Some(d);
    }
    if let Some(id) = mappings.mapped(KIND_DEPARTMENT, name) {
        if let Some(d) = departments.iter().find(|d| d.id == id) {
            return Some(d);
        }
    }
    mappings.unmatch(KIND_DEPARTMENT, name);
    None
}

/// `^(abteilung|abt\.?)\s*` removed.
fn strip_department_prefix(text: &str) -> String {
    let rest = if let Some(r) = text.strip_prefix("abteilung") {
        r
    } else if let Some(r) = text.strip_prefix("abt") {
        r.strip_prefix('.').unwrap_or(r)
    } else {
        text
    };
    rest.trim_start().to_string()
}

async fn run_inventory(
    pool: &PgPool,
    rows: Vec<ImportRow>,
    input: ImportRunInput,
) -> Result<ImportRunResult, ImportRunError> {
    let articles: Vec<Article> = sqlx::query(r#"select key, name, kind, sizes from clothing.article"#)
        .fetch_all(pool)
        .await
        .map_err(internal)?
        .into_iter()
        .map(|r| {
            let name: Value = r.get("name");
            let sizes: Value = r.get("sizes");
            Article {
                key: r.get("key"),
                name_de: name.get("de").and_then(Value::as_str).unwrap_or("").to_string(),
                name_en: name.get("en").and_then(Value::as_str).unwrap_or("").to_string(),
                kind: r.get("kind"),
                sizes: sizes
                    .as_array()
                    .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
                    .unwrap_or_default(),
            }
        })
        .collect();
    let departments: Vec<Department> =
        sqlx::query(r#"select id::text as id, name, short_name from masterdata.department"#)
            .fetch_all(pool)
            .await
            .map_err(internal)?
            .into_iter()
            .map(|r| Department {
                id: r.get("id"),
                name: r.get("name"),
                short_name: r.get("short_name"),
            })
            .collect();
    // Persons whose processing is not restricted (Art. 18) while privacy is active.
    let not_restricted = forga_core::privacy::not_restricted_sql(pool, "p.id::text").await;
    let persons: Vec<Person> = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"select p.id::text as id, p.first_name, p.last_name
           from masterdata.person p
           where true {not_restricted}"#,
    )))
    .fetch_all(pool)
    .await
    .map_err(internal)?
    .into_iter()
    .map(|r| {
        let first: String = r.get("first_name");
        let last: String = r.get("last_name");
        Person {
            id: r.get("id"),
            key: name_key(&format!("{last} {first}")),
        }
    })
    .collect();

    let mut stored: HashSet<String> =
        sqlx::query_scalar::<_, String>(r#"select inventory_number from clothing.item"#)
            .fetch_all(pool)
            .await
            .map_err(internal)?
            .into_iter()
            .collect();

    let remembered = if let Some(r) = input.remembered.clone() {
        r
    } else {
        let mut remembered: HashMap<String, HashMap<String, String>> = HashMap::new();
        for r in sqlx::query(
            r#"select kind, normalized, key from core.import_mapping where kind = any($1)"#,
        )
        .bind(vec![KIND_DEPARTMENT.to_string(), KIND_ARTICLE.to_string()])
        .fetch_all(pool)
        .await
        .map_err(internal)?
        {
            remembered
                .entry(r.get("kind"))
                .or_default()
                .insert(r.get("normalized"), r.get("key"));
        }
        remembered
    };
    let mut mappings = ValueMappings::new(input.mappings.clone(), remembered);

    let today = Utc::now().format("%Y-%m-%d").to_string();
    let mut results: Vec<Value> = Vec::new();
    let mut tx = pool.begin().await.map_err(internal)?;

    for ImportRow { row, values } in rows {
        let get = |k: &str| values.get(k).map(|v| v.as_str()).unwrap_or("");
        let label = format!("{} {}", get("inventoryNumber"), get("article"))
            .trim()
            .to_string();
        let fail = |code: &str, params: Value| {
            json!({ "row": row, "action": "error", "label": label, "messages": [{ "code": code, "params": params }] })
        };

        let inventory_number = get("inventoryNumber").trim().to_string();
        if inventory_number.is_empty() {
            results.push(fail("clothing.inventoryNumberRequired", json!({})));
            continue;
        }
        if stored.contains(&inventory_number) {
            results.push(json!({ "row": row, "action": "unchanged", "label": label, "messages": [] }));
            continue;
        }

        let department_name = get("department").trim().to_string();
        let department = find_department(&departments, &department_name, &mut mappings);
        let article_name = get("article").trim().to_string();
        let article = find_article(&articles, &article_name, &mut mappings);
        let (Some(department), Some(article)) = (department, article) else {
            let mut messages = Vec::new();
            if department.is_none() {
                messages.push(json!({ "code": "masterdata.import.unknownDepartment", "params": { "name": department_name } }));
            }
            if article.is_none() {
                messages.push(json!({ "code": "clothing.unknownArticle", "params": { "name": article_name } }));
            }
            results.push(json!({ "row": row, "action": "error", "label": label, "messages": messages }));
            continue;
        };
        if !can_in(&input.user, MANAGE, &department.id) {
            results.push(fail("auth.forbidden", json!({})));
            continue;
        }
        if article.kind != "inventory" {
            results.push(fail("clothing.notInventoried", json!({})));
            continue;
        }
        let size = get("size").trim().to_string();
        if !size.is_empty() && !article.sizes.is_empty() && !article.sizes.contains(&size) {
            results.push(fail("clothing.unknownSize", json!({ "size": size })));
            continue;
        }
        let issued_on = get("issuedOn").trim().to_string();
        let issued = if issued_on.is_empty() { None } else { parse_date(&issued_on) };
        if !issued_on.is_empty() && issued.is_none() {
            results.push(fail("imports.invalidDate", json!({})));
            continue;
        }
        let mut messages: Vec<Value> = Vec::new();
        let holder_name = get("personName").trim().to_string();
        let holders: Vec<&Person> = if issued.is_some() && !holder_name.is_empty() {
            let wanted = name_key(&holder_name);
            persons.iter().filter(|p| p.key == wanted).collect()
        } else {
            Vec::new()
        };
        let holder = if holders.len() == 1 { Some(holders[0]) } else { None };
        if !holder_name.is_empty() && holder.is_none() {
            messages.push(json!({ "code": "masterdata.import.unknownPerson", "params": { "name": holder_name } }));
        }

        // Also in the preview: later rows with the same inventory number are unchanged, as after an import.
        stored.insert(inventory_number.clone());

        if !input.dry_run {
            // Nest HistorySubscriber on flush (`ClothingItemEntity`; issues are not historized).
            let actor = HistoryActor::from(&input.user);
            let holder_issue = holder.zip(issued.as_ref());
            let item_id = Uuid::now_v7();
            let barcode = get("barcode").trim().to_string();
            sqlx::query(
                r#"insert into clothing.item
                   (id, article_key, inventory_number, size, serial_number, barcode, rfid, manufacturer,
                    purchased_on, department_id, notes, status, holder_id, issued_on, created_on, version)
                   values ($1, $2, $3, $4, $5, $6, null, $7, null, $8, '', $9, $10, $11, $12, 1)"#,
            )
            .bind(item_id)
            .bind(&article.key)
            .bind(&inventory_number)
            .bind(&size)
            .bind(get("serialNumber"))
            .bind(if barcode.is_empty() { None } else { Some(barcode) })
            .bind(get("manufacturer"))
            .bind(&department.id)
            .bind(if holder_issue.is_some() { "issued" } else { "stock" })
            .bind(holder_issue.map(|(p, _)| p.id.clone()))
            .bind(holder_issue.map(|(_, d)| d.clone()))
            .bind(issued.clone().unwrap_or_else(|| today.clone()))
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            history::record_created_skipping(&mut *tx, &actor, ITEM, item_id, None, &[], &[])
                .await
                .map_err(internal)?;
            if let Some((person, date)) = holder_issue {
                sqlx::query(
                    r#"insert into clothing.issue
                       (id, person_id, kind, article_key, item_id, inventory_number, size, quantity, date, notes,
                        retire, laundry, recorded_by, recorded_by_id, recorded_at)
                       values ($1, $2, 'issue', $3, $4, $5, $6, 1, $7, '', false, false, $8, $9, now())"#,
                )
                .bind(Uuid::now_v7())
                .bind(&person.id)
                .bind(&article.key)
                .bind(item_id.to_string())
                .bind(&inventory_number)
                .bind(&size)
                .bind(date)
                .bind(input.user_display_name())
                .bind(input.user.id.to_string())
                .execute(&mut *tx)
                .await
                .map_err(internal)?;
            }
        }
        results.push(json!({ "row": row, "action": "create", "label": label, "messages": messages }));
    }
    tx.commit().await.map_err(internal)?;

    let mut result = ImportRunResult::from_row_actions(input.dry_run, results);
    let (unmatched, used) = mappings.into_unmatched_and_used();
    result.unmatched = unmatched;
    result.used = used;
    Ok(result)
}
