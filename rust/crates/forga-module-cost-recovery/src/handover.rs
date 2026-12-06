//! Treasury handover export (Nest `TreasuryHandover`).

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::auth::AuthState;
use forga_core::documents::{self, StyledSheet, XLSX_CONTENT_TYPE};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::calculation::{round2, total_of};
use crate::reads::{fetch_notices, notice_matches, NoticeFilter as ListNoticeFilter};
use crate::settings::{load_config, Config};
use crate::write::{audit, READ, WRITE};

const NOTICE: &str = "cost_recovery.notice";

const IN_EFFECT: &[&str] = &["issued", "handed-over", "objection", "paid"];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/cost-recovery/export", get(export))
        .route("/api/cost-recovery/export/hand-over", post(export_and_hand_over))
        .with_state(auth)
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct NoticeFilter {
    status: Option<String>,
    year: Option<i32>,
    q: Option<String>,
    overdue: Option<String>,
    refund: Option<String>,
    ids: Option<String>,
}

#[derive(Clone)]
struct NoticeRow {
    id: Uuid,
    number: String,
    dispatch_number: String,
    alarm_keyword: String,
    location: String,
    cash_reference: String,
    status: String,
    debtors: Value,
    positions: Value,
    payments: Value,
    reminders: Value,
    due_on: Option<String>,
    issued_at: Option<DateTime<Utc>>,
    handed_over_at: Option<DateTime<Utc>>,
    change_reported_at: Option<DateTime<Utc>>,
    amends_id: Option<String>,
}

