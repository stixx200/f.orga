//! Shared catalog resolution and access helpers (Nest `ItemsService` / catalog).

use std::collections::{HashMap, HashSet};

use axum::http::StatusCode;
use forga_core::access::{can_in, grant, Grant};
use forga_core::auth::AuthedUser;
use forga_core::error::{ApiResult, ForgaError};
use serde_json::{json, Map, Value};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::due::{with_intervals, LastInspection};

pub const READ: &str = "equipment.read";
pub const WRITE: &str = "equipment.write";
pub const INSPECT: &str = "equipment.inspect";
pub const TRIGGER: &str = "equipment.trigger";
pub const REPORT_DEFECTS: &str = "equipment.defects.report";
pub const SETTINGS: &str = "equipment.settings.manage";
pub const BREATHING_WRITE: &str = "equipment.breathing.write";
pub const BREATHING_INSPECT: &str = "equipment.breathing.inspect";
pub const NOTIFY_DEFECTS: &str = "equipment.defects.notify";
pub const BREATHING_NOTIFY: &str = "equipment.breathing.notify";

pub const ITEM: &str = "equipment.item";
pub const INSPECTION: &str = "equipment.inspection";
pub const DEFECT: &str = "equipment.defect";
pub const CATEGORY: &str = "equipment.category";
pub const EQUIPMENT_TYPE: &str = "equipment.equipment_type";
pub const INSPECTION_TYPE: &str = "equipment.inspection_type";
pub const INSPECTION_TYPE_ATTACHMENTS: &str = "equipment.inspection-type";

pub const EARLIEST: &str = "1900-01-01";

/// Nest `equipmentGroupKey`: files of items with the same category, type and name share this id.
pub fn equipment_group_key(category_key: &str, type_key: Option<&str>, name: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(category_key.as_bytes());
    hasher.update([0]);
    hasher.update(type_key.unwrap_or("").as_bytes());
    hasher.update([0]);
    hasher.update(name.trim().as_bytes());
    let hex: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!("group:{hex}")
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Write,
    Inspect,
    Trigger,
}

pub fn bad(code: &str, params: Value) -> ForgaError {
    ForgaError::bad_request(code).with_params(params)
}

pub fn not_found() -> ForgaError {
    ForgaError::not_found()
}

pub fn forbidden(permissions: &[&str]) -> ForgaError {
    let mut error = ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden");
    error.body.permissions = Some(permissions.iter().map(|p| (*p).to_string()).collect());
    error
}

/// Department filter for list queries: `None` = brigade-wide (no SQL filter), empty = no access.
pub fn visible_depts(user: &AuthedUser, permission: &str) -> Option<Option<Vec<String>>> {
    match grant(user, permission) {
        Some(Grant::Brigade) => Some(None),
        Some(Grant::Departments(ids)) if !ids.is_empty() => Some(Some(ids)),
        _ => None,
    }
}

pub fn may(user: &AuthedUser, action: Action, department_id: &str, breathing: bool) -> bool {
    match action {
        Action::Trigger => {
            can_in(user, TRIGGER, department_id)
                || can_in(user, INSPECT, department_id)
                || (breathing && can_in(user, BREATHING_INSPECT, department_id))
        }
        Action::Write => can_in(user, WRITE, department_id) || (breathing && can_in(user, BREATHING_WRITE, department_id)),
        Action::Inspect => can_in(user, INSPECT, department_id) || (breathing && can_in(user, BREATHING_INSPECT, department_id)),
    }
}

pub fn require_may(user: &AuthedUser, action: Action, department_id: &str, breathing: bool) -> ApiResult<()> {
    if may(user, action, department_id, breathing) {
        return Ok(());
    }
    let permissions: &[&str] = match action {
        Action::Write => &[WRITE, BREATHING_WRITE],
        Action::Trigger => &[TRIGGER, INSPECT, BREATHING_INSPECT],
        Action::Inspect => &[INSPECT, BREATHING_INSPECT],
    };
    Err(forbidden(permissions))
}

pub async fn is_breathing(conn: &mut PgConnection, category_key: &str) -> ApiResult<bool> {
    Ok(sqlx::query_scalar("select exists(select 1 from equipment.category where key = $1 and breathing_apparatus)")
        .bind(category_key)
        .fetch_one(conn)
        .await?)
}

