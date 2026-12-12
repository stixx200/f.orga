//! Nest `ClothingData.lists` – ListRegistry templates.

use std::collections::HashSet;

use forga_core::access::{can_in, grant, Grant};
use forga_core::lists::{
    list_column, list_param, list_title, meta_from_catalog, register_list, ListData, ListParamDef,
};
use serde_json::{json, Value};
use sqlx::Row;

const MANAGE: &str = "clothing.manage";

/// Nest `directory.restrictedIds` / `ProcessingRestrictions` — Art. 18; empty while privacy inactive.
async fn restricted_ids(
    pool: &sqlx::PgPool,
    person_ids: &[String],
) -> forga_core::error::ApiResult<HashSet<String>> {
    forga_core::privacy::restricted_ids(pool, Some(person_ids)).await
}

fn department_param() -> ListParamDef {
    list_param("departmentId", "Abteilung", "Department", "department")
}

fn visible_departments(user: &forga_core::auth::AuthedUser) -> Option<Vec<String>> {
    match grant(user, MANAGE)? {
        Grant::Brigade => Some(Vec::new()),
        Grant::Departments(ids) => Some(ids),
    }
}

/// Registers clothing list templates with the core list registry.
pub fn register_lists() {
    register_issued();
    register_due();
}

fn register_issued() {
    let meta = meta_from_catalog("clothing.issued", MANAGE, true)
        .expect("catalog")
        .with_parameters(vec![department_param()]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("person", "Person", "Person", Some(2.0), None),
        list_column("article", "Artikel", "Article", Some(2.0), None),
        list_column("number", "Inventar-Nr.", "Inventory no.", None, None),
        list_column("size", "Größe", "Size", Some(0.6), None),
        list_column("issuedOn", "Ausgegeben", "Issued", None, None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let Some(depts) = visible_departments(&user) else {
                return empty(&name, &language, columns);
            };
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let mut sql = String::from(
                r#"select i.inventory_number, i.size, i.issued_on, i.holder_id, i.department_id,
                          coalesce(a.name->>'de', a.key) as article_de,
                          coalesce(a.name->>'en', a.name->>'de', a.key) as article_en,
                          p.last_name, p.first_name
                   from clothing.item i
                   join clothing.article a on a.key = i.article_key
                   left join masterdata.person p on p.id::text = i.holder_id
                   where i.status = 'issued' and i.holder_id is not null"#,
            );
            let mut bind_dept: Option<String> = None;
            let mut bind_depts: Option<Vec<String>> = None;
            if let Some(d) = department_id {
                sql.push_str(" and i.department_id = $1");
                bind_dept = Some(d.to_string());
            } else if !depts.is_empty() {
                sql.push_str(" and i.department_id = any($1)");
                bind_depts = Some(depts);
            }
            sql.push_str(" order by p.last_name nulls last, p.first_name nulls last, article_de");
            let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
            if let Some(d) = &bind_dept {
                q = q.bind(d);
            } else if let Some(d) = &bind_depts {
                q = q.bind(d);
            }
            let rows_db = q.fetch_all(&auth.db.pool).await?;
            let visible: Vec<_> = rows_db
                .into_iter()
                .filter(|r| can_in(&user, MANAGE, &r.get::<String, _>("department_id")))
                .collect();
            // Persons whose processing is restricted (Art. 18) are left out.
            let holder_ids: Vec<String> = visible
                .iter()
                .filter_map(|r| r.get::<Option<String>, _>("holder_id"))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            let restricted = restricted_ids(&auth.db.pool, &holder_ids).await?;
            let mut person_ids = HashSet::new();
            let mut rows: Vec<Value> = visible
                .into_iter()
                .filter(|r| {
                    r.get::<Option<String>, _>("holder_id")
                        .is_none_or(|id| !restricted.contains(&id))
                })
                .map(|r| {
                    if let Some(id) = r.get::<Option<String>, _>("holder_id") {
                        person_ids.insert(id);
                    }
                    let article = if language == "en" {
                        r.get::<String, _>("article_en")
                    } else {
                        r.get::<String, _>("article_de")
                    };
                    let person = match (
                        r.get::<Option<String>, _>("last_name"),
                        r.get::<Option<String>, _>("first_name"),
                    ) {
                        (Some(last), Some(first)) => format!("{last}, {first}"),
                        _ => String::new(),
                    };
                    json!({
                        "person": person,
                        "article": article,
                        "number": r.get::<Option<String>, _>("inventory_number"),
                        "size": r.get::<Option<String>, _>("size"),
                        "issuedOn": r.get::<Option<String>, _>("issued_on"),
                    })
                })
                .collect();
            rows.sort_by(|a, b| {
                let pa = a.get("person").and_then(Value::as_str).unwrap_or("");
                let pb = b.get("person").and_then(Value::as_str).unwrap_or("");
                pa.cmp(pb).then_with(|| {
                    a.get("article")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .cmp(b.get("article").and_then(Value::as_str).unwrap_or(""))
                })
            });
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: None,
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids.into_iter().collect()),
            })
        }
    });
}

