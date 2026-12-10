//! Treasury handover export (Nest `TreasuryHandover`).

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use axum_extra::extract::CookieJar;
use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::auth::AuthState;
use forga_core::export_profiles::{self as engine, Cell, Profile, Row};
use forga_core::settings_defaults::{COST_EXPORT_LOOKUP_KEYS, COST_EXPORT_PLACEHOLDERS, COST_EXPORT_SOURCES};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{PgPool, Row as _};
use uuid::Uuid;

use crate::calculation::{round2, total_of};
use crate::reads::{fetch_notices, notice_matches, NoticeFilter as ListNoticeFilter};
use crate::settings::{load_config, Config};
use crate::write::{audit, READ, WRITE};

const NOTICE: &str = "cost_recovery.notice";

const PREVIEW_ROWS: usize = 20;
const SETTINGS_MANAGE: &str = "cost-recovery.settings.manage";
const CORE_SETTINGS_MANAGE: &str = "core.settings.manage";

const IN_EFFECT: &[&str] = &["issued", "handed-over", "objection", "paid"];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/cost-recovery/export", get(export))
        .route("/api/cost-recovery/export/hand-over", post(export_and_hand_over))
        .route("/api/cost-recovery/export/preview", get(export_preview))
        .route("/api/cost-recovery/export-profiles", get(list_profiles))
        .route("/api/cost-recovery/export-profiles/preview", post(preview_profile))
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
    /// Key of the export profile; the first profile when missing.
    profile: Option<String>,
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
                    kind: CANCELLATION,
                    reference: String::new(),
                });
            } else if original.is_some_and(|o| o.handed_over_at.is_some()) {
                let orig = original.unwrap();
                out.push(ExportRow {
                    delta: Some(-total_of(&orig.positions)),
                    reference: orig.number.clone(),
                    notice: n,
                    kind: CANCELLATION,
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
                kind: AMENDMENT,
            });
        } else {
            out.push(ExportRow {
                notice: n,
                kind: RECEIVABLE,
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
            ..Default::default()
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
            ..Default::default()
        },
    )
    .await?
    .into_iter()
    .filter(|n| n.change_reported_at.is_none())
    .collect::<Vec<_>>();
    Ok([in_effect, cancelled].concat())
}

/// Kind of an entry of the file, as `{kind}`, the column `kind` and the lookup key `kind`.
const RECEIVABLE: &str = "receivable";
const AMENDMENT: &str = "amendment";
const CANCELLATION: &str = "cancellation";

fn kind_label(kind: &str, de: bool) -> &'static str {
    match (kind, de) {
        (RECEIVABLE, true) => "Sollstellung",
        (RECEIVABLE, false) => "Receivable",
        (AMENDMENT, true) => "Änderung",
        (AMENDMENT, false) => "Amendment",
        (_, true) => "Aufhebung",
        (_, false) => "Cancellation",
    }
}

fn debtor_names(debtors: &Value) -> String {
    debtors
        .as_array()
        .map(|a| a.iter().filter_map(|d| d.get("name").and_then(Value::as_str)).collect::<Vec<_>>().join("; "))
        .unwrap_or_default()
}

fn debtor_addresses(debtors: &Value) -> String {
    debtors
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
                    [street, city_line].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ")
                })
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("; ")
        })
        .unwrap_or_default()
}

fn parse_day(value: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()
}

struct Options {
    language: String,
}

fn options_of(profile: &Profile) -> Options {
    Options { language: profile.options.get("language").and_then(Value::as_str).unwrap_or("de").to_string() }
}

fn date_cell(value: Option<NaiveDate>) -> Cell {
    value.map(Cell::Date).unwrap_or_else(|| Cell::Text(String::new()))
}