pub async fn breathing_categories(pool: &PgPool) -> ApiResult<HashSet<String>> {
    let rows = sqlx::query_scalar::<_, String>("select key from equipment.category where breathing_apparatus")
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

/// Catalog entry as Nest `InspectionType` JSON.
pub fn catalog_type_json(r: &sqlx::postgres::PgRow) -> Value {
    json!({
        "key": r.get::<String, _>("key"),
        "name": r.get::<Value, _>("name"),
        "intervalMonths": r.get::<Option<i32>, _>("interval_months"),
        "trigger": r.get::<String, _>("trigger"),
        "inspector": r.get::<String, _>("inspector"),
        "checklist": r.get::<Value, _>("checklist"),
        "form": r.get::<Value, _>("form"),
    })
}

pub async fn load_catalog(pool: &PgPool) -> ApiResult<HashMap<String, Value>> {
    let rows = sqlx::query(
        r#"select key, name, interval_months, trigger, inspector, checklist, form
           from equipment.inspection_type"#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| (r.get::<String, _>("key"), catalog_type_json(&r))).collect())
}

pub async fn load_catalog_conn(conn: &mut PgConnection) -> ApiResult<HashMap<String, Value>> {
    let rows = sqlx::query(
        r#"select key, name, interval_months, trigger, inspector, checklist, form
           from equipment.inspection_type"#,
    )
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().map(|r| (r.get::<String, _>("key"), catalog_type_json(&r))).collect())
}

pub async fn type_inspection_keys(pool: &PgPool) -> ApiResult<HashMap<String, Vec<String>>> {
    let rows = sqlx::query("select key, inspection_keys from equipment.equipment_type")
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let key: String = r.get("key");
            let keys = json_string_keys(r.get("inspection_keys"));
            (key, keys)
        })
        .collect())
}

pub async fn type_inspection_keys_conn(conn: &mut PgConnection) -> ApiResult<HashMap<String, Vec<String>>> {
    let rows = sqlx::query("select key, inspection_keys from equipment.equipment_type")
        .fetch_all(&mut *conn)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let key: String = r.get("key");
            let keys = json_string_keys(r.get("inspection_keys"));
            (key, keys)
        })
        .collect())
}

/// JSON array of strings (catalog keys), or legacy embedded objects with `key`.
pub fn json_string_keys(value: Value) -> Vec<String> {
    value
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    x.as_str()
                        .map(str::to_string)
                        .or_else(|| x.get("key").and_then(Value::as_str).map(str::to_string))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn resolve_keys(
    own_keys: Option<&Value>,
    type_key: Option<&str>,
    type_keys: &HashMap<String, Vec<String>>,
) -> (Vec<String>, bool) {
    match own_keys {
        Some(v) if !v.is_null() => (json_string_keys(v.clone()), true),
        _ => (
            type_key.and_then(|k| type_keys.get(k).cloned()).unwrap_or_default(),
            false,
        ),
    }
}

pub fn inspections_from_keys(keys: &[String], catalog: &HashMap<String, Value>, overrides: &Map<String, Value>) -> Vec<Value> {
    let list: Vec<Value> = keys.iter().filter_map(|k| catalog.get(k).cloned()).collect();
    with_intervals(&list, overrides)
}

pub async fn last_inspections(pool: &PgPool, ids: &[Uuid]) -> ApiResult<HashMap<Uuid, HashMap<String, LastInspection>>> {
    let mut last_by_item: HashMap<Uuid, HashMap<String, LastInspection>> = HashMap::new();
    if ids.is_empty() {
        return Ok(last_by_item);
    }
    let insp = sqlx::query(
        r#"select item_id, inspection_key, date, next_due_on, result
           from equipment.inspection
           where cancelled = false and item_id = any($1)
           order by date desc, id desc"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    for r in insp {
        let item_id: Uuid = r.get("item_id");
        let key: String = r.get("inspection_key");
        let per = last_by_item.entry(item_id).or_default();
        per.entry(key).or_insert(LastInspection {
            date: r.get("date"),
            next_due_on: r.get("next_due_on"),
            result: r.get("result"),
        });
    }
    Ok(last_by_item)
}

pub async fn open_defect_counts(pool: &PgPool, ids: &[Uuid]) -> ApiResult<HashMap<Uuid, i64>> {
    let mut open_defects: HashMap<Uuid, i64> = HashMap::new();
    if ids.is_empty() {
        return Ok(open_defects);
    }
    let defs = sqlx::query(
        r#"select item_id, count(*)::bigint as n
           from equipment.defect
           where status in ('reported', 'in-progress') and item_id = any($1)
           group by item_id"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    for r in defs {
        open_defects.insert(r.get("item_id"), r.get("n"));
    }
    Ok(open_defects)
}

pub fn localized(name: &Value) -> Value {
    json!({
        "de": name.get("de").and_then(Value::as_str).unwrap_or(""),
        "en": name.get("en").and_then(Value::as_str).unwrap_or(""),
    })
}

/// Nest `RESULT_NAMES` for inspection findings shown in defect text.
fn result_name(result: &str, language: &str) -> &'static str {
    let (de, en) = match result {
        "passed" => ("bestanden", "passed"),
        "passed-with-defects" => ("mit Mängeln", "with defects"),
        "failed" => ("nicht bestanden", "failed"),
        _ => ("", ""),
    };
    if language == "en" {
        en
    } else {
        de
    }
}

