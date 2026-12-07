//! Item ops beyond basic CRUD: get/status/retire/labels, inspections, bulk, me, usage
//! (Nest `ItemsController` remainder).

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, SecondsFormat, Utc};
use forga_core::access::can_in;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::events::{self, names, EventContext};
use forga_core::guard::{require_csrf_for, require_user};
use forga_core::history::{self, HistoryActor, HistoryParent};
use forga_core::validate::{berlin_today, check_date, invalid, parse_body, parse_uuid, text};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::due::add_months;
use crate::resolve::{
    bad, breathing_categories, forbidden, inspections_from_keys, is_breathing, load_catalog_conn, may, not_found,
    qualification_warning, require_may, resolve_keys, type_inspection_keys_conn, visible_depts, Action, DEFECT,
    INSPECTION, ITEM, READ, REPORT_DEFECTS, BREATHING_WRITE, WRITE, EARLIEST, INSPECT, TRIGGER,
};

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/equipment/items/{id}", get(get_item))
        .route("/api/equipment/items/{id}/incidents", get(item_incidents))
        .route("/api/equipment/items/{id}/status", put(change_status))
        .route("/api/equipment/items/{id}/retire", post(retire))
        .route("/api/equipment/items/labels/printed", post(labels_printed))
        .route("/api/equipment/items/{id}/inspections", get(list_inspections).post(inspect))
        .route("/api/equipment/items/{id}/trigger", post(trigger))
        .route("/api/equipment/inspections/bulk/recent", get(recent_bulk))
        .route("/api/equipment/inspections/bulk", post(bulk_inspect))
        .route("/api/equipment/inspections/{id}", put(correct_inspection))
        .route("/api/equipment/inspections/{id}/cancel", post(cancel_inspection))
        .route("/api/equipment/me/items", get(me_items))
        .route("/api/equipment/me/defects", get(me_defects))
        .route("/api/equipment/reports/{report_id}/usage", get(report_usage).put(set_report_usage))
        .route("/api/equipment/sessions/{session_id}/usage", get(session_usage).put(set_session_usage))
        .with_state(auth)
}

type Reply = ApiResult<(StatusCode, Json<Value>)>;

async fn session(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    Ok(user)
}