/// Row of the file for an entry; the amounts are those of the notice, a difference only for amendments and cancellations.
fn export_row(r: &ExportRow, config: &Config, de: bool) -> Row {
    let n = &r.notice;
    let amount = total_of(&n.positions);
    let incident = format!("{} {}", n.dispatch_number, n.alarm_keyword).trim().to_string();
    let debtors = debtor_names(&n.debtors);
    let issued = n.issued_at.map(berlin_date);
    let year = issued.as_deref().map(|d| d[..4].to_string()).unwrap_or_default();
    let mut row = Row::default();
    let c = &mut row.cells;
    c.insert("number".into(), Cell::Text(n.number.clone()));
    c.insert("cashReference".into(), Cell::Text(n.cash_reference.clone()));
    c.insert("debtors".into(), Cell::Text(debtors.clone()));
    c.insert("address".into(), Cell::Text(debtor_addresses(&n.debtors)));
    c.insert("amount".into(), Cell::Amount(round2(amount)));
    c.insert("amountCents".into(), Cell::Int((round2(amount) * 100.0).round() as i64));
    c.insert("dueDate".into(), date_cell(n.due_on.as_deref().and_then(parse_day)));
    c.insert("issuedDate".into(), date_cell(issued.as_deref().and_then(parse_day)));
    c.insert("budgetAccount".into(), Cell::Text(config.budget_account.clone()));
    c.insert("incident".into(), Cell::Text(incident.clone()));
    c.insert("dispatchNumber".into(), Cell::Text(n.dispatch_number.clone()));
    c.insert("kind".into(), Cell::Text(kind_label(r.kind, de).into()));
    c.insert("reference".into(), Cell::Text(r.reference.clone()));
    c.insert("difference".into(), r.delta.map(|d| Cell::Amount(round2(d))).unwrap_or_else(|| Cell::Text(String::new())));
    let p = &mut row.placeholders;
    p.insert("number".into(), n.number.clone());
    p.insert("cashReference".into(), n.cash_reference.clone());
    p.insert("year".into(), year);
    p.insert("kind".into(), kind_label(r.kind, de).into());
    p.insert("incident".into(), incident);
    p.insert("dispatchNumber".into(), n.dispatch_number.clone());
    p.insert("debtor".into(), debtors);
    p.insert("budgetAccount".into(), config.budget_account.clone());
    p.insert("reference".into(), r.reference.clone());
    row.lookup.insert("kind".into(), r.kind.into());
    row
}

/// Made-up rows for the preview of an unsaved profile in the settings (never real debtors).
fn sample_rows(profile: &Profile, config: &Config) -> Vec<Row> {
    let de = options_of(profile).language != "en";
    let notice = |number: &str, name: &str, kind: &'static str, reference: &str, delta: Option<f64>, price: f64| ExportRow {
        notice: NoticeRow {
            id: Uuid::nil(),
            number: number.into(),
            dispatch_number: "2026-0123".into(),
            alarm_keyword: "F2 Wohnungsbrand".into(),
            location: "Musterstadt".into(),
            cash_reference: "4711000123".into(),
            status: "issued".into(),
            debtors: json!([{ "name": name, "street": "Musterweg 1", "postalCode": "12345", "city": "Musterstadt" }]),
            positions: json!([{ "kind": "vehicle", "amount": price }]),
            payments: json!([]),
            reminders: json!([]),
            due_on: Some("2026-08-15".into()),
            issued_at: DateTime::parse_from_rfc3339("2026-07-15T10:00:00Z").ok().map(|d| d.with_timezone(&Utc)),
            handed_over_at: None,
            change_reported_at: None,
            amends_id: None,
        },
        kind,
        reference: reference.into(),
        delta,
    };
    [
        notice("KE-2026-001", "Erika Mustermann", RECEIVABLE, "", None, 320.0),
        notice("KE-2026-002", "Max Beispiel", AMENDMENT, "KE-2026-001", Some(-40.0), 280.0),
        notice("KE-2026-003", "Beispiel GmbH", CANCELLATION, "", Some(-150.0), 150.0),
    ]
    .iter()
    .map(|r| export_row(r, config, de))
    .collect()
}

fn export_failed(e: engine::ExportError) -> ForgaError {
    match e {
        engine::ExportError::Unmappable { character, column, row } => {
            ForgaError::new(StatusCode::UNPROCESSABLE_ENTITY, "cost-recovery.exportCharacterUnsupported")
                .with_params(json!({ "character": character.to_string(), "column": column, "row": row }))
        }
        _ => ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "cost-recovery.exportFailed"),
    }
}

fn pick_profile(profiles: &[Profile], key: Option<&str>) -> ApiResult<Profile> {
    let found = match key {
        Some(key) if !key.is_empty() => profiles.iter().find(|p| p.key == key),
        _ => profiles.first(),
    };
    found.cloned().ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "cost-recovery.exportProfileUnknown"))
}

