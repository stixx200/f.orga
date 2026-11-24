//! Clothing HTTP routes (Phase 4 – read APIs aligned with Nest DTOs).

mod due;

use std::collections::{HashMap, HashSet};

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use due::{due_dates, latest, usage_periods, DueInput};

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/clothing/articles", get(articles))
        .route("/api/clothing/items", get(items))
        .route("/api/clothing/stock", get(stock))
        .with_state(auth)
}

async fn articles(State(auth): State<AuthState>) -> ApiResult<Json<Value>> {
    let rows = sqlx::query(
        r#"select id, key, name, kind, sizes, textile, impregnation_months, inspection_months,
                  active, sort_order, minimum_stock, version
           from clothing.article
           order by sort_order, key"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "key": r.get::<String, _>("key"),
                "name": r.get::<Value, _>("name"),
                "kind": r.get::<String, _>("kind"),
                "sizes": r.get::<Value, _>("sizes"),
                "textile": r.get::<bool, _>("textile"),
                "impregnationMonths": r.get::<Option<i32>, _>("impregnation_months"),
                "inspectionMonths": r.get::<Option<i32>, _>("inspection_months"),
                "active": r.get::<bool, _>("active"),
                "sortOrder": r.get::<i32, _>("sort_order"),
                "minimumStock": r.get::<Value, _>("minimum_stock"),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

struct ArticleMeta {
    impregnation_months: Option<i32>,
    inspection_months: Option<i32>,
    kind: String,
    sizes: Vec<String>,
    minimum_stock: HashMap<String, i64>,
    active: bool,
    key: String,
}

async fn load_articles(auth: &AuthState) -> ApiResult<Vec<ArticleMeta>> {
    let rows = sqlx::query(
        r#"select key, kind, sizes, impregnation_months, inspection_months, active, minimum_stock
           from clothing.article
           order by sort_order, key"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let sizes_val: Value = r.get("sizes");
            let sizes: Vec<String> = sizes_val
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let min_val: Value = r.get("minimum_stock");
            let mut minimum_stock = HashMap::new();
            if let Some(obj) = min_val.as_object() {
                for (k, v) in obj {
                    if let Some(n) = v.as_i64() {
                        minimum_stock.insert(k.clone(), n);
                    }
                }
            }
            ArticleMeta {
                impregnation_months: r.get("impregnation_months"),
                inspection_months: r.get("inspection_months"),
                kind: r.get("kind"),
                sizes,
                minimum_stock,
                active: r.get("active"),
                key: r.get("key"),
            }
        })
        .collect())
}

