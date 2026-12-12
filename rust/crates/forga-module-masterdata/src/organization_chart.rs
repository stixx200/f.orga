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
fn invalid(code: &str) -> forga_core::error::ForgaError {
    bad_request(code, json!({}))
}

const PALETTE: &[&str] = &["blue", "green", "red", "orange", "purple", "teal", "grey"];
const COORD: f64 = 1_000_000.0;

fn is_hex6(v: &str) -> bool {
    v.len() == 7 && v.starts_with('#') && v[1..].chars().all(|c| c.is_ascii_hexdigit())
}

/// Colour of a scene element: `#rrggbb` or `none` (as zod `ChartScene`).
fn is_scene_color(v: &str) -> bool {
    v == "none" || is_hex6(v)
}

/// Colour of a group: palette key or `#rrggbb` (as zod `ChartColor`).
fn is_group_color(v: &str) -> bool {
    PALETTE.contains(&v) || is_hex6(v)
}

type Map = serde_json::Map<String, Value>;

fn obj(v: &Value) -> ApiResult<&Map> {
    v.as_object().ok_or_else(|| invalid("orgchart.invalidDefinition"))
}

fn list<'a>(map: &'a Map, key: &str, max: usize) -> ApiResult<&'a Vec<Value>> {
    match map.get(key) {
        Some(Value::Array(a)) if a.len() <= max => Ok(a),
        Some(Value::Array(_)) => Err(invalid("orgchart.tooLarge")),
        _ => Err(invalid("orgchart.invalidDefinition")),
    }
}

fn text<'a>(map: &'a Map, key: &str, max: usize) -> ApiResult<&'a str> {
    match map.get(key) {
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= max => Ok(s),
        _ => Err(invalid("orgchart.invalidDefinition")),
    }
}

fn number(map: &Map, key: &str, lo: f64, hi: f64) -> ApiResult<f64> {
    match map.get(key).and_then(Value::as_f64) {
        Some(n) if n.is_finite() && (lo..=hi).contains(&n) => Ok(n),
        _ => Err(invalid("orgchart.invalidDefinition")),
    }
}

fn opt_number(map: &Map, key: &str, lo: f64, hi: f64) -> ApiResult<()> {
    if map.get(key).is_some_and(|v| !v.is_null()) {
        number(map, key, lo, hi)?;
    }
    Ok(())
}

fn color(map: &Map, key: &str, check: fn(&str) -> bool) -> ApiResult<()> {
    match map.get(key).and_then(Value::as_str) {
        Some(c) if check(c) => Ok(()),
        _ => Err(invalid("orgchart.invalidColor")),
    }
}

/// Localized text `{ de?, en? }`: strings of at most 300 characters.
fn chart_text(value: Option<&Value>) -> ApiResult<()> {
    let Some(value) = value else { return Ok(()) };
    let map = obj(value)?;
    for key in ["de", "en"] {
        if let Some(v) = map.get(key) {
            if !v.is_string() || v.as_str().is_some_and(|s| s.chars().count() > 300) {
                return Err(invalid("orgchart.invalidDefinition"));
            }
        }
    }
    Ok(())
}

fn opt_id_ref(map: &Map, key: &str) -> ApiResult<()> {
    match map.get(key) {
        None | Some(Value::Null) | Some(Value::String(_)) => Ok(()),
        _ => Err(invalid("orgchart.invalidDefinition")),
    }
}

