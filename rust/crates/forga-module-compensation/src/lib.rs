//! Compensation HTTP routes (Phase 4 – runs, items, functions, year-totals, exports, preview, me;
//! writes in `write` and `runs`).

mod audit_references;
mod data_export;
mod digest;
mod events;
mod export;
mod lists;
mod payout_export;
mod person_data;
mod preview;
mod runs;
mod write;

pub use events::register_events;

/// Registers compensation deadlines with the weekly digest (Nest `CompensationData`).
pub fn register_digest() {
    digest::register_digest();
}

/// Registers compensation `describePerson` / erasure handlers.
pub fn register_person_data() {
    person_data::register_person_data();
}

/// Nest `ExportRegistry.register('compensation', …)`.
pub fn register_export() {
    data_export::register_export();
}

/// Nest compensation history permissions.
pub fn register_history() {
    for entity in ["compensation.run", "compensation.item", "compensation.function_holder"] {
        forga_core::history_api::register_permission(entity, "compensation.runs");
    }
}

/// Registers compensation ListRegistry templates.
pub fn register_lists() {
    lists::register_lists();
}

/// Registers compensation audit reference resolvers.
pub fn register_audit_references() {
    audit_references::register_audit_references();
}

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Datelike, Utc};
use forga_core::access::forbidden;
use forga_core::auth::AuthState;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_permission, require_user};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use std::collections::HashMap;
use uuid::Uuid;

use write::{
    assert_not_restricted, can_read_person, is_locked, item_dto, item_rec, visible_person_ids, ITEM_SELECT, READ,
    RUNS,
};

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/compensation/runs", get(runs))
        .route("/api/compensation/items", get(items))
        .route("/api/compensation/persons/{person_id}/items", get(person_items))
        .route("/api/compensation/functions", get(functions))
        .route("/api/compensation/year-totals", get(year_totals))
        .route("/api/compensation/me", get(me))
        .with_state(auth.clone())
        .merge(write::routes(auth.clone()))
        .merge(runs::routes(auth.clone()))
        .merge(export::routes(auth.clone()))
        .merge(payout_export::routes(auth.clone()))
        .merge(preview::routes(auth))
}