fn register_due() {
    let meta = meta_from_catalog("clothing.due", MANAGE, true)
        .expect("catalog")
        .with_parameters(vec![
            list_param("until", "Fällig bis", "Due until", "date"),
            department_param(),
        ]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("due", "Fällig", "Due", None, None),
        list_column("what", "Was", "What", Some(1.5), None),
        list_column("article", "Artikel", "Article", Some(2.0), None),
        list_column("number", "Inventar-Nr.", "Inventory no.", None, None),
        list_column("holder", "Bei", "Held by", Some(2.0), None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let Some(_) = visible_departments(&user) else {
                return empty(&name, &language, columns);
            };
            let until = params
                .get("until")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    // Nest default: today (Berlin) + 30 days.
                    let today = forga_core::validate::berlin_today();
                    let base = chrono::NaiveDate::parse_from_str(&today, "%Y-%m-%d")
                        .unwrap_or_else(|_| chrono::Utc::now().date_naive());
                    (base + chrono::Duration::days(30)).format("%Y-%m-%d").to_string()
                });
            let department_id = params.get("departmentId").and_then(Value::as_str);
            // Reuse the Nest-aligned item DTOs (due dates already computed).
            let item_rows = crate::load_item_rows(&auth.db.pool, true).await?;
            let items = crate::to_item_dtos_from_pool(&auth.db.pool, item_rows).await?;
            let what_impregnation = if language == "en" {
                "Wash and impregnate"
            } else {
                "Waschen und imprägnieren"
            };
            let what_inspection = if language == "en" {
                "Inspection"
            } else {
                "Prüfung"
            };
            let mut visible_items = Vec::new();
            for item in items {
                let dept = item.get("departmentId").and_then(Value::as_str).unwrap_or("");
                if !can_in(&user, MANAGE, dept) {
                    continue;
                }
                if let Some(filter) = department_id {
                    if dept != filter {
                        continue;
                    }
                }
                if item.get("status").and_then(Value::as_str) == Some("retired") {
                    continue;
                }
                visible_items.push(item);
            }
            let holders: Vec<String> = visible_items
                .iter()
                .filter_map(|i| i.get("holderId").and_then(Value::as_str).map(str::to_string))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            // The piece is due anyway; a holder whose processing is restricted (Art. 18) is not named.
            let restricted = restricted_ids(&auth.db.pool, &holders).await?;
            let mut rows = Vec::new();
            let mut person_ids = HashSet::new();
            for item in visible_items {
                let article_key = item.get("articleKey").and_then(Value::as_str).unwrap_or("");
                let article = article_label(&auth.db.pool, article_key, &language)
                    .await
                    .unwrap_or_else(|| article_key.to_string());
                let holder_id = item.get("holderId").and_then(Value::as_str);
                let holder = if let Some(id) = holder_id {
                    if restricted.contains(id) {
                        String::new()
                    } else {
                        person_ids.insert(id.to_string());
                        person_name(&auth.db.pool, id).await.unwrap_or_default()
                    }
                } else {
                    String::new()
                };
                let number = item.get("inventoryNumber").cloned().unwrap_or(Value::Null);
                if let Some(due) = item.get("impregnationDueOn").and_then(Value::as_str) {
                    if due <= until.as_str() {
                        rows.push((
                            due.to_string(),
                            json!({
                                "due": due,
                                "what": what_impregnation,
                                "article": article,
                                "number": number,
                                "holder": holder,
                            }),
                        ));
                    }
                }
                if let Some(due) = item.get("inspectionDueOn").and_then(Value::as_str) {
                    if due <= until.as_str() {
                        rows.push((
                            due.to_string(),
                            json!({
                                "due": due,
                                "what": what_inspection,
                                "article": article,
                                "number": number,
                                "holder": holder,
                            }),
                        ));
                    }
                }
            }
            rows.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(format!("≤ {until}")),
                columns,
                rows: Value::Array(rows.into_iter().map(|(_, r)| r).collect()),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids.into_iter().collect()),
            })
        }
    });
}

fn empty(name: &Value, language: &str, columns: Value) -> forga_core::error::ApiResult<ListData> {
    Ok(ListData {
        title: list_title(name, language),
        subtitle: None,
        columns,
        rows: json!([]),
        personal_data: true,
        purpose: None,
        person_ids: None,
    })
}

async fn article_label(pool: &sqlx::PgPool, key: &str, language: &str) -> Option<String> {
    let name: Option<Value> =
        sqlx::query_scalar("select name from clothing.article where key = $1")
            .bind(key)
            .fetch_optional(pool)
            .await
            .ok()?;
    name.and_then(|n| {
        n.get(language)
            .and_then(Value::as_str)
            .or_else(|| n.get("de").and_then(Value::as_str))
            .map(str::to_string)
    })
}

async fn person_name(pool: &sqlx::PgPool, id: &str) -> Option<String> {
    let row = sqlx::query(
        r#"select last_name, first_name from masterdata.person where id::text = $1"#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .ok()??;
    Some(format!(
        "{}, {}",
        row.get::<String, _>("last_name"),
        row.get::<String, _>("first_name")
    ))
}