/// The limits and formats of the zod schema `ChartDefinition` (masterdata-contracts), checked on the server too.
fn validate_schema(map: &Map) -> ApiResult<()> {
    match map.get("kind").and_then(Value::as_str) {
        Some("structured") => {
            for g in list(map, "groups", 50)? {
                let g = obj(g)?;
                text(g, "id", 64)?;
                color(g, "color", is_group_color)?;
                chart_text(g.get("title"))?;
            }
            for c in list(map, "columns", 60)? {
                let c = obj(c)?;
                text(c, "id", 64)?;
                opt_id_ref(c, "departmentId")?;
                chart_text(c.get("title"))?;
            }
            for r in list(map, "rows", 200)? {
                let r = obj(r)?;
                text(r, "id", 64)?;
                text(r, "office", 255)?;
                if !r.get("group").is_some_and(Value::is_string) {
                    return Err(invalid("orgchart.invalidDefinition"));
                }
                if let Some(scope) = r.get("scope") {
                    if !matches!(scope.as_str(), Some("department" | "brigade" | "all")) {
                        return Err(invalid("orgchart.invalidDefinition"));
                    }
                }
                chart_text(r.get("title"))?;
            }
            for b in list(map, "boxes", 500)? {
                let b = obj(b)?;
                text(b, "id", 64)?;
                opt_id_ref(b, "parent")?;
                chart_text(b.get("title"))?;
                chart_text(b.get("text"))?;
                chart_text(b.get("description"))?;
            }
            Ok(())
        }
        Some("imported") => {
            let scene = map.get("scene").map(obj).transpose()?.ok_or_else(|| invalid("orgchart.invalidDefinition"))?;
            number(scene, "width", 0.0, COORD)?;
            number(scene, "height", 0.0, COORD)?;
            for n in list(scene, "nodes", 3000)? {
                let n = obj(n)?;
                text(n, "id", 64)?;
                if !matches!(n.get("kind").and_then(Value::as_str), Some("band" | "title" | "holder" | "label")) {
                    return Err(invalid("orgchart.invalidDefinition"));
                }
                number(n, "x", -COORD, COORD)?;
                number(n, "y", -COORD, COORD)?;
                number(n, "w", 0.0, COORD)?;
                number(n, "h", 0.0, COORD)?;
                opt_number(n, "fontSize", 6.0, 40.0)?;
                for key in ["fill", "stroke", "color"] {
                    color(n, key, is_scene_color)?;
                }
                chart_text(n.get("text"))?;
                chart_text(n.get("description"))?;
            }
            for e in list(scene, "edges", 3000)? {
                let e = obj(e)?;
                text(e, "id", 64)?;
                color(e, "color", is_scene_color)?;
                opt_number(e, "width", 0.5, 8.0)?;
                let points = list(e, "points", 40)?;
                if points.len() < 2 {
                    return Err(invalid("orgchart.invalidDefinition"));
                }
                for p in points {
                    let ok = p.as_array().is_some_and(|xy| xy.len() == 2 && xy.iter().all(|v| v.as_f64().is_some_and(|n| n.is_finite() && n.abs() <= COORD)));
                    if !ok {
                        return Err(invalid("orgchart.invalidDefinition"));
                    }
                }
            }
            if let Some(legend) = scene.get("legend") {
                let legend = legend.as_array().filter(|l| l.len() <= 50).ok_or_else(|| invalid("orgchart.invalidDefinition"))?;
                for entry in legend {
                    let entry = obj(entry)?;
                    color(entry, "color", is_hex6)?;
                    chart_text(entry.get("title"))?;
                }
            }
            Ok(())
        }
        _ => Err(invalid("orgchart.invalidDefinition")),
    }
}

/// Generic checks (depth, string length) and the bindings for the reference check.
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