fn iso(ts: Option<DateTime<Utc>>) -> Value {
    match ts {
        Some(t) => json!(t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        None => Value::Null,
    }
}

fn round2(n: f64) -> f64 {
    (n * 100.0).round() / 100.0
}

/// Nest `GET /compensation/runs`: `assertCanRead` (`compensation.runs` or `compensation.runs.read`).
async fn runs(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    if !AuthState::can(&user, RUNS) && !AuthState::can(&user, "compensation.runs.read") {
        return Err(forbidden("compensation.runs.read"));
    }
    let rows = sqlx::query(
        r#"select r.id, r.number, r."from", r."to", r.status, r.closed_at, r.closed_by,
                  r.without_iban, r.manual_payouts, r.approved_at, r.approved_by,
                  r.handed_over_at, r.paid_at, r.version,
                  coalesce(sum(i.amount), 0)::float8 as total,
                  count(i.id)::bigint as item_count
           from compensation.run r
           left join compensation.item i on i.run_id = r.id
           group by r.id
           order by r."to" desc, r.number desc"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;

    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let without: Value = r.get("without_iban");
            let manuals: Value = r.get("manual_payouts");
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "number": r.get::<String, _>("number"),
                "from": r.get::<String, _>("from"),
                "to": r.get::<String, _>("to"),
                "status": r.get::<String, _>("status"),
                "total": round2(r.get::<f64, _>("total")),
                "itemCount": r.get::<i64, _>("item_count"),
                "closedAt": iso(r.get("closed_at")),
                "closedBy": r.get::<Option<String>, _>("closed_by"),
                "withoutIban": if without.is_null() { json!([]) } else { without },
                "manualPayouts": if manuals.is_null() { json!([]) } else { manuals },
                "approvedAt": iso(r.get("approved_at")),
                "approvedBy": r.get::<Option<String>, _>("approved_by"),
                "handedOverAt": iso(r.get("handed_over_at")),
                "paidAt": iso(r.get("paid_at")),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

#[derive(Debug, Deserialize)]
struct ItemsQuery {
    open: Option<String>,
    #[serde(rename = "personId")]
    person_id: Option<String>,
    year: Option<i32>,
    #[serde(rename = "runId")]
    run_id: Option<String>,
}

/// Items of persons in departments where the user has `compensation.read` (Nest `ItemsService.list`).
async fn list_items(
    auth: &AuthState,
    user: &forga_core::auth::AuthedUser,
    filter: ItemsQuery,
) -> ApiResult<Vec<Value>> {
    let visible = visible_person_ids(&auth.db.pool, user).await?;
    let Some(scope) = visible else {
        return Ok(vec![]);
    };
    let open_only = matches!(filter.open.as_deref(), Some("1") | Some("true") | Some("yes"));
    let year_from = filter.year.map(|y| format!("{y}-01-01"));
    let year_to = filter.year.map(|y| format!("{y}-12-31"));
    let person_filter = filter.person_id;
    let run_id = filter.run_id.as_deref().and_then(|s| Uuid::parse_str(s).ok());
    let brigade = scope.is_none();
    let visible_ids = scope.unwrap_or_default();
    let rows = sqlx::query(
        r#"select i.id, i.person_id, i.department_id, i.source, i.source_id, i.label, i.kind,
                  i.date, i."from", i."to", i.hours, i.rate::float8 as rate, i.amount::float8 as amount,
                  i.working_hours, i.correction, i.reason, i.run_id, i.deferred_from, i.version
           from compensation.item i
           left join compensation.run r on r.id = i.run_id
           where ($1::bool is false or i.run_id is null or r.status = 'draft')
             and ($2::text is null or i.person_id = $2)
             and ($3::text is null or i.date >= $3)
             and ($4::text is null or i.date <= $4)
             and ($5::uuid is null or i.run_id = $5)
             and ($6::bool is true or i.person_id = any($7))
           order by i.date desc, i.created_at desc, i.id desc"#,
    )
    .bind(open_only)
    .bind(person_filter.as_deref())
    .bind(year_from.as_deref())
    .bind(year_to.as_deref())
    .bind(run_id)
    .bind(brigade)
    .bind(visible_ids)
    .fetch_all(&auth.db.pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "personId": r.get::<String, _>("person_id"),
                "departmentId": r.get::<Option<String>, _>("department_id"),
                "source": r.get::<String, _>("source"),
                "sourceId": r.get::<Option<String>, _>("source_id"),
                "label": r.get::<String, _>("label"),
                "kind": r.get::<String, _>("kind"),
                "date": r.get::<String, _>("date"),
                "from": iso(r.get("from")),
                "to": iso(r.get("to")),
                "hours": r.get::<Option<f64>, _>("hours"),
                "rate": r.get::<Option<f64>, _>("rate"),
                "amount": r.get::<Option<f64>, _>("amount"),
                "workingHours": r.get::<bool, _>("working_hours"),
                "correction": r.get::<bool, _>("correction"),
                "reason": r.get::<String, _>("reason"),
                "runId": r.get::<Option<Uuid>, _>("run_id").map(|u| u.to_string()),
                "deferredFrom": r.get::<Option<String>, _>("deferred_from"),
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect())
}

async fn items(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<ItemsQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    Ok(Json(json!(list_items(&auth, &user, q).await?)))
}

/// Items of one person (Nest `GET compensation/persons/:personId/items`).
async fn person_items(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(person_id): Path<String>,
    Query(q): Query<YearQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let mut conn = auth.db.pool.acquire().await?;
    if !can_read_person(&mut conn, &user, &person_id).await? {
        return Err(forbidden(READ));
    }
    drop(conn);
    assert_not_restricted(&auth, &user, &person_id).await?;
    Ok(Json(json!(
        list_items(
            &auth,
            &user,
            ItemsQuery {
                open: None,
                person_id: Some(person_id),
                year: q.year,
                run_id: None,
            },
        )
        .await?
    )))
}

/// Nest `GET /compensation/functions` (`@RequirePermissions(RUNS)`) + Art. 18 on named holders.
async fn functions(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, RUNS).await?;
    let config: Option<Value> = sqlx::query_scalar(
        r#"select value from core.setting where section = 'compensation.general'"#,
    )
    .fetch_optional(&auth.db.pool)
    .await?;
    let allowances = config
        .as_ref()
        .and_then(|v| v.get("functionAllowances"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let linked: std::collections::HashSet<String> = allowances
        .iter()
        .filter(|f| f.get("office").and_then(|o| o.as_str()).is_some())
        .filter_map(|f| f.get("key")?.as_str().map(|s| s.to_string()))
        .collect();

    let stored = sqlx::query(
        r#"select id, person_id, function_key, "from", "to", version
           from compensation.function_holder
           order by function_key asc, "from" asc"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;

    let person_ids: Vec<String> = stored
        .iter()
        .map(|r| r.get::<String, _>("person_id"))
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    let restricted = forga_core::privacy::restricted_ids(&auth.db.pool, Some(&person_ids)).await?;

    let mut out: Vec<Value> = stored
        .into_iter()
        .filter(|r| {
            !linked.contains(&r.get::<String, _>("function_key"))
                && !restricted.contains(&r.get::<String, _>("person_id"))
        })
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "personId": r.get::<String, _>("person_id"),
                "functionKey": r.get::<String, _>("function_key"),
                "from": r.get::<String, _>("from"),
                "to": r.get::<Option<String>, _>("to"),
                "source": "module",
                "version": r.get::<i32, _>("version"),
            })
        })
        .collect();

    // Office-linked function holders from masterdata (Nest `directory.offices` already drops Art. 18).
    let office_keys: Vec<String> = allowances
        .iter()
        .filter_map(|f| f.get("office")?.as_str().map(|s| s.to_string()))
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    if !office_keys.is_empty() {
        let not_restricted =
            forga_core::privacy::not_restricted_sql(&auth.db.pool, "oa.person_id::text").await;
        let holdings_sql = format!(
            r#"select oa.person_id::text as person_id, oa.office, oa.department_id,
                      oa."from"::text as "from", oa."to"::text as "to"
               from masterdata.office_assignment oa
               where oa.office = any($1)
                 {not_restricted}"#
        );
        let holdings = sqlx::query(sqlx::AssertSqlSafe(holdings_sql.as_str()))
            .bind(&office_keys)
            .fetch_all(&auth.db.pool)
            .await?;
        for f in &allowances {
            let Some(key) = f.get("key").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(office) = f.get("office").and_then(|v| v.as_str()) else {
                continue;
            };
            let dept_ids: Vec<&str> = f
                .get("departmentIds")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default();
            for h in &holdings {
                let h_office: String = h.get("office");
                if h_office != office {
                    continue;
                }
                let dept: Option<String> = h.get("department_id");
                if !dept_ids.is_empty()
                    && !dept
                        .as_deref()
                        .map(|d| dept_ids.contains(&d))
                        .unwrap_or(false)
                {
                    continue;
                }
                let person_id: String = h.get("person_id");
                let from: String = h.get("from");
                out.push(json!({
                    "id": format!("office:{key}:{person_id}:{from}"),
                    "personId": person_id,
                    "functionKey": key,
                    "from": from,
                    "to": h.get::<Option<String>, _>("to"),
                    "source": "masterdata",
                    "version": 0,
                }));
            }
        }
    }

    out.sort_by(|a, b| {
        let ka = a.get("functionKey").and_then(|v| v.as_str()).unwrap_or("");
        let kb = b.get("functionKey").and_then(|v| v.as_str()).unwrap_or("");
        let fa = a.get("from").and_then(|v| v.as_str()).unwrap_or("");
        let fb = b.get("from").and_then(|v| v.as_str()).unwrap_or("");
        ka.cmp(kb).then(fa.cmp(fb))
    });
    Ok(Json(json!(out)))
}

#[derive(Debug, Deserialize)]
struct YearQuery {
    year: Option<i32>,
}

/// Nest `GET /compensation/year-totals` (`@RequirePermissions(RUNS)`) — Art. 18 already in the SQL.
async fn year_totals(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<YearQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, RUNS).await?;
    let year = q.year.unwrap_or_else(|| Utc::now().year());
    let from = format!("{year}-01-01");
    let to = format!("{year}-12-31");

    let config: Option<Value> = sqlx::query_scalar(
        r#"select value from core.setting where section = 'compensation.general'"#,
    )
    .fetch_optional(&auth.db.pool)
    .await?;
    let tax_free_month = config
        .as_ref()
        .and_then(|v| v.get("taxFreePerMonth"))
        .and_then(|v| v.as_f64())
        .unwrap_or(250.0);
    let tax_free_year = config
        .as_ref()
        .and_then(|v| v.get("taxFreePerYear"))
        .and_then(|v| v.as_f64())
        .unwrap_or(3000.0);

    let not_restricted = forga_core::privacy::not_restricted_sql(&auth.db.pool, "i.person_id").await;
    let rows_sql = format!(
        r#"select i.person_id, i.kind, i.date, coalesce(i.amount, 0)::float8 as amount,
                  p.last_name, p.first_name
           from compensation.item i
           left join masterdata.person p on p.id::text = i.person_id
           where i.date >= $1 and i.date <= $2
             {not_restricted}"#
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(rows_sql.as_str()))
        .bind(&from)
        .bind(&to)
        .fetch_all(&auth.db.pool)
        .await?;

    struct Acc {
        name: String,
        by_kind: HashMap<String, f64>,
        months: [f64; 12],
    }

    let mut by_person: HashMap<String, Acc> = HashMap::new();
    for r in rows {
        let person_id: String = r.get("person_id");
        let last: Option<String> = r.get("last_name");
        let first: Option<String> = r.get("first_name");
        let kind: String = r.get("kind");
        let date: String = r.get("date");
        let amount: f64 = r.get("amount");
        let entry = by_person.entry(person_id).or_insert_with(|| Acc {
            // Nest: a person without record in the directory shows as "–".
            name: match (last, first) {
                (Some(last), Some(first)) => format!("{last}, {first}"),
                _ => "–".to_string(),
            },
            by_kind: HashMap::new(),
            months: [0.0; 12],
        });
        *entry.by_kind.entry(kind.clone()).or_insert(0.0) += amount;
        if kind != "loss-of-earnings" && kind != "expenses" {
            if let Ok(month) = date.get(5..7).unwrap_or("00").parse::<usize>() {
                if (1..=12).contains(&month) {
                    entry.months[month - 1] += amount;
                }
            }
        }
    }

    let mut out: Vec<Value> = by_person
        .into_iter()
        .map(|(person_id, acc)| {
            let by_kind: serde_json::Map<String, Value> = acc
                .by_kind
                .into_iter()
                .map(|(k, v)| (k, json!(round2(v))))
                .collect();
            let total = round2(by_kind.values().filter_map(|v| v.as_f64()).sum());
            let taxable = acc.months.iter().sum::<f64>();
            let months_above: Vec<usize> = acc
                .months
                .iter()
                .enumerate()
                .filter_map(|(i, v)| (*v > tax_free_month).then_some(i + 1))
                .collect();
            json!({
                "personId": person_id,
                "name": acc.name,
                "byKind": by_kind,
                "total": total,
                "monthsAbove": months_above,
                "aboveYear": taxable > tax_free_year,
            })
        })
        .collect();
    // Nest `localeCompare` (ICU) on the name.
    out.sort_by(|a, b| {
        forga_core::collation::locale_compare(
            a.get("name").and_then(|v| v.as_str()).unwrap_or(""),
            b.get("name").and_then(|v| v.as_str()).unwrap_or(""),
        )
    });
    Ok(Json(json!(out)))
}