fn berlin_date(at: DateTime<Utc>) -> String {
    at.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

fn berlin_today() -> String {
    Utc::now().with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

fn to_list_filter(filter: &NoticeFilter) -> ListNoticeFilter {
    ListNoticeFilter {
        status: filter.status.clone(),
        year: filter.year,
        q: filter.q.clone(),
        overdue: filter.overdue.clone(),
        refund: filter.refund.clone(),
        ids: filter.ids.clone(),
    }
}

fn csv_cell(v: &str) -> String {
    if let Ok(n) = v.parse::<f64>() {
        // numeric cells already formatted with comma below
        let _ = n;
    }
    if v.contains(';') || v.contains('"') || v.contains('\n') {
        format!("\"{}\"", v.replace('"', "\"\""))
    } else {
        v.to_string()
    }
}

fn csv_number(value: f64) -> String {
    format!("{:.2}", round2(value)).replace('.', ",")
}

async fn find_notices(pool: &PgPool, filter: &NoticeFilter) -> ApiResult<Vec<NoticeRow>> {
    let list_filter = to_list_filter(filter);
    let rows = fetch_notices(pool, &list_filter).await?;
    let today = berlin_today();
    Ok(rows
        .iter()
        .filter(|r| notice_matches(r, &list_filter, &today))
        .map(|r| NoticeRow {
            id: r.get("id"),
            number: r.get("number"),
            dispatch_number: r.get("dispatch_number"),
            alarm_keyword: r.get("alarm_keyword"),
            location: r.get("location"),
            cash_reference: r.get("cash_reference"),
            status: r.get("status"),
            debtors: r.get("debtors"),
            positions: r.get("positions"),
            payments: r.get("payments"),
            reminders: r.get("reminders"),
            due_on: r.get("due_on"),
            issued_at: r.get("issued_at"),
            handed_over_at: r.get("handed_over_at"),
            change_reported_at: r.get("change_reported_at"),
            amends_id: r.get("amends_id"),
        })
        .collect())
}

struct ExportRow {
    notice: NoticeRow,
    kind: &'static str,
    reference: String,
    delta: Option<f64>,
}

async fn rows_of(pool: &PgPool, notices: Vec<NoticeRow>) -> ApiResult<Vec<ExportRow>> {
    let original_ids: Vec<Uuid> = notices
        .iter()
        .filter_map(|n| n.amends_id.as_deref().and_then(|s| Uuid::parse_str(s).ok()))
        .collect();
    let mut originals: std::collections::HashMap<Uuid, NoticeRow> = std::collections::HashMap::new();
    if !original_ids.is_empty() {
        for id in original_ids {
            let found = find_notices(
                pool,
                &NoticeFilter {
                    ids: Some(id.to_string()),
                    ..Default::default()
                },
            )
            .await?;
            if let Some(n) = found.into_iter().next() {
                originals.insert(id, n);
            }
        }
    }

    let mut out = Vec::new();
    for n in notices {
        let original = n
            .amends_id
            .as_deref()
            .and_then(|s| Uuid::parse_str(s).ok())
            .and_then(|id| originals.get(&id));
        if n.status == "cancelled" {
            if n.handed_over_at.is_some() {
                out.push(ExportRow {
                    delta: Some(-total_of(&n.positions)),
                    notice: n,
                    kind: "Aufhebung",
                    reference: String::new(),
                });
            } else if original.is_some_and(|o| o.handed_over_at.is_some()) {
                let orig = original.unwrap();
                out.push(ExportRow {
                    delta: Some(-total_of(&orig.positions)),
                    reference: orig.number.clone(),
                    notice: n,
                    kind: "Aufhebung",
                });
            }
            continue;
        }
        if n.issued_at.is_none() || !IN_EFFECT.contains(&n.status.as_str()) {
            continue;
        }
        if original.is_some_and(|o| o.handed_over_at.is_some()) {
            let orig = original.unwrap();
            out.push(ExportRow {
                delta: Some(round2(total_of(&n.positions) - total_of(&orig.positions))),
                reference: orig.number.clone(),
                notice: n,
                kind: "Änderung",
            });
        } else {
            out.push(ExportRow {
                notice: n,
                kind: "Sollstellung",
                reference: String::new(),
                delta: None,
            });
        }
    }
    out.sort_by(|a, b| a.notice.number.cmp(&b.notice.number));
    Ok(out)
}

async fn pending(pool: &PgPool, filter: &NoticeFilter) -> ApiResult<Vec<NoticeRow>> {
    let in_effect = find_notices(
        pool,
        &NoticeFilter {
            status: Some(IN_EFFECT.join(",")),
            year: filter.year,
            q: filter.q.clone(),
            overdue: filter.overdue.clone(),
            refund: filter.refund.clone(),
            ids: filter.ids.clone(),
        },
    )
    .await?
    .into_iter()
    .filter(|n| n.issued_at.is_some() && n.handed_over_at.is_none())
    .collect::<Vec<_>>();
    let cancelled = find_notices(
        pool,
        &NoticeFilter {
            status: Some("cancelled".into()),
            year: filter.year,
            q: filter.q.clone(),
            overdue: filter.overdue.clone(),
            refund: filter.refund.clone(),
            ids: filter.ids.clone(),
        },
    )
    .await?
    .into_iter()
    .filter(|n| n.change_reported_at.is_none())
    .collect::<Vec<_>>();
    Ok([in_effect, cancelled].concat())
}

fn column_value(col: &str, n: &NoticeRow, config: &Config) -> String {
    match col {
        "number" => n.number.clone(),
        "cashReference" => n.cash_reference.clone(),
        "debtors" => n
            .debtors
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|d| d.get("name").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .unwrap_or_default(),
        "address" => n
            .debtors
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|d| {
                        let street = d.get("street").and_then(Value::as_str).unwrap_or("").to_string();
                        let city_line = format!(
                            "{} {}",
                            d.get("postalCode").and_then(Value::as_str).unwrap_or(""),
                            d.get("city").and_then(Value::as_str).unwrap_or("")
                        )
                        .trim()
                        .to_string();
                        [street, city_line]
                            .into_iter()
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .unwrap_or_default(),
        "amount" => csv_number(total_of(&n.positions)),
        "dueOn" => n.due_on.clone().unwrap_or_default(),
        "issuedOn" => n.issued_at.map(berlin_date).unwrap_or_default(),
        "budgetAccount" => config.budget_account.clone(),
        "incident" => format!("{} {}", n.dispatch_number, n.alarm_keyword),
        _ => String::new(),
    }
}

fn column_label(col: &str) -> String {
    match col {
        "number" => "Aktenzeichen".into(),
        "cashReference" => "Kassenzeichen".into(),
        "debtors" => "Kostenschuldner".into(),
        "address" => "Anschrift".into(),
        "amount" => "Betrag (€)".into(),
        "dueOn" => "Fällig am".into(),
        "issuedOn" => "Erlassen am".into(),
        "budgetAccount" => "Haushaltsstelle".into(),
        "incident" => "Einsatz".into(),
        other => other.to_string(),
    }
}

fn column_width(col: &str) -> f64 {
    match col {
        "number" | "cashReference" | "budgetAccount" => 16.0,
        "debtors" => 30.0,
        "address" => 40.0,
        "amount" | "dueOn" | "issuedOn" => 12.0,
        "incident" => 22.0,
        _ => 14.0,
    }
}

fn build_file(config: &Config, rows: &[ExportRow]) -> ApiResult<(String, &'static str, Vec<u8>)> {
    let date = berlin_today();
    let mut header: Vec<String> = config
        .handover
        .columns
        .iter()
        .map(|c| column_label(c).to_string())
        .collect();
    header.extend(["Vorgang".into(), "Bezug".into(), "Differenz (€)".into()]);

    let values: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            let mut row: Vec<String> = config
                .handover
                .columns
                .iter()
                .map(|c| column_value(c, &r.notice, config))
                .collect();
            row.push(r.kind.into());
            row.push(r.reference.clone());
            row.push(r.delta.map(csv_number).unwrap_or_default());
            row
        })
        .collect();

    if config.handover.format == "csv" {
        let mut body = String::from("\u{FEFF}");
        body.push_str(
            &std::iter::once(header.as_slice())
                .chain(values.iter().map(|r| r.as_slice()))
                .map(|r| r.iter().map(|c| csv_cell(c)).collect::<Vec<_>>().join(";"))
                .collect::<Vec<_>>()
                .join("\r\n"),
        );
        body.push_str("\r\n");
        return Ok((
            format!("Kostenersatz_Sollstellung_{date}.csv"),
            "text/csv; charset=utf-8",
            body.into_bytes(),
        ));
    }

    let mut widths: Vec<f64> = config.handover.columns.iter().map(|c| column_width(c)).collect();
    widths.extend([14.0, 18.0, 14.0]);
    let bytes = documents::render_styled_workbook(&[StyledSheet {
        name: "Sollstellung".into(),
        title: "Kostenbescheide – Übergabe an die Kämmerei".into(),
        subtitle: format!("{} · {date}", config.authority),
        headers: header,
        rows: values,
        widths,
        purpose: None,
        footer: None, numeric: Vec::new() }])
    .map_err(|_| ForgaError::bad_request("cost-recovery.exportFailed"))?;
    Ok((
        format!("Kostenersatz_Sollstellung_{date}.xlsx"),
        XLSX_CONTENT_TYPE,
        bytes,
    ))
}

fn send_file(filename: &str, content_type: &str, body: Vec<u8>, handed_over: i64, changes: i64) -> Response {
    let mut response = Response::new(Body::from(body));
    let headers = response.headers_mut();
    if let Ok(v) = HeaderValue::from_str(content_type) {
        headers.insert(header::CONTENT_TYPE, v);
    }
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, v);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(v) = HeaderValue::from_str(&handed_over.to_string()) {
        headers.insert("x-handed-over", v);
    }
    if let Ok(v) = HeaderValue::from_str(&changes.to_string()) {
        headers.insert("x-changes", v);
    }
    response
}