/// Validates a definition document.
pub async fn validate_definition(pool: &sqlx::PgPool, definition: &Value) -> ApiResult<()> {
    let Some(map) = definition.as_object() else {
        return Err(invalid("orgchart.invalidDefinition"));
    };
    if map.get("version").and_then(Value::as_i64) != Some(1) {
        return Err(invalid("orgchart.invalidDefinition"));
    }
    if serde_json::to_string(definition).map(|s| s.len()).unwrap_or(usize::MAX) > MAX_BYTES {
        return Err(invalid("orgchart.tooLarge"));
    }
    let mut bindings = Vec::new();
    walk(definition, 0, &mut bindings)?;
    validate_schema(map)?;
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

/// Version of the stored setting (0 = never saved): optimistic locking of `PUT`.
async fn stored_version(pool: &sqlx::PgPool) -> ApiResult<i64> {
    let version: Option<i32> = sqlx::query_scalar("select version from core.setting where section = $1")
        .bind(SECTION)
        .fetch_optional(pool)
        .await?;
    Ok(i64::from(version.unwrap_or(0)))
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
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(on_date).bind(visible).fetch_all(&auth.db.pool).await?;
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
        "version": stored_version(&auth.db.pool).await?,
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
    // `version` of the last read: somebody else saved in between -> 409 (scripts may leave it out).
    if let Some(version) = body.get("version").and_then(Value::as_i64) {
        if version != stored_version(&auth.db.pool).await? {
            return Err(crate::common::conflict("conflict.stale", json!({})));
        }
    }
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
    let offices: Vec<drawio::Office> = sqlx::query(r#"select key, name, active from masterdata.catalog_entry where kind = 'office' order by key"#)
        .fetch_all(&auth.db.pool)
        .await?
        .iter()
        .map(|r| {
            let name: Value = r.get("name");
            let text = |k: &str| name.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            drawio::Office { key: r.get("key"), de: text("de"), en: text("en"), active: r.get("active") }
        })
        .collect();
    let departments: Vec<drawio::Department> = sqlx::query(r#"select id, name, type from masterdata.department order by name, id"#)
        .fetch_all(&auth.db.pool)
        .await?
        .iter()
        .map(|r| drawio::Department { id: r.get::<Uuid, _>("id").to_string(), name: r.get("name"), dept_type: r.get("type") })
        .collect();
    // Parsing runs off the async workers and is time-limited.
    let (xml, file_name) = (xml.to_string(), file_name.to_string());
    let work = tokio::task::spawn_blocking(move || drawio::import(&xml, &offices, &departments, &file_name));
    let result = tokio::time::timeout(std::time::Duration::from_secs(20), work)
        .await
        .map_err(|_| invalid("orgchart.tooLarge"))?
        .map_err(|_| invalid("orgchart.invalidFile"))?;
    let (definition, summary) = result.map_err(|e| invalid(e.code()))?;
    Ok(Json(json!({ "definition": definition, "summary": summary })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors() {
        assert!(is_scene_color("#1ba1e2") && is_scene_color("none"));
        assert!(!is_scene_color("#fff") && !is_scene_color("red") && !is_scene_color("url(#x)"));
        assert!(is_group_color("red") && is_group_color("#336699") && !is_group_color("crimson"));
    }

    fn structured() -> Value {
        json!({ "version": 1, "kind": "structured", "groups": [{ "id": "g1", "title": { "de": "A" }, "color": "blue" }], "columns": [],
                "rows": [{ "id": "r1", "office": "commander", "group": "g1", "scope": "all" }], "boxes": [] })
    }

    fn imported(node: Value) -> Value {
        json!({ "version": 1, "kind": "imported", "scene": { "width": 10, "height": 10, "nodes": [node], "edges": [], "legend": [] } })
    }

    fn node() -> Value {
        json!({ "id": "n1", "kind": "title", "x": 0, "y": 0, "w": 10, "h": 10, "fill": "#ffffff", "stroke": "none", "color": "#000000" })
    }

    #[test]
    fn schema_accepts_valid_and_rejects_malformed_definitions() {
        assert!(validate_schema(structured().as_object().unwrap()).is_ok());
        assert!(validate_schema(imported(node()).as_object().unwrap()).is_ok());
        let bad = |v: Value| validate_schema(v.as_object().unwrap()).is_err();
        // Missing or mistyped arrays, bad scope, too many rows, bad group colour.
        assert!(bad(json!({ "version": 1, "kind": "structured" })));
        assert!(bad({ let mut v = structured(); v["rows"][0]["scope"] = json!("everywhere"); v }));
        assert!(bad({ let mut v = structured(); v["groups"][0]["color"] = json!("crimson"); v }));
        assert!(bad({ let mut v = structured(); v["rows"] = json!((0..201).map(|i| json!({ "id": format!("r{i}"), "office": "o", "group": "g1" })).collect::<Vec<_>>()); v }));
        assert!(bad({ let mut v = structured(); v["boxes"] = json!([{ "id": "b", "title": { "de": "x".repeat(301) } }]); v }));
        // Imported: node ranges, colours, kinds, edges.
        assert!(bad(imported({ let mut n = node(); n["w"] = json!(-1); n })));
        assert!(bad(imported({ let mut n = node(); n["x"] = json!(1e12); n })));
        assert!(bad(imported({ let mut n = node(); n["fontSize"] = json!(500); n })));
        assert!(bad(imported({ let mut n = node(); n["fill"] = json!("#fff"); n })));
        assert!(bad(imported({ let mut n = node(); n["kind"] = json!("script"); n })));
        assert!(bad(json!({ "version": 1, "kind": "imported" })));
        assert!(bad(json!({ "version": 1, "kind": "imported", "scene": { "width": 1, "height": 1, "nodes": [], "edges": [{ "id": "e", "color": "#000000", "points": [[0, 0]] }] } })));
        assert!(bad(json!({ "version": 1, "kind": "imported", "scene": { "width": 1, "height": 1, "nodes": [], "edges": [{ "id": "e", "color": "#000000", "points": [[0, 0], [1, "x"]] }] } })));
        assert!(bad(json!({ "version": 1, "kind": "unknown" })));
    }

    #[test]
    fn walk_limits_depth_and_collects_bindings() {
        let mut found = Vec::new();
        let ok = json!({ "boxes": [{ "binding": { "office": "commander", "departmentId": null } }] });
        walk(&ok, 0, &mut found).unwrap();
        assert_eq!(found, vec![("commander".to_string(), None)]);
        assert!(walk(&json!({ "binding": { "departmentId": null } }), 0, &mut found).is_err());
        let deep = (0..20).fold(json!(1), |acc, _| json!([acc]));
        assert!(walk(&deep, 0, &mut found).is_err());
    }
}