/// "Meine Entschädigung": own items of a year (Nest `GET compensation/me`).
async fn me(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<YearQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, "compensation.self").await?;
    let person_id = user
        .person_id
        .as_deref()
        .ok_or_else(|| ForgaError::new(axum::http::StatusCode::NOT_FOUND, "compensation.noPerson"))?;
    let year = q.year.unwrap_or_else(|| Utc::now().with_timezone(&chrono_tz::Europe::Berlin).year());
    let from = format!("{year}-01-01");
    let to = format!("{year}-12-31");
    let sql = format!(
        "{ITEM_SELECT} where i.person_id = $1 and i.date >= $2 and i.date <= $3
         order by i.date desc, i.id desc"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(person_id)
        .bind(&from)
        .bind(&to)
        .fetch_all(&auth.db.pool)
        .await?;
    let items: Vec<_> = rows.iter().map(item_rec).collect();

    // Resolve manual payouts / paid status from the run rows once.
    let run_ids: Vec<Uuid> = items.iter().filter_map(|i| i.run_id).collect::<std::collections::HashSet<_>>().into_iter().collect();
    let run_meta: HashMap<Uuid, (String, Value)> = if run_ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query("select id, status, manual_payouts from compensation.run where id = any($1)")
            .bind(&run_ids)
            .fetch_all(&auth.db.pool)
            .await?
            .into_iter()
            .map(|r| {
                (
                    r.get::<Uuid, _>("id"),
                    (
                        r.get::<String, _>("status"),
                        if r.get::<Value, _>("manual_payouts").is_null() {
                            json!([])
                        } else {
                            r.get("manual_payouts")
                        },
                    ),
                )
            })
            .collect()
    };

    let mut rows_out = Vec::new();
    for item in &items {
        let state = if !is_locked(item) {
            "open"
        } else if let Some(run_id) = item.run_id {
            let (status, manuals) = run_meta.get(&run_id).cloned().unwrap_or_else(|| ("closed".into(), json!([])));
            let other: Vec<Value> = manuals
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| {
                    p.get("personIds")
                        .and_then(Value::as_array)
                        .map(|ids| ids.iter().any(|id| id.as_str() == Some(person_id)))
                        .unwrap_or(false)
                })
                .cloned()
                .collect();
            if !other.is_empty() {
                if other.iter().all(|p| p.get("paidAt").is_some_and(|v| !v.is_null())) {
                    "paid-out"
                } else {
                    "settled"
                }
            } else if status == "paid" {
                "paid-out"
            } else {
                "settled"
            }
        } else {
            "open"
        };
        let mut dto = item_dto(item);
        if let Some(obj) = dto.as_object_mut() {
            obj.insert("state".into(), json!(state));
        }
        rows_out.push((state, item.amount.unwrap_or(0.0), dto));
    }

    let total = |state: &str| {
        round2(
            rows_out
                .iter()
                .filter(|(s, _, _)| *s == state)
                .map(|(_, a, _)| *a)
                .sum(),
        )
    };
    Ok(Json(json!({
        "year": year,
        "items": rows_out.iter().map(|(_, _, d)| d.clone()).collect::<Vec<_>>(),
        "open": total("open"),
        "settled": total("settled"),
        "paid": total("paid-out"),
    })))
}