async fn export_file(
    auth: &AuthState,
    user: &forga_core::auth::AuthedUser,
    filter: NoticeFilter,
    mark: bool,
) -> ApiResult<Response> {
    let config = load_config(&auth.db.pool).await?;
    let pending_mode = mark || (filter.status.is_none() && filter.ids.is_none());
    let selected = if pending_mode {
        pending(&auth.db.pool, &filter).await?
    } else {
        find_notices(&auth.db.pool, &filter).await?
    };
    let rows = rows_of(&auth.db.pool, selected).await?;
    let (filename, content_type, body) = build_file(&config, &rows)?;
    let mut handed_over = 0i64;
    let mut changes = 0i64;
    if mark {
        // Nest `TreasuryHandover.export(…, mark)`: mutate + `em.flush()` (HistorySubscriber) + audit.
        let actor = HistoryActor::from(user);
        let mut tx = auth.db.pool.begin().await?;
        let now = Utc::now();
        for row in &rows {
            let before = history::load_fields(&mut *tx, NOTICE, row.notice.id, &[], &["pdf"])
                .await?
                .unwrap_or_default();
            if row.kind == "Aufhebung" {
                sqlx::query("update cost_recovery.notice set change_reported_at = $2 where id = $1")
                    .bind(row.notice.id)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                changes += 1;
            } else {
                sqlx::query(
                    r#"update cost_recovery.notice
                       set handed_over_at = $2,
                           status = case when status = 'issued' then 'handed-over' else status end
                       where id = $1"#,
                )
                .bind(row.notice.id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                if row.kind == "Sollstellung" {
                    handed_over += 1;
                } else {
                    changes += 1;
                }
            }
            if history::record_updated_skipping(
                &mut *tx,
                &actor,
                NOTICE,
                row.notice.id,
                None,
                &before,
                &[],
                &["pdf"],
            )
            .await?
            {
                history::bump_version(&mut *tx, NOTICE, row.notice.id).await?;
            }
        }
        tx.commit().await?;
        let numbers: Vec<String> = rows.iter().map(|r| r.notice.number.clone()).collect();
        audit(
            &auth.db.pool,
            user,
            "cost-recovery.handover-exported",
            json!({ "handedOver": handed_over, "changes": changes, "numbers": numbers }),
        )
        .await?;
    }
    Ok(send_file(&filename, content_type, body, handed_over, changes))
}

async fn export(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(filter): Query<NoticeFilter>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    export_file(&auth, &user, filter, false).await
}

async fn export_and_hand_over(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(filter): Query<NoticeFilter>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, WRITE).await?;
    let mut response = export_file(&auth, &user, filter, true).await?;
    *response.status_mut() = StatusCode::OK;
    Ok(response)
}