/// Nest `defectText`: free-text description, or for an inspection finding
/// `"<type name>: <notes or result name>"`.
pub fn defect_text(
    description: &str,
    finding_name: Option<&Value>,
    finding_result: Option<&str>,
    language: &str,
) -> String {
    let Some(name) = finding_name.filter(|v| v.is_object()) else {
        return description.to_string();
    };
    let label = name
        .get(language)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| name.get("de").and_then(Value::as_str))
        .unwrap_or("");
    let detail = if description.is_empty() {
        finding_result.map(|r| result_name(r, language)).unwrap_or("").to_string()
    } else {
        description.to_string()
    };
    format!("{label}: {detail}")
}

pub async fn qualification_warning(
    pool: &PgPool,
    inspector: &str,
    inspector_person_id: Option<&str>,
    inspector_company: &str,
    date: &str,
    breathing: bool,
) -> ApiResult<bool> {
    // A type that needs more than a plain user without any inspector (neither a person nor a company) warns, too.
    if inspector != "user" && inspector_person_id.is_none() && inspector_company.trim().is_empty() {
        return Ok(true);
    }
    let expected = match inspector {
        "competent-person" => Some(if breathing {
            "breathing-apparatus-officer"
        } else {
            "equipment-officer"
        }),
        _ => None,
    };
    let (Some(expected), Some(person_id)) = (expected, inspector_person_id) else {
        return Ok(false);
    };
    let ok: bool = sqlx::query_scalar(
        r#"select exists(
             select 1 from masterdata.person_qualification
             where person_id = $1::uuid and qualification = $2
               and acquired_on <= $3::date
               and (valid_until is null or valid_until >= $3::date)
           )"#,
    )
    .bind(person_id)
    .bind(expected)
    .bind(date)
    .fetch_one(pool)
    .await
    .unwrap_or(false);
    Ok(!ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defect_text_free_description() {
        assert_eq!(defect_text("Hose torn", None, None, "de"), "Hose torn");
    }

    #[test]
    fn defect_text_finding_with_notes() {
        let name = json!({ "de": "Prüfung nach Gebrauch", "en": "After-use inspection" });
        assert_eq!(
            defect_text("leaks", Some(&name), Some("failed"), "de"),
            "Prüfung nach Gebrauch: leaks"
        );
        assert_eq!(
            defect_text("leaks", Some(&name), Some("failed"), "en"),
            "After-use inspection: leaks"
        );
    }

    #[test]
    fn defect_text_finding_falls_back_to_result_name() {
        let name = json!({ "de": "Prüfung nach Gebrauch", "en": "After-use inspection" });
        assert_eq!(
            defect_text("", Some(&name), Some("failed"), "de"),
            "Prüfung nach Gebrauch: nicht bestanden"
        );
        assert_eq!(
            defect_text("", Some(&name), Some("passed-with-defects"), "en"),
            "After-use inspection: with defects"
        );
    }
}
