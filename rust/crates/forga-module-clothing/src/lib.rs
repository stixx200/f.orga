//! Clothing HTTP routes (Phase 4 – read APIs aligned with Nest DTOs).

mod digest;
mod due;
mod export;
pub mod import_inventory;
mod lists;
mod person_data;
mod search;
mod write;

/// Registers clothing deadlines with the weekly digest (Nest `ClothingData`).
pub fn register_digest() {
    digest::register_digest();
}

/// Registers clothing `describePerson` / erasure handlers.
pub fn register_person_data() {
    person_data::register_person_data();
}

/// Registers clothing search + code lookup (Nest `SearchRegistry` / `CodeRegistry`).
pub fn register_search() {
    search::register_search();
}

/// Nest `ExportRegistry.register('clothing', …)`.
pub fn register_export() {
    export::register_export();
}

/// Registers clothing ListRegistry templates.
pub fn register_lists() {
    lists::register_lists();
}

/// Nest clothing history access.
pub fn register_history() {
    use forga_core::access::can_in;
    use forga_core::history_api::{self, HistoryAccess};

    history_api::register_permission("clothing.article", "clothing.manage");
    history_api::register_permission("clothing.size_profile", "clothing.issue");
    history_api::register_permission("clothing.consumable_receipt", "clothing.read");
    history_api::register("clothing.item", |auth, user, id| async move {
        let Ok(uuid) = Uuid::parse_str(&id) else {
            return Ok(HistoryAccess {
                allowed: false,
                hidden_fields: vec![],
            });
        };
        let dept: Option<String> =
            sqlx::query_scalar("select department_id from clothing.item where id = $1")
                .bind(uuid)
                .fetch_optional(&auth.db.pool)
                .await?;
        Ok(HistoryAccess {
            allowed: dept.is_some_and(|d| can_in(&user, "clothing.read", &d)),
            hidden_fields: vec![],
        })
    });
}

use std::collections::{HashMap, HashSet};

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use forga_core::access::{grant, Grant};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::data_api::matches_words;
use forga_core::error::ApiResult;
use forga_core::guard::{require_permission, require_user};
use forga_core::validate::item_code;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use due::{due_dates, latest, usage_periods, DueInput};

const READ: &str = "clothing.read";

fn visible_depts(user: &AuthedUser) -> Option<Option<Vec<String>>> {
    match grant(user, READ) {
        Some(Grant::Brigade) => Some(None),
        Some(Grant::Departments(ids)) if !ids.is_empty() => Some(Some(ids)),
        _ => None,
    }
}

const ISSUE: &str = "clothing.issue";
const MANAGE: &str = "clothing.manage";
const SELF: &str = "clothing.self";
const SETTINGS: &str = "clothing.settings.manage";

/// Photos of the clothing store (Nest `ClothingModule.onModuleInit`): one photo per article (everyone who works with
/// the store sees it, the settings manager changes it) and one per piece (another model of the same article).
pub fn register_attachments() {
    use forga_core::access::{can_in, is_brigade};
    use forga_core::auth::AuthState;
    use sqlx::Row;

    async fn exists(auth: &AuthState, table: &str, id: &str) -> Option<sqlx::postgres::PgRow> {
        let uuid = Uuid::parse_str(id).ok()?;
        let sql = format!("select * from {table} where id = $1");
        sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(uuid).fetch_optional(&auth.db.pool).await.ok().flatten()
    }

    forga_core::attachments::register(
        "clothing.article",
        |auth, user, id| {
            Box::pin(async move {
                (AuthState::can(&user, READ) || AuthState::can(&user, ISSUE) || AuthState::can(&user, SELF))
                    && exists(&auth, "clothing.article", &id).await.is_some()
            })
        },
        |auth, user, id| {
            Box::pin(async move { is_brigade(&user, SETTINGS) && exists(&auth, "clothing.article", &id).await.is_some() })
        },
        Some(1),
        true,
    );
    forga_core::attachments::register(
        "clothing.item",
        |auth, user, id| {
            Box::pin(async move {
                let Some(row) = exists(&auth, "clothing.item", &id).await else { return false };
                let department: String = row.get("department_id");
                can_in(&user, READ, &department) || can_in(&user, ISSUE, &department) || AuthState::can(&user, SELF)
            })
        },
        |auth, user, id| {
            Box::pin(async move {
                let Some(row) = exists(&auth, "clothing.item", &id).await else { return false };
                can_in(&user, MANAGE, &row.get::<String, _>("department_id"))
            })
        },
        Some(1),
        true,
    );
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/clothing/articles", get(articles))
        .route("/api/clothing/items", get(items))
        .route("/api/clothing/stock", get(stock))
        .with_state(auth.clone())
        .merge(write::routes(auth))
}

