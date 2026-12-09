//! Organization chart: one definition per installation (setting `masterdata.organization-chart`, not reachable through
//! the generic settings API) plus the current holders of the offices.
//!
//! The definition separates structure (groups, columns, rows, boxes, links, bindings) from layout; the server treats it as
//! a document: it checks size, nesting, colours and that every binding points to an existing office and department. The
//! schema itself lives in `masterdata-contracts` (zod) and the layout in the web part.
//!
//! - `GET    /api/masterdata/organization-chart[?on=YYYY-MM-DD]`: definition, current assignments, `namesVisible`, `canManage`
//! - `PUT    /api/masterdata/organization-chart`: stores the definition (brigade-wide `masterdata.organization.manage`)
//! - `DELETE /api/masterdata/organization-chart`
//! - `POST   /api/masterdata/organization-chart/import`: draw.io file -> definition draft (not stored)
//!
//! Names are personal data: assignments are returned only for persons the user may see in the directory
//! (`masterdata.persons.directory` or `.read`, department-scoped like the person list); without any of both permissions the
//! list stays empty and `namesVisible` is false.

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::Json;
use axum_extra::extract::CookieJar;
use forga_core::access::Grant;
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use forga_core::guard::{require_csrf_for, require_user};
use forga_core::history::HistoryActor;
use serde_json::{json, Value};
use sqlx::Row;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use crate::organization_chart_import as drawio;
use crate::common::{audit, bad_request, Scope, ORGANIZATION_MANAGE, PERSONS_READ};

const SECTION: &str = "masterdata.organization-chart";
const DIRECTORY: &str = "masterdata.persons.directory";
/// Size of the stored document (serialized).
const MAX_BYTES: usize = 1_500_000;
const MAX_STRING: usize = 2000;
const MAX_DEPTH: usize = 14;
/// Keys whose value is a colour (`#rgb`, `#rrggbb`, `none`, or a palette key of the groups).
const COLOR_KEYS: &[&str] = &["fill", "stroke", "color", "fontColor"];

fn invalid(code: &str) -> forga_core::error::ForgaError {
    bad_request(code, json!({}))
}

fn is_color(value: &str) -> bool {
    value == "none"
        || matches!(value, "blue" | "green" | "red" | "orange" | "purple" | "teal" | "grey")
        || (value.starts_with('#')
            && matches!(value.len(), 4 | 7 | 9)
            && value[1..].chars().all(|c| c.is_ascii_hexdigit()))
}