async fn to_item_dtos(auth: &AuthState, item_rows: Vec<sqlx::postgres::PgRow>) -> ApiResult<Vec<Value>> {
    if item_rows.is_empty() {
        return Ok(vec![]);
    }
    let articles = load_articles(auth).await?;
    let by_key: HashMap<&str, &ArticleMeta> =
        articles.iter().map(|a| (a.key.as_str(), a)).collect();

    let ids: Vec<Uuid> = item_rows.iter().map(|r| r.get("id")).collect();
    let id_strs: Vec<String> = ids.iter().map(ToString::to_string).collect();

    let care_rows = sqlx::query(
        r#"select item_id, kind, date from clothing.care
           where cancelled_at is null and item_id = any($1)"#,
    )
    .bind(&ids)
    .fetch_all(&auth.db.pool)
    .await?;

    let insp_rows = sqlx::query(
        r#"select item_id, date, passed from clothing.inspection
           where cancelled_at is null and item_id = any($1)
           order by date asc, id asc"#,
    )
    .bind(&ids)
    .fetch_all(&auth.db.pool)
    .await?;

    // `issue.item_id` is varchar in the live schema.
    let issue_rows = sqlx::query(
        r#"select item_id, kind, date, laundry, recorded_at, id
           from clothing.issue
           where cancelled_at is null and item_id = any($1)"#,
    )
    .bind(&id_strs)
    .fetch_all(&auth.db.pool)
    .await?;

    let mut care_by: HashMap<Uuid, Vec<(String, String)>> = HashMap::new();
    for r in care_rows {
        care_by
            .entry(r.get("item_id"))
            .or_default()
            .push((r.get("kind"), r.get("date")));
    }
    let mut insp_by: HashMap<Uuid, Vec<(String, bool)>> = HashMap::new();
    for r in insp_rows {
        insp_by
            .entry(r.get("item_id"))
            .or_default()
            .push((r.get("date"), r.get("passed")));
    }
    let mut issue_by: HashMap<String, Vec<(String, String, bool, chrono::DateTime<chrono::Utc>, String)>> =
        HashMap::new();
    for r in issue_rows {
        let item_id: Option<String> = r.get("item_id");
        if let Some(id) = item_id {
            issue_by.entry(id).or_default().push((
                r.get("kind"),
                r.get("date"),
                r.get("laundry"),
                r.get("recorded_at"),
                r.get::<Uuid, _>("id").to_string(),
            ));
        }
    }

    let mut out = Vec::with_capacity(item_rows.len());
    for r in item_rows {
        let id: Uuid = r.get("id");
        let id_str = id.to_string();
        let article_key: String = r.get("article_key");
        let status: String = r.get("status");
        let retired = status == "retired";
        let purchased_on: Option<String> = r.get("purchased_on");
        let created_on: String = r.get("created_on");
        let issued_on: Option<String> = r.get("issued_on");

        let own = care_by.get(&id).cloned().unwrap_or_default();
        let last_impregnated_on = latest(
            own.iter()
                .filter(|(k, _)| k == "impregnation")
                .map(|(_, d)| d.clone()),
        );
        let last_washed_on = latest(own.iter().map(|(_, d)| d.clone()));

        let checks = insp_by.get(&id).cloned().unwrap_or_default();
        let last = checks.last().cloned();
        let last_passed_on = latest(
            checks
                .iter()
                .filter(|(_, passed)| *passed)
                .map(|(d, _)| d.clone()),
        );

        let mut history = issue_by.get(&id_str).cloned().unwrap_or_default();
        history.sort_by(|a, b| a.3.cmp(&b.3).then_with(|| a.4.cmp(&b.4)));
        let usage_records: Vec<(String, String)> = history
            .iter()
            .map(|(kind, date, _, _, _)| (kind.clone(), date.clone()))
            .collect();
        let usage = if status == "issued" {
            usage_periods(&usage_records, issued_on.as_deref())
        } else {
            vec![]
        };

        let dues = if let Some(a) = by_key.get(article_key.as_str()) {
            if !retired {
                due_dates(DueInput {
                    impregnation_months: a.impregnation_months,
                    inspection_months: a.inspection_months,
                    purchased_on: purchased_on.as_deref(),
                    created_on: &created_on,
                    last_impregnated_on: last_impregnated_on.as_deref(),
                    last_inspected_on: last_passed_on.as_deref(),
                    usage: &usage,
                })
            } else {
                due::DueDates {
                    impregnation_due_on: None,
                    inspection_due_on: None,
                }
            }
        } else {
            due::DueDates {
                impregnation_due_on: None,
                inspection_due_on: None,
            }
        };

        let mut blocked_by: Vec<Value> = Vec::new();
        if !retired {
            if let Some((_, passed)) = &last {
                if !passed {
                    blocked_by.push(json!("inspection"));
                }
            }
            if status == "stock" {
                let last_return = history.iter().rev().find(|(k, _, _, _, _)| k == "return");
                if let Some((_, ret_date, laundry, _, _)) = last_return {
                    if *laundry && !own.iter().any(|(_, d)| d.as_str() >= ret_date.as_str()) {
                        blocked_by.push(json!("laundry"));
                    }
                }
            }
        }

        out.push(json!({
            "id": id_str,
            "articleKey": article_key,
            "inventoryNumber": r.get::<String, _>("inventory_number"),
            "size": r.get::<String, _>("size"),
            "serialNumber": r.get::<String, _>("serial_number"),
            "barcode": r.get::<Option<String>, _>("barcode"),
            "rfid": r.get::<Option<String>, _>("rfid"),
            "manufacturer": r.get::<String, _>("manufacturer"),
            "purchasedOn": purchased_on,
            "departmentId": r.get::<String, _>("department_id"),
            "notes": r.get::<String, _>("notes"),
            "status": status,
            "holderId": r.get::<Option<String>, _>("holder_id"),
            "issuedOn": issued_on,
            "lastWashedOn": last_washed_on,
            "lastImpregnatedOn": last_impregnated_on,
            "lastInspectedOn": last.as_ref().map(|(d, _)| d.clone()),
            "lastInspectionPassed": last.as_ref().map(|(_, p)| *p),
            "impregnationDueOn": dues.impregnation_due_on,
            "inspectionDueOn": dues.inspection_due_on,
            "blockedBy": blocked_by,
            "version": r.get::<i32, _>("version"),
        }));
    }
    Ok(out)
}