/// File of the rows in the format of the profile.
fn build_file(profile: &Profile, rows: &[Row]) -> ApiResult<(String, &'static str, Vec<u8>)> {
    let encoded = engine::render_file(profile, COST_EXPORT_SOURCES, rows).map_err(export_failed)?;
    Ok((format!("Kostenersatz_Sollstellung_{}.{}", berlin_today(), encoded.extension), encoded.content_type, encoded.bytes))
}

fn json_response(value: Value) -> Response {
    let mut response = Response::new(Body::from(value.to_string()));
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

fn preview_json(profile: &Profile, rows: &[Row], entries: &[ExportRow], sample: &str) -> ApiResult<Value> {
    let table = engine::render(profile, COST_EXPORT_SOURCES, rows).map_err(export_failed)?;
    let unsupported = engine::unmappable(profile, &table);
    let count = |kind: &str| entries.iter().filter(|e| e.kind == kind).count();
    Ok(json!({
        "columns": table.headers,
        "rows": table.rows.iter().take(PREVIEW_ROWS).map(|r| r.iter().map(|c| c.text.clone()).collect::<Vec<_>>()).collect::<Vec<_>>(),
        "rowCount": table.rows.len(),
        "receivables": count(RECEIVABLE),
        "changes": count(AMENDMENT),
        "cancellations": count(CANCELLATION),
        "sample": sample,
        "unsupportedCharacters": unsupported.iter().map(|(c, column, _)| json!({ "character": c.to_string(), "column": column })).collect::<Vec<_>>(),
    }))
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
    let entries = rows_of(&auth.db.pool, selected).await?;
    let profile = pick_profile(&config.export_profiles, filter.profile.as_deref())?;
    let de = options_of(&profile).language != "en";
    let table: Vec<Row> = entries.iter().map(|r| export_row(r, &config, de)).collect();
    let rows = entries;
    let (filename, content_type, body) = build_file(&profile, &table)?;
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
            if row.kind == CANCELLATION {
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
                if row.kind == RECEIVABLE {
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
    if !mark {
        audit(
            &auth.db.pool,
            user,
            "cost-recovery.handover-downloaded",
            json!({ "profile": profile.key, "rows": rows.len(), "numbers": rows.iter().map(|r| r.notice.number.clone()).collect::<Vec<_>>() }),
        )
        .await?;
    }
    Ok(send_file(&filename, content_type, body, handed_over, changes))
}

async fn list_profiles(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let config = load_config(&auth.db.pool).await?;
    let list: Vec<Value> =
        config.export_profiles.iter().map(|p| json!({ "key": p.key, "name": p.name, "kind": p.format.kind })).collect();
    Ok(json_response(json!(list)))
}

async fn export_preview(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(filter): Query<NoticeFilter>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let config = load_config(&auth.db.pool).await?;
    let profile = pick_profile(&config.export_profiles, filter.profile.as_deref())?;
    let pending_mode = filter.status.is_none() && filter.ids.is_none();
    let selected = if pending_mode { pending(&auth.db.pool, &filter).await? } else { find_notices(&auth.db.pool, &filter).await? };
    let entries = rows_of(&auth.db.pool, selected).await?;
    let de = options_of(&profile).language != "en";
    let rows: Vec<Row> = entries.iter().map(|r| export_row(r, &config, de)).collect();
    Ok(json_response(preview_json(&profile, &rows, &entries, "notices")?))
}

#[derive(Deserialize)]
struct PreviewBody {
    profile: Value,
}

/// Preview of an unsaved profile in the settings: made-up rows only, so the permission for the settings is enough.
async fn preview_profile(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<PreviewBody>,
) -> ApiResult<Response> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    if !AuthState::can(&user, SETTINGS_MANAGE) && !AuthState::can(&user, CORE_SETTINGS_MANAGE) {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden"));
    }
    let mut issues = Vec::new();
    engine::validate_profiles(&json!([body.profile]), COST_EXPORT_SOURCES, COST_EXPORT_LOOKUP_KEYS, COST_EXPORT_PLACEHOLDERS, "profile", &mut issues);
    if !issues.is_empty() {
        return Err(forga_core::error::validation_failed(Value::Array(issues)));
    }
    let profile: Profile =
        serde_json::from_value(body.profile).map_err(|_| ForgaError::bad_request("cost-recovery.exportProfileInvalid"))?;
    let config = load_config(&auth.db.pool).await?;
    let rows = sample_rows(&profile, &config);
    Ok(json_response(preview_json(&profile, &rows, &[], "synthetic")?))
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