/// Structure checks that need no knowledge of the schema; collects the bindings for the reference check.
fn walk(value: &Value, depth: usize, bindings: &mut Vec<(String, Option<String>)>) -> ApiResult<()> {
    if depth > MAX_DEPTH {
        return Err(invalid("orgchart.invalidDefinition"));
    }
    match value {
        Value::String(s) if s.chars().count() > MAX_STRING => Err(invalid("orgchart.invalidDefinition")),
        Value::Array(items) => {
            if items.len() > 5000 {
                return Err(invalid("orgchart.tooLarge"));
            }
            items.iter().try_for_each(|v| walk(v, depth + 1, bindings))
        }
        Value::Object(map) => {
            for (key, v) in map {
                if COLOR_KEYS.contains(&key.as_str()) {
                    if let Some(s) = v.as_str() {
                        if !is_color(s) {
                            return Err(invalid("orgchart.invalidColor"));
                        }
                    }
                }
                if key == "binding" && !v.is_null() {
                    let office = v.get("office").and_then(Value::as_str).filter(|o| !o.is_empty());
                    let Some(office) = office else {
                        return Err(invalid("orgchart.invalidBinding"));
                    };
                    let dept = match v.get("departmentId") {
                        None | Some(Value::Null) => None,
                        Some(Value::String(d)) => Some(d.clone()),
                        Some(_) => return Err(invalid("orgchart.invalidBinding")),
                    };
                    bindings.push((office.to_string(), dept));
                }
                walk(v, depth + 1, bindings)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Validates a definition document; returns it unchanged.
pub async fn validate_definition(pool: &sqlx::PgPool, definition: &Value) -> ApiResult<()> {
    let Some(map) = definition.as_object() else {
        return Err(invalid("orgchart.invalidDefinition"));
    };
    if map.get("version").and_then(Value::as_i64) != Some(1) {
        return Err(invalid("orgchart.invalidDefinition"));
    }
    if !matches!(map.get("kind").and_then(Value::as_str), Some("structured" | "imported")) {
        return Err(invalid("orgchart.invalidDefinition"));
    }
    if serde_json::to_string(definition).map(|s| s.len()).unwrap_or(usize::MAX) > MAX_BYTES {
        return Err(invalid("orgchart.tooLarge"));
    }
    let mut bindings = Vec::new();
    walk(definition, 0, &mut bindings)?;
    if bindings.is_empty() {
        return Ok(());
    }
    let offices: HashSet<String> =
        sqlx::query_scalar(r#"select key from masterdata.catalog_entry where kind = 'office'"#)
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();
    let departments: HashSet<String> = sqlx::query_scalar(r#"select id::text from masterdata.department"#)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
    for (office, department) in bindings {
        if !offices.contains(&office) {
            return Err(bad_request("orgchart.unknownOffice", json!({ "office": office })));
        }
        if let Some(d) = department {
            if !departments.contains(&d) {
                return Err(invalid("masterdata.unknownDepartment"));
            }
        }
    }
    Ok(())
}

async fn stored_definition(pool: &sqlx::PgPool) -> ApiResult<Value> {
    let stored: Option<Value> = sqlx::query_scalar("select value from core.setting where section = $1")
        .bind(SECTION)
        .fetch_optional(pool)
        .await?;
    Ok(stored.and_then(|v| v.get("definition").cloned()).unwrap_or(Value::Null))
}

/// Departments the user sees persons of: `None` = brigade-wide, `Some(empty)` = nobody.
fn visible_departments(scope: &Scope) -> (bool, Option<Vec<Uuid>>) {
    let has_any = scope.grant(PERSONS_READ).is_some() || scope.grant(DIRECTORY).is_some();
    if !has_any {
        return (false, Some(vec![]));
    }
    if matches!(scope.grant(PERSONS_READ), Some(Grant::Brigade)) || matches!(scope.grant(DIRECTORY), Some(Grant::Brigade)) {
        return (true, None);
    }
    let mut ids: Vec<Uuid> = Vec::new();
    for permission in [PERSONS_READ, DIRECTORY] {
        for id in scope.covered_departments(permission).unwrap_or_default() {
            if let Ok(u) = Uuid::parse_str(&id) {
                if !ids.contains(&u) {
                    ids.push(u);
                }
            }
        }
    }
    (true, Some(ids))
}

/// `GET /api/masterdata/organization-chart`
pub async fn get_chart(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let on = match q.get("on").filter(|v| !v.is_empty()) {
        Some(v) if crate::form::is_iso_date(v) => v.clone(),
        Some(_) => return Err(invalid("validation.failed")),
        None => forga_core::validate::berlin_today(),
    };
    let on_date = chrono::NaiveDate::parse_from_str(&on, "%Y-%m-%d").map_err(|_| invalid("validation.failed"))?;
    let definition = stored_definition(&auth.db.pool).await?;
    let can_manage = scope.is_brigade(ORGANIZATION_MANAGE);
    let (names_visible, visible) = visible_departments(&scope);
    let mut assignments: Vec<Value> = Vec::new();
    // Only the offices of the definition would suffice; the list is small and keeps the document schema out of the server.
    if names_visible && !definition.is_null() {
        let not_restricted = forga_core::privacy::not_restricted_sql(&auth.db.pool, "p.id::text").await;
        let sql = format!(
            r#"select o.office, o.department_id, p.id, p.first_name, p.last_name
               from masterdata.office_assignment o
               join masterdata.person p on p.id = o.person_id
               where o."from" <= $1 and (o."to" is null or o."to" >= $1)
                 and p.status <> 'left'
                 and ($2::uuid[] is null or exists (
                       select 1 from masterdata.membership m
                        where m.person_id = p.id and m.department_id = any($2::uuid[])
                          and m."from" <= $1 and (m."to" is null or m."to" >= $1)))
                 {not_restricted}
               order by p.last_name, p.first_name, p.id"#
        );
        let rows = sqlx::query(&sql).bind(on_date).bind(visible).fetch_all(&auth.db.pool).await?;
        let mut grouped: Vec<((String, Option<String>), Vec<Value>)> = Vec::new();
        for r in rows {
            let key = (r.get::<String, _>("office"), r.get::<Option<String>, _>("department_id"));
            let person = json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "firstName": r.get::<String, _>("first_name"),
                "lastName": r.get::<String, _>("last_name"),
            });
            match grouped.iter_mut().find(|(k, _)| *k == key) {
                Some((_, people)) => people.push(person),
                None => grouped.push((key, vec![person])),
            }
        }
        assignments = grouped
            .into_iter()
            .map(|((office, department_id), persons)| {
                json!({ "office": office, "departmentId": department_id, "persons": persons })
            })
            .collect();
    }
    Ok(Json(json!({
        "definition": definition,
        "assignments": assignments,
        "namesVisible": names_visible,
        "canManage": can_manage,
        "on": on,
    })))
}

/// `PUT /api/masterdata/organization-chart`: body `{ definition }`.
pub async fn put_chart(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    scope.require_brigade(ORGANIZATION_MANAGE)?;
    let definition = body.get("definition").cloned().ok_or_else(|| invalid("validation.failed"))?;
    validate_definition(&auth.db.pool, &definition).await?;
    forga_core::settings_change::set_section(
        &auth.db.pool,
        &HistoryActor::from(&user),
        SECTION,
        json!({ "definition": definition }),
        &[],
        auth.config.secret_key.as_deref(),
    )
    .await?;
    audit(
        &auth.db.pool,
        &user,
        "masterdata.organization-chart-saved",
        json!({ "kind": definition.get("kind") }),
    )
    .await?;
    Ok(Json(json!({ "definition": definition })))
}

/// `DELETE /api/masterdata/organization-chart`
pub async fn delete_chart(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    scope.require_brigade(ORGANIZATION_MANAGE)?;
    forga_core::settings_change::set_section(
        &auth.db.pool,
        &HistoryActor::from(&user),
        SECTION,
        json!({ "definition": Value::Null }),
        &[],
        auth.config.secret_key.as_deref(),
    )
    .await?;
    audit(&auth.db.pool, &user, "masterdata.organization-chart-deleted", json!({})).await?;
    Ok(Json(json!({ "definition": Value::Null })))
}

/// `POST /api/masterdata/organization-chart/import`: body `{ xml, fileName? }`. Answers the draft of an imported
/// definition and a summary (boxes, bound, unbound, missing functions); nothing is stored.
pub async fn import_chart(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    scope.require_brigade(ORGANIZATION_MANAGE)?;
    let xml = body.get("xml").and_then(Value::as_str).ok_or_else(|| invalid("validation.failed"))?;
    let file_name = body.get("fileName").and_then(Value::as_str).unwrap_or("");
    let offices: Vec<drawio::Office> = sqlx::query(r#"select key, name from masterdata.catalog_entry where kind = 'office' and active"#)
        .fetch_all(&auth.db.pool)
        .await?
        .iter()
        .map(|r| {
            let name: Value = r.get("name");
            let text = |k: &str| name.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            drawio::Office { key: r.get("key"), de: text("de"), en: text("en") }
        })
        .collect();
    let departments: Vec<drawio::Department> = sqlx::query(r#"select id, name, type from masterdata.department"#)
        .fetch_all(&auth.db.pool)
        .await?
        .iter()
        .map(|r| drawio::Department { id: r.get::<Uuid, _>("id").to_string(), name: r.get("name"), dept_type: r.get("type") })
        .collect();
    let (definition, summary) =
        drawio::import(xml, &offices, &departments, file_name).map_err(|e| invalid(e.code()))?;
    Ok(Json(json!({ "definition": definition, "summary": summary })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors() {
        assert!(is_color("#fff") && is_color("#1ba1e2") && is_color("none"));
        assert!(is_color("red") && !is_color("crimson") && !is_color("url(#x)") && !is_color("#12"));
    }

    #[test]
    fn walk_rejects_bad_colors_and_collects_bindings() {
        let mut found = Vec::new();
        let ok = json!({ "boxes": [{ "binding": { "office": "commander", "departmentId": null }, "fill": "#abc" }] });
        walk(&ok, 0, &mut found).unwrap();
        assert_eq!(found, vec![("commander".to_string(), None)]);
        assert!(walk(&json!({ "fill": "javascript:x" }), 0, &mut found).is_err());
        assert!(walk(&json!({ "binding": { "departmentId": null } }), 0, &mut found).is_err());
        let deep = (0..20).fold(json!(1), |acc, _| json!([acc]));
        assert!(walk(&deep, 0, &mut found).is_err());
    }
}