/// Nest `GET /api/clothing/articles` — session only (global AuthGuard, no extra permission).
async fn articles(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let _user = require_user(&auth, &jar, &headers).await?;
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

pub(crate) async fn load_item_rows(pool: &sqlx::PgPool, include_retired: bool) -> Result<Vec<sqlx::postgres::PgRow>, sqlx::Error> {
    if include_retired {
        sqlx::query(
            r#"select id, article_key, inventory_number, size, serial_number, barcode, rfid,
                      manufacturer, purchased_on, department_id, notes, status, holder_id, issued_on,
                      swap_for_id, created_on, version
               from clothing.item
               order by inventory_number"#,
        )
        .fetch_all(pool)
        .await
    } else {
        sqlx::query(
            r#"select id, article_key, inventory_number, size, serial_number, barcode, rfid,
                      manufacturer, purchased_on, department_id, notes, status, holder_id, issued_on,
                      swap_for_id, created_on, version
               from clothing.item
               where status <> 'retired'
               order by inventory_number"#,
        )
        .fetch_all(pool)
        .await
    }
}

async fn load_articles_pool(pool: &sqlx::PgPool) -> ApiResult<Vec<ArticleMeta>> {
    let rows = sqlx::query(
        r#"select key, kind, sizes, impregnation_months, inspection_months, active, minimum_stock
           from clothing.article
           order by sort_order, key"#,
    )
    .fetch_all(pool)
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

async fn load_articles(auth: &AuthState) -> ApiResult<Vec<ArticleMeta>> {
    load_articles_pool(&auth.db.pool).await
}

pub(crate) async fn to_item_dtos(auth: &AuthState, item_rows: Vec<sqlx::postgres::PgRow>) -> ApiResult<Vec<Value>> {
    to_item_dtos_from_pool(&auth.db.pool, item_rows).await
}

pub(crate) async fn to_item_dtos_from_pool(pool: &sqlx::PgPool, item_rows: Vec<sqlx::postgres::PgRow>) -> ApiResult<Vec<Value>> {
    if item_rows.is_empty() {
        return Ok(vec![]);
    }
    let articles = load_articles_pool(pool).await?;
    let by_key: HashMap<&str, &ArticleMeta> =
        articles.iter().map(|a| (a.key.as_str(), a)).collect();

    let ids: Vec<Uuid> = item_rows.iter().map(|r| r.get("id")).collect();
    let id_strs: Vec<String> = ids.iter().map(ToString::to_string).collect();

    let care_rows = sqlx::query(
        r#"select item_id, kind, date from clothing.care
           where cancelled_at is null and item_id = any($1)"#,
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;

    let insp_rows = sqlx::query(
        r#"select item_id, date, passed from clothing.inspection
           where cancelled_at is null and item_id = any($1)
           order by date asc, id asc"#,
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;

    // `issue.item_id` is varchar in the live schema.
    let issue_rows = sqlx::query(
        r#"select item_id, kind, date, laundry, recorded_at, id
           from clothing.issue
           where cancelled_at is null and item_id = any($1)"#,
    )
    .bind(&id_strs)
    .fetch_all(pool)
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
            "swapForId": r.get::<Option<String>, _>("swap_for_id"),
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

#[derive(Debug, Default, Deserialize)]
struct ItemsQuery {
    status: Option<String>,
    #[serde(rename = "articleKey")]
    article_key: Option<String>,
    #[serde(rename = "holderId")]
    holder_id: Option<String>,
    q: Option<String>,
}

/// Nest `normalizeRfid` for free-text search (empty → fall back to the raw query).
fn normalize_rfid_query(value: &str) -> String {
    item_code("rfid", &Some(value.to_string()), true)
        .ok()
        .flatten()
        .unwrap_or_else(|| value.to_string())
}

/// Nest `@RequirePermissions(READ)` + department-scoped `visible()` + `items` filters.
async fn items(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<ItemsQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let Some(depts) = visible_depts(&user) else {
        return Ok(Json(json!([])));
    };
    // Nest: explicit `status=retired` needs retired rows; otherwise SQL excludes them.
    let rows = load_item_rows(
        &auth.db.pool,
        query.status.as_deref() == Some("retired"),
    )
    .await?;
    let q = query.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let rfid_needle = q.map(normalize_rfid_query);
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|r| match &depts {
            None => true,
            Some(ids) => ids.iter().any(|d| d == &r.get::<String, _>("department_id")),
        })
        .filter(|r| match query.status.as_deref() {
            Some(status) => r.get::<String, _>("status") == status,
            None => r.get::<String, _>("status") != "retired",
        })
        .filter(|r| match query.article_key.as_deref() {
            Some(key) if !key.is_empty() => r.get::<String, _>("article_key") == key,
            _ => true,
        })
        .filter(|r| match query.holder_id.as_deref() {
            Some(id) if !id.is_empty() => {
                r.get::<Option<String>, _>("holder_id").as_deref() == Some(id)
            }
            _ => true,
        })
        .filter(|r| {
            let Some(q) = q else {
                return true;
            };
            let inventory = r.get::<String, _>("inventory_number");
            let serial = r
                .get::<Option<String>, _>("serial_number")
                .unwrap_or_default();
            let barcode = r.get::<Option<String>, _>("barcode").unwrap_or_default();
            let rfid = r.get::<Option<String>, _>("rfid").unwrap_or_default();
            let words_hit = matches_words(q, [&inventory, &serial, &barcode]);
            let rfid_hit = rfid_needle
                .as_ref()
                .map(|needle| rfid.to_lowercase().contains(&needle.to_lowercase()))
                .unwrap_or(false);
            words_hit || rfid_hit
        })
        .collect();
    Ok(Json(json!(to_item_dtos_from_pool(&auth.db.pool, rows).await?)))
}

/// Nest stock for the caller's visible departments (also used after consumable write).
pub(crate) async fn stock_for_user(
    auth: &AuthState,
    user: &AuthedUser,
    department_id: Option<&str>,
) -> ApiResult<Value> {
    let Some(depts) = visible_depts(user) else {
        return Ok(json!([]));
    };
    let articles = load_articles(auth).await?;
    let item_rows = load_item_rows(&auth.db.pool, false).await?;
    let item_rows: Vec<_> = item_rows
        .into_iter()
        .filter(|r| match &depts {
            None => true,
            Some(ids) => ids.iter().any(|d| d == &r.get::<String, _>("department_id")),
        })
        .filter(|r| match department_id {
            Some(id) if !id.is_empty() => r.get::<String, _>("department_id") == id,
            _ => true,
        })
        .collect();
    let items = to_item_dtos_from_pool(&auth.db.pool, item_rows).await?;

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
    Ok(json!(rows_out))
}

#[derive(Debug, Default, Deserialize)]
struct StockQuery {
    #[serde(rename = "departmentId")]
    department_id: Option<String>,
}

async fn stock(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<StockQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    Ok(Json(
        stock_for_user(&auth, &user, query.department_id.as_deref()).await?,
    ))
}