async fn require_session_user(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    require_user(auth, jar, headers).await
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn check_dates(date: &str, next_due_on: Option<&str>, purchased_on: Option<&str>) -> ApiResult<()> {
    if date > berlin_today().as_str() {
        return Err(bad("equipment.inspectionInFuture", json!({ "date": date })));
    }
    if date < EARLIEST {
        return Err(bad("equipment.dateTooEarly", json!({ "date": date })));
    }
    if let Some(purchased) = purchased_on {
        if date < purchased {
            return Err(bad("equipment.inspectionBeforePurchase", json!({ "date": date, "purchasedOn": purchased })));
        }
    }
    if let Some(next) = next_due_on {
        if next <= date {
            return Err(bad("equipment.nextDueNotAfterDate", json!({ "date": date, "nextDueOn": next })));
        }
    }
    Ok(())
}

async fn load_item(conn: &mut PgConnection, id: Uuid, user: &AuthedUser) -> ApiResult<sqlx::postgres::PgRow> {
    let row = sqlx::query(
        r#"select id, inventory_number, name, type_key, category_key, department_id, status, purchased_on,
                  inspection_keys, interval_overrides, triggered, version, station_id, vehicle_id, location,
                  loading_place
           from equipment.item where id = $1"#,
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(not_found)?;
    let dept: String = row.get("department_id");
    if !(can_in(user, READ, &dept) || can_in(user, REPORT_DEFECTS, &dept)) {
        return Err(not_found());
    }
    Ok(row)
}

async fn get_item(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_session_user(&auth, &jar, &headers).await?;
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let mut conn = auth.db.pool.acquire().await?;
    let row = load_item(&mut conn, id, &user).await?;
    let dept: String = row.get("department_id");
    let dto = crate::item_dtos(&auth, Some(&[id])).await?.into_iter().next().ok_or_else(not_found)?;
    if can_in(&user, READ, &dept) {
        return Ok(Json(dto));
    }
    Ok(Json(json!({
        "id": dto.get("id"),
        "inventoryNumber": dto.get("inventoryNumber"),
        "name": dto.get("name"),
        "departmentId": dto.get("departmentId"),
        "status": dto.get("status"),
        "blocked": dto.get("blocked"),
        "reportOnly": true,
    })))
}

async fn item_incidents(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_session_user(&auth, &jar, &headers).await?;
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let mut conn = auth.db.pool.acquire().await?;
    let row = load_item(&mut conn, id, &user).await?;
    let dept: String = row.get("department_id");
    if !can_in(&user, READ, &dept) {
        return Err(forbidden(&[READ]));
    }
    let rows = sqlx::query(
        r#"select u.report_id, u.quantity, u.inspect_after,
                  r.number as report_number, r.incident_id,
                  i.dispatch_number, i.alarm_keyword, i.alarmed_at, i.location
           from equipment.usage u
           join incidents.report r on r.id::text = u.report_id
           join incidents.incident i on i.id = r.incident_id
           where u.item_id = $1 and u.source = 'incidents'
           order by i.alarmed_at desc"#,
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await
    .unwrap_or_else(forga_core::error::log_default);
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let loc: Value = r.get("location");
            let location = location_text(&loc);
            let alarmed: DateTime<Utc> = r.get("alarmed_at");
            json!({
                "reportId": r.get::<String, _>("report_id"),
                "reportNumber": r.get::<String, _>("report_number"),
                "incidentId": r.get::<Uuid, _>("incident_id").to_string(),
                "dispatchNumber": r.get::<String, _>("dispatch_number"),
                "alarmKeyword": r.get::<String, _>("alarm_keyword"),
                "alarmedAt": iso(alarmed),
                "location": location,
                "quantity": r.get::<i32, _>("quantity"),
                "inspectAfter": r.get::<bool, _>("inspect_after"),
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

fn location_text(loc: &Value) -> String {
    let street = [loc.get("street").and_then(Value::as_str), loc.get("houseNumber").and_then(Value::as_str)]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let city = [loc.get("postalCode").and_then(Value::as_str), loc.get("city").and_then(Value::as_str)]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let district = loc.get("district").and_then(Value::as_str).unwrap_or("");
    [street.as_str(), city.as_str(), district]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Deserialize)]
struct StatusBody {
    status: String,
}

async fn change_status(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let body: StatusBody = parse_body(body)?;
    if !["ready", "in-inspection", "defective", "in-repair"].contains(&body.status.as_str()) {
        return Err(invalid("status", "Invalid option"));
    }
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let row = load_item(&mut tx, id, &user).await?;
    let dept: String = row.get("department_id");
    let category: String = row.get("category_key");
    let current: String = row.get("status");
    require_may(&user, Action::Write, &dept, is_breathing(&mut tx, &category).await?)?;
    if current == "retired" {
        return Err(ForgaError::conflict("equipment.retired"));
    }
    let previous = current.clone();
    // Nest `changeStatus` always assigns + flushes + publishes, even when `previous === status`.
    if previous != body.status {
        let before = history::load_fields(&mut tx, ITEM, id, &[], &[]).await?.unwrap_or_default();
        sqlx::query("update equipment.item set status = $2 where id = $1")
            .bind(id)
            .bind(&body.status)
            .execute(&mut *tx)
            .await?;
        if history::record_updated(&mut tx, &actor, ITEM, id, None, &before, &[]).await? {
            history::bump_version(&mut tx, ITEM, id).await?;
        }
    }
    tx.commit().await?;
    events::publish(
        &EventContext::from(&auth),
        names::EQUIPMENT_ITEM_STATUS_CHANGED,
        json!({ "itemId": id.to_string(), "previous": previous, "status": body.status }),
    )
    .await;
    let dto = crate::item_dtos(&auth, Some(&[id])).await?.into_iter().next().ok_or_else(not_found)?;
    Ok((StatusCode::OK, Json(dto)))
}

#[derive(Deserialize)]
struct RetireBody {
    date: String,
    reason: String,
    #[serde(default)]
    disposition: String,
}

async fn retire(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let body: RetireBody = parse_body(body)?;
    check_date("date", &body.date)?;
    let reason = text("reason", &body.reason, usize::MAX)?;
    if reason.is_empty() {
        return Err(invalid("reason", "Too small: expected string to have >=1 characters"));
    }
    let disposition = text("disposition", &body.disposition, usize::MAX)?;
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let row = load_item(&mut tx, id, &user).await?;
    let dept: String = row.get("department_id");
    let category: String = row.get("category_key");
    let previous: String = row.get("status");
    require_may(&user, Action::Write, &dept, is_breathing(&mut tx, &category).await?)?;
    let retirement = json!({ "date": body.date, "reason": reason, "disposition": disposition });
    let before = history::load_fields(&mut tx, ITEM, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query("update equipment.item set status = 'retired', retirement = $2 where id = $1")
        .bind(id)
        .bind(&retirement)
        .execute(&mut *tx)
        .await?;
    if history::record_updated(&mut tx, &actor, ITEM, id, None, &before, &[]).await? {
        history::bump_version(&mut tx, ITEM, id).await?;
    }
    let open: Vec<Uuid> = sqlx::query_scalar(
        "select id from equipment.defect where item_id = $1 and status in ('reported', 'in-progress')",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    for defect_id in open {
        let before = history::load_fields(&mut tx, DEFECT, defect_id, &[("itemId", "item")], &[])
            .await?
            .unwrap_or_default();
        sqlx::query("update equipment.defect set status = 'retired', resolved_at = now() where id = $1")
            .bind(defect_id)
            .execute(&mut *tx)
            .await?;
        if history::record_updated(&mut tx, &actor, DEFECT, defect_id, Some(HistoryParent::new(ITEM, id)), &before, &[("itemId", "item")])
            .await?
        {
            history::bump_version(&mut tx, DEFECT, defect_id).await?;
        }
    }
    tx.commit().await?;
    if previous != "retired" {
        events::publish(
            &EventContext::from(&auth),
            names::EQUIPMENT_ITEM_STATUS_CHANGED,
            json!({ "itemId": id.to_string(), "previous": previous, "status": "retired" }),
        )
        .await;
    }
    let dto = crate::item_dtos(&auth, Some(&[id])).await?.into_iter().next().ok_or_else(not_found)?;
    Ok((StatusCode::OK, Json(dto)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LabelsBody {
    item_ids: Vec<String>,
}

async fn labels_printed(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let body: LabelsBody = parse_body(body)?;
    if body.item_ids.is_empty() {
        return Err(invalid("itemIds", "Too small: expected array to have >=1 items"));
    }
    let ids: Vec<Uuid> = body
        .item_ids
        .iter()
        .map(|s| Uuid::parse_str(s).map_err(|_| not_found()))
        .collect::<ApiResult<_>>()?;
    if ids.len() != ids.iter().collect::<HashSet<_>>().len() {
        return Err(not_found());
    }
    let breathing = breathing_categories(&auth.db.pool).await?;
    let mut tx = auth.db.pool.begin().await?;
    let rows = sqlx::query("select id, department_id, category_key from equipment.item where id = any($1)")
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await?;
    if rows.len() != ids.len() {
        return Err(not_found());
    }
    for r in &rows {
        let dept: String = r.get("department_id");
        let cat: String = r.get("category_key");
        require_may(&user, Action::Write, &dept, breathing.contains(&cat))?;
    }
    // Nest `labelsPrinted` assigns `labelPrintedAt` + flush → HistorySubscriber on EquipmentItemEntity.
    let actor = HistoryActor::from(&user);
    let now = Utc::now();
    for id in &ids {
        let before = history::load_fields(&mut *tx, ITEM, *id, &[], &[])
            .await?
            .unwrap_or_default();
        sqlx::query("update equipment.item set label_printed_at = $2 where id = $1")
            .bind(id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        if history::record_updated(&mut *tx, &actor, ITEM, *id, None, &before, &[]).await? {
            history::bump_version(&mut *tx, ITEM, *id).await?;
        }
    }
    tx.commit().await?;
    Ok((StatusCode::OK, Json(json!({ "marked": ids.len() }))))
}

fn inspection_dto(r: &sqlx::postgres::PgRow) -> Value {
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "itemId": r.get::<Uuid, _>("item_id").to_string(),
        "inspectionKey": r.get::<String, _>("inspection_key"),
        "date": r.get::<String, _>("date"),
        "inspectorPersonId": r.get::<Option<String>, _>("inspector_person_id"),
        "inspectorCompany": r.get::<String, _>("inspector_company"),
        "result": r.get::<String, _>("result"),
        "checklist": r.get::<Value, _>("checklist"),
        "measurements": r.get::<String, _>("measurements"),
        "nextDueOn": r.get::<Option<String>, _>("next_due_on"),
        "notes": r.get::<String, _>("notes"),
        "recordedBy": r.get::<String, _>("recorded_by"),
        "qualificationWarning": r.get::<bool, _>("qualification_warning"),
        "cancelled": r.get::<bool, _>("cancelled"),
        "changeReason": r.get::<String, _>("change_reason"),
        "form": r.get::<Option<Value>, _>("form"),
    })
}

async fn list_inspections(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_session_user(&auth, &jar, &headers).await?;
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let mut conn = auth.db.pool.acquire().await?;
    let row = load_item(&mut conn, id, &user).await?;
    let dept: String = row.get("department_id");
    if !can_in(&user, READ, &dept) {
        return Err(forbidden(&[READ]));
    }
    let rows = sqlx::query(
        r#"select id, item_id, inspection_key, date, inspector_person_id, inspector_company, result, checklist,
                  measurements, next_due_on, notes, recorded_by, qualification_warning, cancelled, change_reason, form
           from equipment.inspection where item_id = $1 order by date desc, id desc"#,
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(Json(json!(rows.iter().map(inspection_dto).collect::<Vec<_>>())))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InspectionBody {
    #[serde(default)]
    inspection_key: String,
    date: String,
    #[serde(default)]
    inspector_person_id: Option<String>,
    #[serde(default)]
    inspector_company: String,
    result: String,
    #[serde(default)]
    checklist: Vec<Value>,
    #[serde(default)]
    measurements: String,
    #[serde(default)]
    next_due_on: Option<String>,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    form_values: Vec<Value>,
    #[serde(default)]
    approved: bool,
    #[serde(default)]
    reason: Option<String>,
}

fn next_due(interval: Option<i64>, date: &str, result: &str, next_due_on: Option<&str>) -> Option<String> {
    if result == "failed" {
        return None;
    }
    if let Some(n) = next_due_on {
        return Some(n.to_string());
    }
    interval.and_then(|m| add_months(date, m as i32))
}

fn record_form(form: &Value, form_values: &[Value], approved: bool, by: &str) -> ApiResult<Option<Value>> {
    let kind = form.get("kind").and_then(Value::as_str).unwrap_or("none");
    match kind {
        "fillable" => {
            let fields = form.get("fields").and_then(Value::as_array).cloned().unwrap_or_default();
            Ok(Some(json!({ "kind": "fillable", "fields": fill_fields(&fields, form_values)? })))
        }
        "approval" => {
            if !approved {
                return Err(bad("equipment.approvalRequired", json!({})));
            }
            Ok(Some(json!({
                "kind": "approval",
                "text": form.get("text").cloned().unwrap_or(json!({"de":"","en":""})),
                "approvedBy": by,
                "approvedAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            })))
        }
        _ => Ok(None),
    }
}

fn fill_fields(fields: &[Value], answers: &[Value]) -> ApiResult<Vec<Value>> {
    let known: HashSet<&str> = fields.iter().filter_map(|f| f.get("id").and_then(Value::as_str)).collect();
    for a in answers {
        let id = a.get("id").and_then(Value::as_str).unwrap_or("");
        if !known.contains(id) {
            return Err(bad("equipment.formFieldUnknown", json!({ "field": id })));
        }
    }
    let mut out = Vec::new();
    for field in fields {
        let id = field.get("id").and_then(Value::as_str).unwrap_or("");
        let required = field.get("required").and_then(Value::as_bool).unwrap_or(false);
        let ftype = field.get("type").and_then(Value::as_str).unwrap_or("text");
        let raw = answers.iter().find(|a| a.get("id").and_then(Value::as_str) == Some(id)).and_then(|a| a.get("value")).cloned();
        let value = match ftype {
            "checkbox" => {
                let v = match raw {
                    None | Some(Value::Null) => Value::Bool(false),
                    Some(Value::Bool(b)) => Value::Bool(b),
                    _ => return Err(bad("equipment.formFieldInvalid", json!({ "field": id }))),
                };
                if required && v == Value::Bool(false) {
                    return Err(bad("equipment.formFieldRequired", json!({ "field": id })));
                }
                v
            }
            "number" => match raw {
                None | Some(Value::Null) => {
                    if required {
                        return Err(bad("equipment.formFieldRequired", json!({ "field": id })));
                    }
                    Value::Null
                }
                Some(Value::Number(n)) => Value::Number(n),
                _ => return Err(bad("equipment.formFieldInvalid", json!({ "field": id }))),
            },
            "choice" => {
                let choices = field.get("choices").and_then(Value::as_array).cloned().unwrap_or_default();
                match raw {
                    None | Some(Value::Null) => {
                        if required {
                            return Err(bad("equipment.formFieldRequired", json!({ "field": id })));
                        }
                        Value::Null
                    }
                    Some(Value::String(s)) if choices.iter().any(|c| c.as_str() == Some(s.as_str())) => Value::String(s),
                    _ => return Err(bad("equipment.formFieldInvalid", json!({ "field": id }))),
                }
            }
            _ => match raw {
                None | Some(Value::Null) => {
                    if required {
                        return Err(bad("equipment.formFieldRequired", json!({ "field": id })));
                    }
                    Value::Null
                }
                Some(Value::String(s)) => {
                    let t = s.trim();
                    if t.is_empty() {
                        if required {
                            return Err(bad("equipment.formFieldRequired", json!({ "field": id })));
                        }
                        Value::Null
                    } else {
                        Value::String(t.chars().take(2000).collect())
                    }
                }
                _ => return Err(bad("equipment.formFieldInvalid", json!({ "field": id }))),
            },
        };
        let mut f = field.clone();
        if let Some(obj) = f.as_object_mut() {
            obj.insert("value".into(), value);
        }
        out.push(f);
    }
    Ok(out)
}

async fn item_types(conn: &mut PgConnection, item: &sqlx::postgres::PgRow) -> ApiResult<Vec<Value>> {
    let catalog = load_catalog_conn(conn).await?;
    let type_keys = type_inspection_keys_conn(conn).await?;
    let own: Option<Value> = item.get("inspection_keys");
    let type_key: Option<String> = item.get("type_key");
    let overrides: Value = item.try_get("interval_overrides").unwrap_or(json!({}));
    let override_map = overrides.as_object().cloned().unwrap_or_default();
    let (keys, _) = resolve_keys(own.as_ref(), type_key.as_deref(), &type_keys);
    Ok(inspections_from_keys(&keys, &catalog, &override_map))
}

async fn set_item_status(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    item_id: Uuid,
    current: &mut String,
    status: &str,
    after: &mut Vec<(String, Value)>,
) -> ApiResult<()> {
    if current == status {
        return Ok(());
    }
    let previous = current.clone();
    let before = history::load_fields(conn, ITEM, item_id, &[], &[]).await?.unwrap_or_default();
    sqlx::query("update equipment.item set status = $2 where id = $1")
        .bind(item_id)
        .bind(status)
        .execute(&mut *conn)
        .await?;
    if history::record_updated(conn, actor, ITEM, item_id, None, &before, &[]).await? {
        history::bump_version(conn, ITEM, item_id).await?;
    }
    *current = status.to_string();
    after.push((
        names::EQUIPMENT_ITEM_STATUS_CHANGED.to_string(),
        json!({ "itemId": item_id.to_string(), "previous": previous, "status": status }),
    ));
    Ok(())
}

/// Nest mutates `item.triggered` then flushes → HistorySubscriber on `EquipmentItemEntity`.
async fn set_item_triggered(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    item_id: Uuid,
    triggered: Map<String, Value>,
) -> ApiResult<()> {
    let before = history::load_fields(conn, ITEM, item_id, &[], &[]).await?.unwrap_or_default();
    sqlx::query("update equipment.item set triggered = $2 where id = $1")
        .bind(item_id)
        .bind(Value::Object(triggered))
        .execute(&mut *conn)
        .await?;
    if history::record_updated(conn, actor, ITEM, item_id, None, &before, &[]).await? {
        history::bump_version(conn, ITEM, item_id).await?;
    }
    Ok(())
}

async fn settle(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    item_id: Uuid,
    status: &mut String,
    types: &[Value],
    after: &mut Vec<(String, Value)>,
    released: bool,
) -> ApiResult<()> {
    if status.as_str() == "retired" {
        return Ok(());
    }
    let keys: HashSet<&str> = types.iter().filter_map(|t| t.get("key").and_then(Value::as_str)).collect();
    let insp = sqlx::query(
        r#"select inspection_key, result from equipment.inspection
           where item_id = $1 and cancelled = false order by date desc, id desc"#,
    )
    .bind(item_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut latest = HashMap::new();
    for r in insp {
        let key: String = r.get("inspection_key");
        if keys.contains(key.as_str()) {
            latest.entry(key).or_insert(r.get::<String, _>("result"));
        }
    }
    if latest.values().any(|r| r == "failed") {
        if status == "ready" || status == "in-inspection" {
            set_item_status(conn, actor, item_id, status, "defective", after).await?;
        }
        return Ok(());
    }
    let open: i64 = sqlx::query_scalar(
        "select count(*) from equipment.defect where item_id = $1 and status in ('reported', 'in-progress')",
    )
    .bind(item_id)
    .fetch_one(&mut *conn)
    .await?;
    if open > 0 {
        return Ok(());
    }
    if status == "defective" || (status == "in-inspection" && released) {
        set_item_status(conn, actor, item_id, status, "ready", after).await?;
    }
    Ok(())
}

async fn report_finding(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    user: &AuthedUser,
    item_id: Uuid,
    dept: &str,
    inspection_id: Uuid,
    type_name: &Value,
    result: &str,
    notes: &str,
    after: &mut Vec<(String, Value)>,
) -> ApiResult<()> {
    let defect_id = Uuid::now_v7();
    sqlx::query(
        r#"insert into equipment.defect
           (id, item_id, description, inspection_id, finding_name, finding_result, status, resolution,
            reported_by, reported_by_user_id, reported_at, version)
           values ($1, $2, $3, $4, $5, $6, 'reported', '', $7, $8, now(), 1)"#,
    )
    .bind(defect_id)
    .bind(item_id)
    .bind(notes)
    .bind(inspection_id.to_string())
    .bind(type_name)
    .bind(result)
    .bind(&user.display_name)
    // Nest `reportFinding` leaves `reportedByUserId` unset (only `reportDefect` sets it for "My area").
    .bind(Option::<String>::None)
    .execute(&mut *conn)
    .await?;
    history::record_created_skipping(
        conn,
        actor,
        DEFECT,
        defect_id,
        Some(HistoryParent::new(ITEM, item_id)),
        &[("itemId", "item")],
        // Nest never sets these on findings (`undefined`) → omit from the first history entry.
        &["resolvedAt", "reportedByUserId"],
    )
    .await?;
    after.push((
        names::EQUIPMENT_DEFECT_REPORTED.to_string(),
        json!({
            "defectId": defect_id.to_string(),
            "itemId": item_id.to_string(),
            "departmentId": dept,
            "description": notes,
        }),
    ));
    Ok(())
}

async fn inspect(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let body: InspectionBody = parse_body(body)?;
    if body.inspection_key.is_empty() {
        return Err(invalid("inspectionKey", "Too small: expected string to have >=1 characters"));
    }
    if !["passed", "passed-with-defects", "failed"].contains(&body.result.as_str()) {
        return Err(invalid("result", "Invalid option"));
    }
    check_date("date", &body.date)?;
    if let Some(n) = &body.next_due_on {
        check_date("nextDueOn", n)?;
    }
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut after = Vec::new();
    let mut tx = auth.db.pool.begin().await?;
    let item = load_item(&mut tx, id, &user).await?;
    let dept: String = item.get("department_id");
    let category: String = item.get("category_key");
    let mut status: String = item.get("status");
    let purchased: Option<String> = item.get("purchased_on");
    let breathing = is_breathing(&mut tx, &category).await?;
    let types = item_types(&mut tx, &item).await?;
    require_may(&user, Action::Inspect, &dept, breathing)?;
    if status == "retired" {
        return Err(ForgaError::conflict("equipment.retired"));
    }
    let type_ = types
        .iter()
        .find(|t| t.get("key").and_then(Value::as_str) == Some(body.inspection_key.as_str()))
        .ok_or_else(|| bad("equipment.unknownInspection", json!({ "key": body.inspection_key })))?;
    check_dates(
        &body.date,
        if body.result == "failed" { None } else { body.next_due_on.as_deref() },
        purchased.as_deref(),
    )?;
    let form = type_.get("form").cloned().unwrap_or(json!({ "kind": "none" }));
    let recorded_form = record_form(&form, &body.form_values, body.approved, &user.display_name)?;
    let interval = type_.get("intervalMonths").and_then(Value::as_i64);
    let next = next_due(interval, &body.date, &body.result, body.next_due_on.as_deref());
    let inspector = type_.get("inspector").and_then(Value::as_str).unwrap_or("competent-person");
    let warning = qualification_warning(&auth.db.pool, inspector, body.inspector_person_id.as_deref(), &body.inspector_company, &body.date, breathing).await?;

    let triggered_row: Value = sqlx::query_scalar("select triggered from equipment.item where id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let mut triggered = triggered_row.as_object().cloned().unwrap_or_default();
    let trigger = triggered.get(&body.inspection_key).and_then(Value::as_str).map(str::to_string);
    let settles = body.result != "failed" && trigger.as_ref().is_some_and(|t| t.as_str() <= body.date.as_str());
    let cleared = if settles {
        triggered.remove(&body.inspection_key);
        set_item_triggered(&mut tx, &actor, id, triggered.clone()).await?;
        trigger
    } else {
        None
    };

    let inspection_id = Uuid::now_v7();
    sqlx::query(
        r#"insert into equipment.inspection
           (id, item_id, inspection_key, date, inspector_person_id, inspector_company, result, checklist,
            measurements, next_due_on, notes, recorded_by, qualification_warning, cancelled, change_reason,
            cleared_trigger, form)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, false, '', $14, $15)"#,
    )
    .bind(inspection_id)
    .bind(id)
    .bind(&body.inspection_key)
    .bind(&body.date)
    .bind(&body.inspector_person_id)
    .bind(text("inspectorCompany", &body.inspector_company, usize::MAX)?)
    .bind(&body.result)
    .bind(json!(body.checklist))
    .bind(text("measurements", &body.measurements, usize::MAX)?)
    .bind(&next)
    .bind(text("notes", &body.notes, usize::MAX)?)
    .bind(&user.display_name)
    .bind(warning)
    .bind(&cleared)
    .bind(&recorded_form)
    .execute(&mut *tx)
    .await?;
    history::record_created_skipping(
        &mut tx,
        &actor,
        INSPECTION,
        inspection_id,
        Some(HistoryParent::new(ITEM, id)),
        &[("itemId", "item")],
        &[],
    )
    .await?;

    let type_name = type_.get("name").cloned().unwrap_or(json!({ "de": body.inspection_key, "en": body.inspection_key }));
    if body.result != "passed" {
        report_finding(
            &mut tx,
            &actor,
            &user,
            id,
            &dept,
            inspection_id,
            &type_name,
            &body.result,
            &body.notes,
            &mut after,
        )
        .await?;
    }
    if body.result == "failed" {
        set_item_status(&mut tx, &actor, id, &mut status, "defective", &mut after).await?;
    } else {
        settle(&mut tx, &actor, id, &mut status, &types, &mut after, body.result == "passed").await?;
    }

    let dto_row = sqlx::query(
        r#"select id, item_id, inspection_key, date, inspector_person_id, inspector_company, result, checklist,
                  measurements, next_due_on, notes, recorded_by, qualification_warning, cancelled, change_reason, form
           from equipment.inspection where id = $1"#,
    )
    .bind(inspection_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    for (event, payload) in after {
        events::publish(&EventContext::from(&auth), &event, payload).await;
    }
    Ok((StatusCode::CREATED, Json(inspection_dto(&dto_row))))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TriggerBody {
    inspection_key: String,
}

async fn trigger(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let body: TriggerBody = parse_body(body)?;
    if body.inspection_key.is_empty() {
        return Err(invalid("inspectionKey", "Too small: expected string to have >=1 characters"));
    }
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let item = load_item(&mut tx, id, &user).await?;
    let dept: String = item.get("department_id");
    let category: String = item.get("category_key");
    let status: String = item.get("status");
    let breathing = is_breathing(&mut tx, &category).await?;
    require_may(&user, Action::Trigger, &dept, breathing)?;
    if status == "retired" {
        return Err(ForgaError::conflict("equipment.retired"));
    }
    let types = item_types(&mut tx, &item).await?;
    let type_ = types
        .iter()
        .find(|t| t.get("key").and_then(Value::as_str) == Some(body.inspection_key.as_str()))
        .ok_or_else(|| bad("equipment.unknownInspection", json!({ "key": body.inspection_key })))?;
    if type_.get("trigger").and_then(Value::as_str) == Some("periodic") {
        return Err(bad("equipment.notTriggerable", json!({ "key": body.inspection_key })));
    }
    let mut triggered: Map<String, Value> = sqlx::query_scalar::<_, Value>("select triggered from equipment.item where id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?
        .as_object()
        .cloned()
        .unwrap_or_default();
    triggered.insert(body.inspection_key.clone(), json!(berlin_today()));
    let before = history::load_fields(&mut tx, ITEM, id, &[], &[]).await?.unwrap_or_default();
    sqlx::query("update equipment.item set triggered = $2 where id = $1")
        .bind(id)
        .bind(Value::Object(triggered))
        .execute(&mut *tx)
        .await?;
    if history::record_updated(&mut tx, &actor, ITEM, id, None, &before, &[]).await? {
        history::bump_version(&mut tx, ITEM, id).await?;
    }
    tx.commit().await?;
    let dto = crate::item_dtos(&auth, Some(&[id])).await?.into_iter().next().ok_or_else(not_found)?;
    Ok((StatusCode::OK, Json(dto)))
}

async fn recent_bulk(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_session_user(&auth, &jar, &headers).await?;
    if visible_depts(&user, READ).is_none() {
        return Err(forbidden(&[READ]));
    }
    let keys: Option<Value> = sqlx::query_scalar("select category_keys from equipment.recent_bulk_category where user_id = $1")
        .bind(user.id.to_string())
        .fetch_optional(&auth.db.pool)
        .await?;
    let keys = keys.and_then(|v| v.as_array().cloned()).unwrap_or_default();
    let existing: HashSet<String> = sqlx::query_scalar("select key from equipment.category")
        .fetch_all(&auth.db.pool)
        .await?
        .into_iter()
        .collect();
    let category_keys: Vec<Value> = keys
        .into_iter()
        .filter(|k| k.as_str().is_some_and(|s| existing.contains(s)))
        .collect();
    Ok(Json(json!({ "categoryKeys": category_keys })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BulkBody {
    item_ids: Vec<String>,
    category_key: String,
    #[serde(default)]
    inspection: Option<InspectionBody>,
    #[serde(default)]
    trigger_key: Option<String>,
    #[serde(default)]
    place: Option<BulkPlace>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BulkPlace {
    #[serde(default)]
    station_id: Option<String>,
    #[serde(default)]
    vehicle_id: Option<String>,
    #[serde(default)]
    location: String,
    #[serde(default)]
    loading_place: String,
}

async fn assert_location(conn: &mut PgConnection, location: &str) -> ApiResult<()> {
    if location.is_empty() {
        return Ok(());
    }
    let value: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'equipment.settings'")
        .fetch_optional(&mut *conn)
        .await?;
    let known = value
        .as_ref()
        .and_then(|v| v.get("locations"))
        .and_then(Value::as_array)
        .is_some_and(|l| l.iter().any(|v| v.as_str() == Some(location)));
    if !known {
        return Err(bad("equipment.unknownLocation", json!({ "value": location })));
    }
    Ok(())
}

async fn bulk_inspect(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let body: BulkBody = parse_body(body)?;
    if body.item_ids.is_empty() {
        return Err(invalid("itemIds", "Too small: expected array to have >=1 items"));
    }
    if body.inspection.is_none() && body.trigger_key.is_none() && body.place.is_none() {
        return Err(bad("equipment.bulkEmpty", json!({})));
    }
    if body.inspection.is_some() && body.trigger_key.is_some() {
        return Err(bad("equipment.bulkConflict", json!({})));
    }
    let ids: Vec<Uuid> = body
        .item_ids
        .iter()
        .map(|s| Uuid::parse_str(s).map_err(|_| not_found()))
        .collect::<ApiResult<_>>()?;
    let actor = HistoryActor::from(&user);
    let mut after = Vec::new();
    let mut tx = auth.db.pool.begin().await?;
    let cat_ok: bool = sqlx::query_scalar("select exists(select 1 from equipment.category where key = $1)")
        .bind(&body.category_key)
        .fetch_one(&mut *tx)
        .await?;
    if !cat_ok {
        return Err(bad("equipment.unknownCategory", json!({ "key": body.category_key })));
    }
    let items = sqlx::query(
        r#"select id, inventory_number, name, type_key, category_key, department_id, status, purchased_on,
                  inspection_keys, interval_overrides, triggered, version, station_id, vehicle_id, location, loading_place
           from equipment.item where id = any($1) for update"#,
    )
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?;
    if items.len() != ids.iter().collect::<HashSet<_>>().len() {
        return Err(not_found());
    }
    let breathing = breathing_categories(&auth.db.pool).await?;
    let mut recorded_ids = Vec::new();
    if let Some(insp) = &body.inspection {
        if !["passed", "passed-with-defects", "failed"].contains(&insp.result.as_str()) {
            return Err(invalid("inspection.result", "Invalid option"));
        }
        check_date("inspection.date", &insp.date)?;
        for item in &items {
            let types = item_types(&mut tx, item).await?;
            let dept: String = item.get("department_id");
            let cat: String = item.get("category_key");
            let status: String = item.get("status");
            require_may(&user, Action::Inspect, &dept, breathing.contains(&cat))?;
            if status == "retired" {
                return Err(ForgaError::conflict("equipment.retired"));
            }
            let type_ = types
                .iter()
                .find(|t| t.get("key").and_then(Value::as_str) == Some(insp.inspection_key.as_str()))
                .ok_or_else(|| bad("equipment.unknownInspection", json!({ "key": insp.inspection_key })))?;
            if type_.get("form").and_then(|f| f.get("kind")).and_then(Value::as_str) == Some("fillable") {
                return Err(bad("equipment.formNeedsItem", json!({ "key": insp.inspection_key })));
            }
            let purchased: Option<String> = item.get("purchased_on");
            check_dates(&insp.date, None, purchased.as_deref())?;
        }
        for item in &items {
            let item_id: Uuid = item.get("id");
            let dept: String = item.get("department_id");
            let cat: String = item.get("category_key");
            let mut status: String = item.get("status");
            let types = item_types(&mut tx, item).await?;
            let type_ = types
                .iter()
                .find(|t| t.get("key").and_then(Value::as_str) == Some(insp.inspection_key.as_str()))
                .unwrap();
            let interval = type_.get("intervalMonths").and_then(Value::as_i64);
            let next = next_due(interval, &insp.date, &insp.result, None);
            let inspector = type_.get("inspector").and_then(Value::as_str).unwrap_or("competent-person");
            let warning =
                qualification_warning(&auth.db.pool, inspector, insp.inspector_person_id.as_deref(), &insp.inspector_company, &insp.date, breathing.contains(&cat))
                    .await?;
            let mut triggered: Map<String, Value> = sqlx::query_scalar::<_, Value>("select triggered from equipment.item where id = $1")
                .bind(item_id)
                .fetch_one(&mut *tx)
                .await?
                .as_object()
                .cloned()
                .unwrap_or_default();
            let trigger = triggered.get(&insp.inspection_key).and_then(Value::as_str).map(str::to_string);
            let settles = insp.result != "failed" && trigger.as_ref().is_some_and(|t| t.as_str() <= insp.date.as_str());
            let cleared = if settles {
                triggered.remove(&insp.inspection_key);
                set_item_triggered(&mut tx, &actor, item_id, triggered).await?;
                trigger
            } else {
                None
            };
            let form = type_.get("form").cloned().unwrap_or(json!({ "kind": "none" }));
            let recorded_form = record_form(&form, &[], insp.approved, &user.display_name)?;
            let inspection_id = Uuid::now_v7();
            sqlx::query(
                r#"insert into equipment.inspection
                   (id, item_id, inspection_key, date, inspector_person_id, inspector_company, result, checklist,
                    measurements, next_due_on, notes, recorded_by, qualification_warning, cancelled, change_reason,
                    cleared_trigger, form)
                   values ($1, $2, $3, $4, $5, $6, $7, '[]'::jsonb, $8, $9, $10, $11, $12, false, '', $13, $14)"#,
            )
            .bind(inspection_id)
            .bind(item_id)
            .bind(&insp.inspection_key)
            .bind(&insp.date)
            .bind(&insp.inspector_person_id)
            .bind(text("inspectorCompany", &insp.inspector_company, usize::MAX)?)
            .bind(&insp.result)
            .bind(text("measurements", &insp.measurements, usize::MAX)?)
            .bind(&next)
            .bind(text("notes", &insp.notes, usize::MAX)?)
            .bind(&user.display_name)
            .bind(warning)
            .bind(&cleared)
            .bind(&recorded_form)
            .execute(&mut *tx)
            .await?;
            history::record_created_skipping(
                &mut tx,
                &actor,
                INSPECTION,
                inspection_id,
                Some(HistoryParent::new(ITEM, item_id)),
                &[("itemId", "item")],
                &[],
            )
            .await?;
            let type_name = type_.get("name").cloned().unwrap_or(json!({ "de": &insp.inspection_key, "en": &insp.inspection_key }));
            if insp.result != "passed" {
                report_finding(
                    &mut tx,
                    &actor,
                    &user,
                    item_id,
                    &dept,
                    inspection_id,
                    &type_name,
                    &insp.result,
                    &insp.notes,
                    &mut after,
                )
                .await?;
            }
            if insp.result == "failed" {
                set_item_status(&mut tx, &actor, item_id, &mut status, "defective", &mut after).await?;
            } else {
                settle(&mut tx, &actor, item_id, &mut status, &types, &mut after, insp.result == "passed").await?;
            }
            recorded_ids.push(inspection_id.to_string());
        }
    }
    let mut triggered_count = 0i64;
    if let Some(trigger_key) = &body.trigger_key {
        for item in &items {
            let item_id: Uuid = item.get("id");
            let dept: String = item.get("department_id");
            let cat: String = item.get("category_key");
            let status: String = item.get("status");
            if status == "retired" {
                return Err(ForgaError::conflict("equipment.retired"));
            }
            require_may(&user, Action::Trigger, &dept, breathing.contains(&cat))?;
            let types = item_types(&mut tx, item).await?;
            let type_ = types
                .iter()
                .find(|t| t.get("key").and_then(Value::as_str) == Some(trigger_key.as_str()))
                .ok_or_else(|| bad("equipment.unknownInspection", json!({ "key": trigger_key })))?;
            if type_.get("trigger").and_then(Value::as_str) == Some("periodic") {
                return Err(bad("equipment.notTriggerable", json!({ "key": trigger_key })));
            }
            let mut triggered: Map<String, Value> = sqlx::query_scalar::<_, Value>("select triggered from equipment.item where id = $1")
                .bind(item_id)
                .fetch_one(&mut *tx)
                .await?
                .as_object()
                .cloned()
                .unwrap_or_default();
            triggered.insert(trigger_key.clone(), json!(berlin_today()));
            let before = history::load_fields(&mut tx, ITEM, item_id, &[], &[]).await?.unwrap_or_default();
            sqlx::query("update equipment.item set triggered = $2 where id = $1")
                .bind(item_id)
                .bind(Value::Object(triggered))
                .execute(&mut *tx)
                .await?;
            if history::record_updated(&mut tx, &actor, ITEM, item_id, None, &before, &[]).await? {
                history::bump_version(&mut tx, ITEM, item_id).await?;
            }
            triggered_count += 1;
        }
    }
    let mut moved = 0i64;
    if let Some(place) = &body.place {
        assert_location(&mut tx, &place.location).await?;
        for item in &items {
            let item_id: Uuid = item.get("id");
            let dept: String = item.get("department_id");
            let cat: String = item.get("category_key");
            let status: String = item.get("status");
            if status == "retired" {
                return Err(ForgaError::conflict("equipment.retired"));
            }
            let breath = breathing.contains(&cat);
            if !may(&user, Action::Write, &dept, breath) && !may(&user, Action::Trigger, &dept, breath) {
                return Err(forbidden(&[WRITE, BREATHING_WRITE, TRIGGER, INSPECT, crate::resolve::BREATHING_INSPECT]));
            }
            let before = history::load_fields(&mut tx, ITEM, item_id, &[], &[]).await?.unwrap_or_default();
            sqlx::query(
                r#"update equipment.item set station_id = $2, vehicle_id = $3, location = $4, loading_place = $5
                   where id = $1"#,
            )
            .bind(item_id)
            .bind(&place.station_id)
            .bind(&place.vehicle_id)
            .bind(&place.location)
            .bind(&place.loading_place)
            .execute(&mut *tx)
            .await?;
            if history::record_updated(&mut tx, &actor, ITEM, item_id, None, &before, &[]).await? {
                history::bump_version(&mut tx, ITEM, item_id).await?;
            }
            moved += 1;
        }
    }
    // remember bulk category
    let prev: Option<Value> = sqlx::query_scalar("select category_keys from equipment.recent_bulk_category where user_id = $1")
        .bind(user.id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
    let mut keys: Vec<String> = prev
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .filter(|k| k != &body.category_key)
        .collect();
    keys.insert(0, body.category_key.clone());
    keys.truncate(5);
    sqlx::query(
        r#"insert into equipment.recent_bulk_category (user_id, category_keys) values ($1, $2)
           on conflict (user_id) do update set category_keys = excluded.category_keys"#,
    )
    .bind(user.id.to_string())
    .bind(json!(keys))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    for (event, payload) in after {
        events::publish(&EventContext::from(&auth), &event, payload).await;
    }
    Ok((
        StatusCode::OK,
        Json(json!({
            "recorded": recorded_ids.len(),
            "ids": recorded_ids,
            "triggered": triggered_count,
            "moved": moved,
        })),
    ))
}

async fn load_inspection_for_edit(
    conn: &mut PgConnection,
    user: &AuthedUser,
    id: Uuid,
) -> ApiResult<(sqlx::postgres::PgRow, sqlx::postgres::PgRow, Vec<Value>, bool)> {
    let insp = sqlx::query(
        r#"select id, item_id, inspection_key, date, inspector_person_id, inspector_company, result, checklist,
                  measurements, next_due_on, notes, recorded_by, qualification_warning, cancelled, change_reason,
                  cleared_trigger, form
           from equipment.inspection where id = $1 for update"#,
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(not_found)?;
    let item_id: Uuid = insp.get("item_id");
    let item = load_item(conn, item_id, user).await?;
    let dept: String = item.get("department_id");
    if !can_in(user, READ, &dept) {
        return Err(not_found());
    }
    let category: String = item.get("category_key");
    let breathing = is_breathing(conn, &category).await?;
    require_may(user, Action::Inspect, &dept, breathing)?;
    if insp.get::<bool, _>("cancelled") {
        return Err(ForgaError::conflict("equipment.inspectionCancelled"));
    }
    let types = item_types(conn, &item).await?;
    Ok((insp, item, types, breathing))
}

async fn correct_inspection(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let mut body: InspectionBody = parse_body(body)?;
    let reason = body.reason.take().unwrap_or_default();
    let reason = text("reason", &reason, usize::MAX)?;
    if reason.chars().count() < 3 {
        return Err(invalid("reason", "Too small: expected string to have >=3 characters"));
    }
    if !["passed", "passed-with-defects", "failed"].contains(&body.result.as_str()) {
        return Err(invalid("result", "Invalid option"));
    }
    check_date("date", &body.date)?;
    if let Some(n) = &body.next_due_on {
        check_date("nextDueOn", n)?;
    }
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut after = Vec::new();
    let mut tx = auth.db.pool.begin().await?;
    let (insp, item, types, breathing) = load_inspection_for_edit(&mut tx, &user, id).await?;
    let item_id: Uuid = item.get("id");
    let purchased: Option<String> = item.get("purchased_on");
    let mut status: String = item.get("status");
    let key: String = insp.get("inspection_key");
    let previous: String = insp.get("result");
    let type_ = types
        .iter()
        .find(|t| t.get("key").and_then(Value::as_str) == Some(key.as_str()))
        .cloned()
        .unwrap_or(json!({
            "key": key,
            "name": { "de": key, "en": key },
            "intervalMonths": null,
            "trigger": "periodic",
            "inspector": "user",
            "checklist": [],
            "form": { "kind": "none" },
        }));
    check_dates(
        &body.date,
        if body.result == "failed" { None } else { body.next_due_on.as_deref() },
        purchased.as_deref(),
    )?;
    let interval = type_.get("intervalMonths").and_then(Value::as_i64);
    let next = next_due(interval, &body.date, &body.result, body.next_due_on.as_deref());
    let inspector = type_.get("inspector").and_then(Value::as_str).unwrap_or("competent-person");
    let warning = qualification_warning(&auth.db.pool, inspector, body.inspector_person_id.as_deref(), &body.inspector_company, &body.date, breathing).await?;
    let recorded = insp.get::<Option<Value>, _>("form");
    let form = if recorded.as_ref().and_then(|f| f.get("kind")).and_then(Value::as_str) == Some("fillable") {
        let fields = recorded
            .as_ref()
            .and_then(|f| f.get("fields"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        // strip values for fillFields base
        let base: Vec<Value> = fields
            .iter()
            .map(|f| {
                let mut c = f.clone();
                if let Some(obj) = c.as_object_mut() {
                    obj.remove("value");
                }
                c
            })
            .collect();
        Some(json!({ "kind": "fillable", "fields": fill_fields(&base, &body.form_values)? }))
    } else {
        recorded
    };

    let before = history::load_fields(&mut tx, INSPECTION, id, &[("itemId", "item")], &[]).await?.unwrap_or_default();
    // trigger settle logic
    let mut triggered: Map<String, Value> = sqlx::query_scalar::<_, Value>("select triggered from equipment.item where id = $1")
        .bind(item_id)
        .fetch_one(&mut *tx)
        .await?
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mut cleared: Option<String> = insp.get("cleared_trigger");
    if body.result == "failed" {
        if let Some(ct) = cleared.take() {
            let current = triggered.get(&key).and_then(Value::as_str);
            if current.map(|c| c < ct.as_str()).unwrap_or(true) {
                triggered.insert(key.clone(), json!(ct));
            }
        }
    } else if let Some(trigger) = triggered.get(&key).and_then(Value::as_str).map(str::to_string) {
        if trigger.as_str() <= body.date.as_str() {
            triggered.remove(&key);
            cleared = Some(trigger);
        }
    }
    set_item_triggered(&mut tx, &actor, item_id, triggered).await?;

    sqlx::query(
        r#"update equipment.inspection set date = $2, inspector_person_id = $3, inspector_company = $4, result = $5,
               checklist = $6, measurements = $7, next_due_on = $8, notes = $9, qualification_warning = $10,
               change_reason = $11, cleared_trigger = $12, form = $13
           where id = $1"#,
    )
    .bind(id)
    .bind(&body.date)
    .bind(&body.inspector_person_id)
    .bind(text("inspectorCompany", &body.inspector_company, usize::MAX)?)
    .bind(&body.result)
    .bind(json!(body.checklist))
    .bind(text("measurements", &body.measurements, usize::MAX)?)
    .bind(&next)
    .bind(text("notes", &body.notes, usize::MAX)?)
    .bind(warning)
    .bind(&reason)
    .bind(&cleared)
    .bind(&form)
    .execute(&mut *tx)
    .await?;
    let _ = history::record_updated(&mut tx, &actor, INSPECTION, id, Some(HistoryParent::new(ITEM, item_id)), &before, &[("itemId", "item")])
        .await?;

    if body.result == "passed" {
        // Nest `withdrawFindings` + flush → history + `@Version` on each open defect.
        let open: Vec<Uuid> = sqlx::query_scalar(
            "select id from equipment.defect where inspection_id = $1 and status in ('reported', 'in-progress')",
        )
        .bind(id.to_string())
        .fetch_all(&mut *tx)
        .await?;
        for defect_id in open {
            let before = history::load_fields(&mut tx, DEFECT, defect_id, &[("itemId", "item")], &[])
                .await?
                .unwrap_or_default();
            sqlx::query("update equipment.defect set status = 'withdrawn', resolution = $2, resolved_at = now() where id = $1")
                .bind(defect_id)
                .bind(&reason)
                .execute(&mut *tx)
                .await?;
            if history::record_updated(
                &mut tx,
                &actor,
                DEFECT,
                defect_id,
                Some(HistoryParent::new(ITEM, item_id)),
                &before,
                &[("itemId", "item")],
            )
            .await?
            {
                history::bump_version(&mut tx, DEFECT, defect_id).await?;
            }
        }
    } else if previous == "passed" {
        let type_name = type_.get("name").cloned().unwrap_or(json!({ "de": &key, "en": &key }));
        report_finding(&mut tx, &actor, &user, item_id, &item.get::<String, _>("department_id"), id, &type_name, &body.result, &body.notes, &mut after)
            .await?;
    } else {
        // Nest assigns `findingResult`/`description` on each open finding then flushes → history + version.
        let open: Vec<Uuid> = sqlx::query_scalar(
            "select id from equipment.defect where inspection_id = $1 and status in ('reported', 'in-progress')",
        )
        .bind(id.to_string())
        .fetch_all(&mut *tx)
        .await?;
        for defect_id in open {
            let before = history::load_fields(&mut tx, DEFECT, defect_id, &[("itemId", "item")], &[])
                .await?
                .unwrap_or_default();
            sqlx::query("update equipment.defect set finding_result = $2, description = $3 where id = $1")
                .bind(defect_id)
                .bind(&body.result)
                .bind(&body.notes)
                .execute(&mut *tx)
                .await?;
            if history::record_updated(
                &mut tx,
                &actor,
                DEFECT,
                defect_id,
                Some(HistoryParent::new(ITEM, item_id)),
                &before,
                &[("itemId", "item")],
            )
            .await?
            {
                history::bump_version(&mut tx, DEFECT, defect_id).await?;
            }
        }
    }

    if body.result == "failed" && previous != "failed" && status != "retired" {
        set_item_status(&mut tx, &actor, item_id, &mut status, "defective", &mut after).await?;
    } else {
        settle(&mut tx, &actor, item_id, &mut status, &types, &mut after, body.result == "passed").await?;
    }

    let dto_row = sqlx::query(
        r#"select id, item_id, inspection_key, date, inspector_person_id, inspector_company, result, checklist,
                  measurements, next_due_on, notes, recorded_by, qualification_warning, cancelled, change_reason, form
           from equipment.inspection where id = $1"#,
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    for (event, payload) in after {
        events::publish(&EventContext::from(&auth), &event, payload).await;
    }
    Ok((StatusCode::OK, Json(inspection_dto(&dto_row))))
}

#[derive(Deserialize)]
struct CancelBody {
    reason: String,
}

async fn cancel_inspection(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let body: CancelBody = parse_body(body)?;
    let reason = text("reason", &body.reason, usize::MAX)?;
    if reason.chars().count() < 3 {
        return Err(invalid("reason", "Too small: expected string to have >=3 characters"));
    }
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let actor = HistoryActor::from(&user);
    let mut after = Vec::new();
    let mut tx = auth.db.pool.begin().await?;
    let (insp, item, types, _breathing) = load_inspection_for_edit(&mut tx, &user, id).await?;
    let item_id: Uuid = item.get("id");
    let mut status: String = item.get("status");
    let key: String = insp.get("inspection_key");
    let result: String = insp.get("result");
    let before = history::load_fields(&mut tx, INSPECTION, id, &[("itemId", "item")], &[]).await?.unwrap_or_default();
    sqlx::query("update equipment.inspection set cancelled = true, change_reason = $2, cleared_trigger = null where id = $1")
        .bind(id)
        .bind(&reason)
        .execute(&mut *tx)
        .await?;
    let _ = history::record_updated(&mut tx, &actor, INSPECTION, id, Some(HistoryParent::new(ITEM, item_id)), &before, &[("itemId", "item")])
        .await?;

    // Nest `withdrawFindings` + flush → history + `@Version` on each open defect.
    let open: Vec<Uuid> = sqlx::query_scalar(
        "select id from equipment.defect where inspection_id = $1 and status in ('reported', 'in-progress')",
    )
    .bind(id.to_string())
    .fetch_all(&mut *tx)
    .await?;
    for defect_id in open {
        let before = history::load_fields(&mut tx, DEFECT, defect_id, &[("itemId", "item")], &[])
            .await?
            .unwrap_or_default();
        sqlx::query("update equipment.defect set status = 'withdrawn', resolution = $2, resolved_at = now() where id = $1")
            .bind(defect_id)
            .bind(&reason)
            .execute(&mut *tx)
            .await?;
        if history::record_updated(
            &mut tx,
            &actor,
            DEFECT,
            defect_id,
            Some(HistoryParent::new(ITEM, item_id)),
            &before,
            &[("itemId", "item")],
        )
        .await?
        {
            history::bump_version(&mut tx, DEFECT, defect_id).await?;
        }
    }
    if let Some(ct) = insp.get::<Option<String>, _>("cleared_trigger") {
        let mut triggered: Map<String, Value> = sqlx::query_scalar::<_, Value>("select triggered from equipment.item where id = $1")
            .bind(item_id)
            .fetch_one(&mut *tx)
            .await?
            .as_object()
            .cloned()
            .unwrap_or_default();
        let current = triggered.get(&key).and_then(Value::as_str);
        if current.map(|c| c < ct.as_str()).unwrap_or(true) {
            triggered.insert(key, json!(ct));
            set_item_triggered(&mut tx, &actor, item_id, triggered).await?;
        }
    }
    settle(&mut tx, &actor, item_id, &mut status, &types, &mut after, result != "passed").await?;
    let dto_row = sqlx::query(
        r#"select id, item_id, inspection_key, date, inspector_person_id, inspector_company, result, checklist,
                  measurements, next_due_on, notes, recorded_by, qualification_warning, cancelled, change_reason, form
           from equipment.inspection where id = $1"#,
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    for (event, payload) in after {
        events::publish(&EventContext::from(&auth), &event, payload).await;
    }
    Ok((StatusCode::OK, Json(inspection_dto(&dto_row))))
}

#[derive(Deserialize, Default)]
struct MeItemsQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    code: String,
}

fn normalize_rfid(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':' && *c != '-')
        .flat_map(|c| c.to_uppercase())
        .collect()
}

async fn me_items(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<MeItemsQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_session_user(&auth, &jar, &headers).await?;
    let depts = match visible_depts(&user, REPORT_DEFECTS) {
        Some(d) => d,
        None => return Ok(Json(json!([]))),
    };
    let q = query.q.trim();
    let scanned = query.code.trim();
    if q.chars().count() < 2 && scanned.is_empty() {
        return Ok(Json(json!([])));
    }
    let dept_filter = depts.as_ref();
    let rows = if !scanned.is_empty() {
        let lower = scanned.to_ascii_lowercase();
        if let Some(pos) = lower.find("/equipment/items/") {
            let rest = &scanned[pos + "/equipment/items/".len()..];
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_hexdigit() || *c == '-')
                .collect::<String>()
                .to_ascii_lowercase();
            sqlx::query(
                r#"select id, inventory_number, name, location, vehicle_id, station_id, loading_place, department_id
                   from equipment.item
                   where id = $1::uuid and status <> 'retired'
                     and ($2::text[] is null or department_id = any($2))"#,
            )
            .bind(&id)
            .bind(dept_filter)
            .fetch_all(&auth.db.pool)
            .await?
        } else {
            let rfid = normalize_rfid(scanned);
            sqlx::query(
                r#"select id, inventory_number, name, location, vehicle_id, station_id, loading_place, department_id
                   from equipment.item
                   where status <> 'retired' and ($3::text[] is null or department_id = any($3))
                     and (barcode ilike $1 or rfid = $2 or inventory_number ilike $1)
                   order by inventory_number limit 20"#,
            )
            .bind(scanned)
            .bind(&rfid)
            .bind(dept_filter)
            .fetch_all(&auth.db.pool)
            .await?
        }
    } else {
        let pattern = format!("%{}%", q);
        let rfid_pat = format!("%{}%", normalize_rfid(q));
        sqlx::query(
            r#"select id, inventory_number, name, location, vehicle_id, station_id, loading_place, department_id
               from equipment.item
               where status <> 'retired' and ($3::text[] is null or department_id = any($3))
                 and (inventory_number ilike $1 or name ilike $1 or barcode ilike $1 or location ilike $1 or rfid ilike $2)
               order by inventory_number limit 20"#,
        )
        .bind(&pattern)
        .bind(&rfid_pat)
        .bind(dept_filter)
        .fetch_all(&auth.db.pool)
        .await?
    };
    let vehicles: HashMap<String, String> = sqlx::query(
        r#"select id::text as id, coalesce(nullif(radio_call_sign, ''), designation) as label from masterdata.vehicle"#,
    )
    .fetch_all(&auth.db.pool)
    .await
    .unwrap_or_else(forga_core::error::log_default)
    .into_iter()
    .map(|r| (r.get("id"), r.get("label")))
    .collect();
    let stations: HashMap<String, String> = sqlx::query(r#"select id::text as id, name from masterdata.station"#)
        .fetch_all(&auth.db.pool)
        .await
        .unwrap_or_else(forga_core::error::log_default)
        .into_iter()
        .map(|r| (r.get("id"), r.get("name")))
        .collect();
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let location: String = r.get("location");
            let vehicle: Option<String> = r.get("vehicle_id");
            let station: Option<String> = r.get("station_id");
            let loading: String = r.get("loading_place");
            let mid = vehicle
                .as_ref()
                .and_then(|v| vehicles.get(v))
                .or_else(|| station.as_ref().and_then(|s| stations.get(s)))
                .cloned()
                .unwrap_or_default();
            let place = [location.as_str(), mid.as_str(), loading.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "inventoryNumber": r.get::<String, _>("inventory_number"),
                "name": r.get::<String, _>("name"),
                "place": place,
            })
        })
        .collect();
    Ok(Json(json!(items)))
}

async fn me_defects(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_session_user(&auth, &jar, &headers).await?;
    if visible_depts(&user, REPORT_DEFECTS).is_none() {
        return Err(forbidden(&[REPORT_DEFECTS]));
    }
    let rows = sqlx::query(
        r#"select d.id, d.item_id, i.name as item_name, i.inventory_number, i.category_key, i.department_id,
                  d.description, d.inspection_id, d.finding_name, d.finding_result, d.status, d.resolution,
                  d.reported_by, d.reported_at, d.resolved_at
           from equipment.defect d join equipment.item i on i.id = d.item_id
           where d.reported_by_user_id = $1
           order by d.reported_at desc limit 50"#,
    )
    .bind(user.id.to_string())
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(Json(json!(rows.iter().map(defect_dto_row).collect::<Vec<_>>())))
}

fn defect_dto_row(r: &sqlx::postgres::PgRow) -> Value {
    let finding = match (
        r.get::<Option<String>, _>("inspection_id"),
        r.get::<Option<Value>, _>("finding_name"),
        r.get::<Option<String>, _>("finding_result"),
    ) {
        (Some(inspection_id), Some(name), Some(result)) => json!({ "inspectionId": inspection_id, "name": name, "result": result }),
        _ => Value::Null,
    };
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "itemId": r.get::<Uuid, _>("item_id").to_string(),
        "itemName": r.get::<String, _>("item_name"),
        "inventoryNumber": r.get::<String, _>("inventory_number"),
        "categoryKey": r.get::<String, _>("category_key"),
        "departmentId": r.get::<String, _>("department_id"),
        "description": r.get::<String, _>("description"),
        "finding": finding,
        "status": r.get::<String, _>("status"),
        "resolution": r.get::<String, _>("resolution"),
        "reportedBy": r.get::<String, _>("reported_by"),
        "reportedAt": iso(r.get("reported_at")),
        "resolvedAt": r.get::<Option<DateTime<Utc>>, _>("resolved_at").map(iso),
    })
}

const REPORTS_READ: &str = "incidents.reports.read";
const REPORTS_WRITE: &str = "incidents.reports.write";
const REPORTS_RELEASE: &str = "incidents.reports.release";
const SESSIONS_READ: &str = "training.read";

async fn usage_departments(
    auth: &AuthState,
    user: &AuthedUser,
    id: &str,
    source: &str,
    mode: &str,
) -> ApiResult<Option<Vec<String>>> {
    if source == "incidents" {
        let report = sqlx::query(
            r#"select department_id, unit, status, locked from incidents.report where id = $1::uuid"#,
        )
        .bind(id)
        .fetch_optional(&auth.db.pool)
        .await?
        .ok_or_else(not_found)?;
        let dept: Option<String> = report.get("department_id");
        let releaser = forga_core::access::is_brigade(user, REPORTS_RELEASE);
        if dept.is_none() {
            if !(releaser || forga_core::access::is_brigade(user, REPORTS_READ)) {
                return Err(not_found());
            }
            if mode == "write" && !releaser {
                return Err(forbidden(&[REPORTS_RELEASE]));
            }
            return Ok(None);
        }
        let department_id = dept.unwrap();
        if !(releaser || can_in(user, REPORTS_READ, &department_id) || can_in(user, REPORTS_WRITE, &department_id)) {
            return Err(not_found());
        }
        if mode == "write" && !releaser {
            if !can_in(user, REPORTS_WRITE, &department_id) {
                return Err(forbidden(&[REPORTS_WRITE]));
            }
            if report.get::<bool, _>("locked") {
                return Err(ForgaError::new(StatusCode::FORBIDDEN, "incidents.reportLocked"));
            }
            let status: String = report.get("status");
            if status != "draft" {
                return Err(ForgaError::new(StatusCode::FORBIDDEN, "incidents.notDraft").with_params(json!({ "status": status })));
            }
        }
        return Ok(Some(vec![department_id]));
    }
    let session = sqlx::query(r#"select department_ids, status from training.session where id = $1::uuid"#)
        .bind(id)
        .fetch_optional(&auth.db.pool)
        .await?
        .ok_or_else(not_found)?;
    let deps: Vec<String> = session.get::<Vec<String>, _>("department_ids");
    let can_read = deps.iter().any(|d| can_in(user, SESSIONS_READ, d));
    let can_write = deps.iter().any(|d| can_in(user, "training.attendance", d) || can_in(user, "training.plan", d));
    if !(can_read || can_write) {
        return Err(not_found());
    }
    if mode == "write" {
        if !can_write {
            return Err(forbidden(&["training.attendance", "training.plan"]));
        }
        if session.get::<String, _>("status") == "closed" {
            return Err(ForgaError::conflict("training.closed"));
        }
    }
    Ok(Some(deps))
}

async fn for_usage(auth: &AuthState, report_id: &str, source: &str) -> ApiResult<Vec<Value>> {
    let stock: HashSet<String> = sqlx::query_scalar("select key from equipment.category where tracking = 'stock'")
        .fetch_all(&auth.db.pool)
        .await?
        .into_iter()
        .collect();
    let rows = sqlx::query(
        r#"select u.item_id, u.quantity, u.inspect_after, i.name, i.inventory_number, i.category_key
           from equipment.usage u join equipment.item i on i.id = u.item_id
           where u.report_id = $1 and u.source = $2"#,
    )
    .bind(report_id)
    .bind(source)
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let cat: String = r.get("category_key");
            json!({
                "itemId": r.get::<Uuid, _>("item_id").to_string(),
                "name": r.get::<String, _>("name"),
                "inventoryNumber": r.get::<String, _>("inventory_number"),
                "quantity": r.get::<i32, _>("quantity"),
                "inspectAfter": r.get::<bool, _>("inspect_after"),
                "stock": stock.contains(&cat),
            })
        })
        .collect())
}

async fn report_usage(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(report_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_session_user(&auth, &jar, &headers).await?;
    usage_departments(&auth, &user, &report_id, "incidents", "read").await?;
    Ok(Json(json!(for_usage(&auth, &report_id, "incidents").await?)))
}

async fn session_usage(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_session_user(&auth, &jar, &headers).await?;
    usage_departments(&auth, &user, &session_id, "training", "read").await?;
    Ok(Json(json!(for_usage(&auth, &session_id, "training").await?)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageEntry {
    item_id: String,
    #[serde(default = "one")]
    quantity: i64,
    #[serde(default)]
    inspect_after: bool,
}

fn one() -> i64 {
    1
}

async fn set_usage(
    auth: &AuthState,
    user: &AuthedUser,
    report_id: &str,
    source: &str,
    input: Vec<UsageEntry>,
) -> ApiResult<Vec<Value>> {
    let departments = usage_departments(auth, user, report_id, source, "write").await?;
    let ids: Vec<Uuid> = input
        .iter()
        .map(|u| parse_uuid("itemId", &u.item_id))
        .collect::<ApiResult<_>>()?;
    let mut tx = auth.db.pool.begin().await?;
    let items = sqlx::query("select id, inventory_number, department_id, category_key, status from equipment.item where id = any($1)")
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await?;
    let stock: HashSet<String> = sqlx::query_scalar("select key from equipment.category where tracking = 'stock'")
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
    for u in &input {
        let item = items
            .iter()
            .find(|r| r.get::<Uuid, _>("id").to_string() == u.item_id)
            .ok_or_else(|| bad("equipment.unknownItem", json!({})))?;
        if item.get::<String, _>("status") == "retired" {
            return Err(bad("equipment.unknownItem", json!({})));
        }
        let dept: String = item.get("department_id");
        let cat: String = item.get("category_key");
        if let Some(deps) = &departments {
            if !deps.contains(&dept) && !stock.contains(&cat) {
                return Err(bad(
                    "equipment.otherDepartment",
                    json!({ "item": item.get::<String, _>("inventory_number") }),
                ));
            }
        }
        if u.quantity < 1 {
            return Err(invalid("quantity", "Too small: expected number to be >=1"));
        }
    }
    sqlx::query("delete from equipment.usage where report_id = $1 and source = $2")
        .bind(report_id)
        .bind(source)
        .execute(&mut *tx)
        .await?;
    for u in &input {
        let item_id = Uuid::parse_str(&u.item_id).unwrap();
        sqlx::query(
            r#"insert into equipment.usage (id, report_id, source, item_id, quantity, inspect_after)
               values ($1, $2, $3, $4, $5, $6)"#,
        )
        .bind(Uuid::now_v7())
        .bind(report_id)
        .bind(source)
        .bind(item_id)
        .bind(u.quantity as i32)
        .bind(u.inspect_after)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    for_usage(auth, report_id, source).await
}

async fn set_report_usage(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(report_id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let input: Vec<UsageEntry> = parse_body(body)?;
    Ok((StatusCode::OK, Json(json!(set_usage(&auth, &user, &report_id, "incidents", input).await?))))
}

async fn set_session_usage(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let input: Vec<UsageEntry> = parse_body(body)?;
    Ok((StatusCode::OK, Json(json!(set_usage(&auth, &user, &session_id, "training", input).await?))))
}