async fn items(State(auth): State<AuthState>) -> ApiResult<Json<Value>> {
    let rows = sqlx::query(
        r#"select id, article_key, inventory_number, size, serial_number, barcode, rfid,
                  manufacturer, purchased_on, department_id, notes, status, holder_id, issued_on,
                  created_on, version
           from clothing.item
           where status <> 'retired'
           order by inventory_number"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(Json(json!(to_item_dtos(&auth, rows).await?)))
}

async fn stock(State(auth): State<AuthState>) -> ApiResult<Json<Value>> {
    let articles = load_articles(&auth).await?;
    let item_rows = sqlx::query(
        r#"select id, article_key, inventory_number, size, serial_number, barcode, rfid,
                  manufacturer, purchased_on, department_id, notes, status, holder_id, issued_on,
                  created_on, version
           from clothing.item
           where status <> 'retired'"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let items = to_item_dtos(&auth, item_rows).await?;

    let receipts = sqlx::query(
        r#"select article_key, size, quantity from clothing.consumable_receipt"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let handed = sqlx::query(
        r#"select article_key, size, quantity from clothing.issue
           where kind = 'issue' and item_id is null and cancelled_at is null"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;

    let mut rows_out: Vec<Value> = Vec::new();
    for article in &articles {
        let own_items: Vec<&Value> = items
            .iter()
            .filter(|i| i.get("articleKey").and_then(|v| v.as_str()) == Some(article.key.as_str()))
            .collect();
        let own_receipts: Vec<&sqlx::postgres::PgRow> = receipts
            .iter()
            .filter(|r| r.get::<String, _>("article_key") == article.key)
            .collect();
        let own_handed: Vec<&sqlx::postgres::PgRow> = handed
            .iter()
            .filter(|r| r.get::<String, _>("article_key") == article.key)
            .collect();

        let mut sizes: HashSet<String> = article.sizes.iter().cloned().collect();
        sizes.extend(article.minimum_stock.keys().cloned());
        for i in &own_items {
            if let Some(s) = i.get("size").and_then(|v| v.as_str()) {
                sizes.insert(s.to_string());
            }
        }
        for r in own_receipts.iter().chain(own_handed.iter()) {
            sizes.insert(r.get::<String, _>("size"));
        }
        let size_list: Vec<String> = if sizes.is_empty() {
            vec![String::new()]
        } else {
            let mut v: Vec<_> = sizes.into_iter().collect();
            v.sort();
            v
        };

        for size in size_list {
            let minimum = article.minimum_stock.get(&size).copied();
            let pieces: Vec<&&Value> = own_items
                .iter()
                .filter(|i| i.get("size").and_then(|v| v.as_str()) == Some(size.as_str()))
                .collect();
            let sum = |list: &[&sqlx::postgres::PgRow]| -> i64 {
                list.iter()
                    .filter(|r| r.get::<String, _>("size") == size)
                    .map(|r| r.get::<i32, _>("quantity") as i64)
                    .sum()
            };
            let available = if article.kind == "inventory" {
                pieces
                    .iter()
                    .filter(|i| {
                        i.get("status").and_then(|v| v.as_str()) == Some("stock")
                            && i.get("blockedBy")
                                .and_then(|v| v.as_array())
                                .map(|a| a.is_empty())
                                .unwrap_or(true)
                    })
                    .count() as i64
            } else {
                sum(&own_receipts) - sum(&own_handed)
            };
            let blocked = pieces
                .iter()
                .filter(|i| {
                    i.get("status").and_then(|v| v.as_str()) == Some("stock")
                        && i.get("blockedBy")
                            .and_then(|v| v.as_array())
                            .map(|a| !a.is_empty())
                            .unwrap_or(false)
                })
                .count() as i64;
            let issued = pieces
                .iter()
                .filter(|i| i.get("status").and_then(|v| v.as_str()) == Some("issued"))
                .count() as i64;
            let reorder = minimum.map(|m| available < m).unwrap_or(false);
            let include = (article.active
                && (article.sizes.contains(&size) || size.is_empty() || minimum.is_some()))
                || available != 0
                || blocked != 0
                || issued != 0;
            if include {
                rows_out.push(json!({
                    "articleKey": article.key,
                    "kind": article.kind,
                    "size": size,
                    "available": available,
                    "blocked": blocked,
                    "issued": issued,
                    "minimum": minimum,
                    "reorder": reorder,
                }));
            }
        }
    }
    Ok(Json(json!(rows_out)))
}
