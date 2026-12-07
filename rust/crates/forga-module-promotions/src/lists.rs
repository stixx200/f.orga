//! Nest `PromotionsLists` – ListRegistry templates.

use forga_core::access::{can_in, grant, Grant};
use forga_core::auth::AuthedUser;
use forga_core::lists::{
    list_column, list_param, list_param_required, list_title, meta_from_catalog,
    register_choice_parameter, register_list, ListData,
};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::write::restricted_ids;

const READ: &str = "promotions.read";

/// Nest `visibleEntries` / candidates `visible(departmentIds)`.
fn can_see_department(user: &AuthedUser, department_id: Option<&str>) -> bool {
    match grant(user, READ) {
        Some(Grant::Brigade) => true,
        Some(Grant::Departments(_)) => department_id.is_some_and(|d| can_in(user, READ, d)),
        None => false,
    }
}

fn decision_label(decision: &str, language: &str) -> &'static str {
    match (decision, language == "en") {
        ("promote", true) => "promote",
        ("promote", false) => "befördern",
        ("defer", true) => "deferred",
        ("defer", false) => "zurückgestellt",
        ("reject", true) => "not promoted",
        ("reject", false) => "nicht befördern",
        ("open", true) => "Open",
        _ => "Offen",
    }
}

/// Registers promotions list templates.
pub fn register_lists() {
    register_list_template();
    register_candidates();
    register_choice_parameter("promotions.list", "listId", |auth, _user, query, _language| async move {
        let words: Vec<String> = query
            .split_whitespace()
            .filter(|w| !w.is_empty())
            .map(|w| w.to_lowercase())
            .collect();
        let rows = sqlx::query(
            r#"select id::text as id, title, reference_date::text as reference_date
               from promotions.promotion_list order by reference_date desc"#,
        )
        .fetch_all(&auth.db.pool)
        .await?;
        let mut options = Vec::new();
        for r in rows {
            let title: String = r.get("title");
            if !words.is_empty() && !words.iter().all(|w| title.to_lowercase().contains(w)) {
                continue;
            }
            options.push(json!({
                "value": r.get::<String, _>("id"),
                "label": title,
                "description": r.get::<String, _>("reference_date"),
            }));
            if options.len() >= 50 {
                break;
            }
        }
        Ok(Value::Array(options))
    });
}

fn register_list_template() {
    let meta = meta_from_catalog("promotions.list", READ, true)
        .expect("catalog")
        .with_description(
            "Vorschläge einer Liste mit Grundlage und Entscheidung, gesamt oder je Abteilung",
            "Proposals of a list with basis and decision, in total or per department",
        )
        .with_orientation("landscape")
        .with_parameters(vec![
            list_param_required("listId", "Beförderungsliste", "Promotion list", "choice"),
            list_param("departmentId", "Abteilung", "Department", "department"),
        ]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", Some(1.3), None),
        list_column("rank", "Dienstgrad", "Rank", None, None),
        list_column("since", "seit", "since", None, None),
        list_column("target", "Beförderung zum", "Promotion to", None, None),
        list_column("basis", "Grundlage", "Basis", Some(3.0), None),
        list_column("decision", "Entscheidung", "Decision", Some(1.2), None),
        list_column("comment", "Bemerkung", "Comment", Some(2.0), None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let Some(list_id) = params.get("listId").and_then(Value::as_str) else {
                return Ok(ListData {
                    title: list_title(&name, &language),
                    subtitle: None,
                    columns,
                    rows: json!([]),
                    personal_data: true,
                    purpose: None,
                    person_ids: None,
                });
            };
            let Ok(uuid) = Uuid::parse_str(list_id) else {
                return Ok(ListData {
                    title: list_title(&name, &language),
                    subtitle: None,
                    columns,
                    rows: json!([]),
                    personal_data: true,
                    purpose: None,
                    person_ids: None,
                });
            };
            let row = sqlx::query(
                r#"select title, reference_date, entries from promotions.promotion_list where id = $1"#,
            )
            .bind(uuid)
            .fetch_optional(&auth.db.pool)
            .await?;
            let Some(list) = row else {
                return Ok(ListData {
                    title: list_title(&name, &language),
                    subtitle: None,
                    columns,
                    rows: json!([]),
                    personal_data: true,
                    purpose: None,
                    person_ids: None,
                });
            };
            let title: String = list.get("title");
            let reference: String = list.get("reference_date");
            let entries: Value = list.get("entries");
            let dept_filter = params.get("departmentId").and_then(Value::as_str);
            let restricted = restricted_ids(&auth.db.pool).await.unwrap_or_default();
            let departments: std::collections::HashMap<String, String> = sqlx::query(
                r#"select id::text as id, name from masterdata.department"#,
            )
            .fetch_all(&auth.db.pool)
            .await?
            .into_iter()
            .map(|r| (r.get("id"), r.get("name")))
            .collect();
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = entries
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|e| {
                    let pid = e.get("personId").and_then(Value::as_str).unwrap_or("");
                    if restricted.contains(pid) {
                        return false;
                    }
                    let dept_id = e.get("departmentId").and_then(Value::as_str);
                    if !can_see_department(&user, dept_id) {
                        return false;
                    }
                    dept_filter.is_none_or(|d| dept_id == Some(d))
                })
                .map(|e| {
                    if let Some(pid) = e.get("personId").and_then(Value::as_str) {
                        person_ids.push(pid.to_string());
                    }
                    let dept_id = e.get("departmentId").and_then(Value::as_str).unwrap_or("");
                    let decision = e.get("decision").and_then(Value::as_str).unwrap_or("open");
                    json!({
                        "name": format!("{}, {}",
                            e.get("lastName").and_then(Value::as_str).unwrap_or(""),
                            e.get("firstName").and_then(Value::as_str).unwrap_or("")),
                        "department": departments.get(dept_id).cloned().unwrap_or_default(),
                        "rank": e.get("rank").cloned().unwrap_or(Value::Null),
                        "since": e.get("rankSince").cloned().unwrap_or(Value::Null),
                        "target": e.get("targetRank").cloned().unwrap_or(Value::Null),
                        "basis": e.get("ruleKey").cloned().unwrap_or(json!("manual")),
                        "decision": decision_label(decision, &language),
                        "comment": e.get("comment").cloned().unwrap_or(json!("")),
                    })
                })
                .collect();
            let mut subtitle_parts = vec![
                title,
                format!(
                    "{} {reference}",
                    if language == "en" {
                        "Reference date"
                    } else {
                        "Stichtag"
                    }
                ),
            ];
            if let Some(d) = dept_filter {
                if let Some(n) = departments.get(d) {
                    subtitle_parts.push(n.clone());
                }
            }
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(subtitle_parts.join(" · ")),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_candidates() {
    let meta = meta_from_catalog("promotions.candidates", READ, true)
        .expect("catalog")
        .with_description(
            "Erfüllte und demnächst erfüllte Beförderungen",
            "Promotions fulfilled or fulfilled soon",
        )
        .with_parameters(vec![list_param("on", "Stichtag", "Reference date", "date")]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
        list_column("rank", "Dienstgrad", "Rank", None, None),
        list_column("since", "seit", "since", None, None),
        list_column("target", "Beförderung zum", "Promotion to", None, None),
        list_column("state", "Stand", "State", None, None),
        list_column("metOn", "erfüllt ab", "met on", None, None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let on = params
                .get("on")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    chrono::Utc::now()
                        .with_timezone(&chrono_tz::Europe::Berlin)
                        .format("%Y-%m-%d")
                        .to_string()
                });
            let candidates = crate::candidates_inner(&auth, &on).await?;
            let restricted = restricted_ids(&auth.db.pool).await.unwrap_or_default();
            // Nest: visible(departmentIds) — use all current memberships, not only primary.
            let mut memberships: std::collections::HashMap<String, Vec<String>> =
                std::collections::HashMap::new();
            let person_keys: Vec<String> = candidates
                .iter()
                .filter_map(|c| c.get("personId").and_then(Value::as_str).map(str::to_string))
                .collect();
            if !person_keys.is_empty() {
                let rows = sqlx::query(
                    r#"select person_id::text as person_id, department_id::text as department_id
                       from masterdata.membership
                       where person_id::text = any($1)
                         and "from" <= $2::date
                         and ("to" is null or "to" >= $2::date)"#,
                )
                .bind(&person_keys)
                .bind(&on)
                .fetch_all(&auth.db.pool)
                .await?;
                for r in rows {
                    memberships
                        .entry(r.get("person_id"))
                        .or_default()
                        .push(r.get("department_id"));
                }
            }
            let departments: std::collections::HashMap<String, String> = sqlx::query(
                r#"select id::text as id, name from masterdata.department"#,
            )
            .fetch_all(&auth.db.pool)
            .await?
            .into_iter()
            .map(|r| (r.get("id"), r.get("name")))
            .collect();
            // Rank abbreviation of the catalog, else the name in the language of the list (Nest `abbreviation`).
            let ranks: std::collections::HashMap<String, String> =
                sqlx::query("select key, name, attributes from masterdata.catalog_entry where kind = 'rank'")
                    .fetch_all(&auth.db.pool)
                    .await?
                    .into_iter()
                    .map(|r| {
                        let key: String = r.get("key");
                        let name: Value = r.get("name");
                        let attributes: Value = r.get("attributes");
                        let label = attributes
                            .get("abbreviation")
                            .and_then(Value::as_str)
                            .filter(|a| !a.is_empty())
                            .or_else(|| name.get(language.as_str()).and_then(Value::as_str))
                            .unwrap_or(&key)
                            .to_string();
                        (key, label)
                    })
                    .collect();
            let abbreviation = |key: Option<&str>| key.map(|k| ranks.get(k).cloned().unwrap_or_else(|| k.to_string())).unwrap_or_default();
            let state_label = |state: &str| -> String {
                let (de, en) = match state {
                    "fulfilled" => ("erfüllt", "fulfilled"),
                    "preview" => ("demnächst", "soon"),
                    "missing" => ("offen", "open"),
                    "excluded" => ("ausgeschlossen", "excluded"),
                    "manual" => ("außerhalb der Regel", "outside the rules"),
                    other => return other.to_string(),
                };
                if language == "en" { en } else { de }.to_string()
            };
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = candidates
                .into_iter()
                .filter(|c| {
                    let state = c.get("state").and_then(Value::as_str).unwrap_or("");
                    if state != "fulfilled" && state != "preview" {
                        return false;
                    }
                    let pid = c.get("personId").and_then(Value::as_str).unwrap_or("");
                    if restricted.contains(pid) {
                        return false;
                    }
                    let depts = memberships.get(pid).cloned().unwrap_or_else(|| {
                        c.get("departmentId")
                            .and_then(Value::as_str)
                            .map(|d| vec![d.to_string()])
                            .unwrap_or_default()
                    });
                    depts.iter().any(|d| can_see_department(&user, Some(d)))
                })
                .map(|c| {
                    if let Some(pid) = c.get("personId").and_then(Value::as_str) {
                        person_ids.push(pid.to_string());
                    }
                    let dept_id = c.get("departmentId").and_then(Value::as_str).unwrap_or("");
                    json!({
                        "name": format!("{}, {}",
                            c.get("lastName").and_then(Value::as_str).unwrap_or(""),
                            c.get("firstName").and_then(Value::as_str).unwrap_or("")),
                        "department": departments.get(dept_id).cloned().unwrap_or_default(),
                        "rank": abbreviation(c.get("rank").and_then(Value::as_str)),
                        "since": c.get("rankSince").cloned().unwrap_or(Value::Null),
                        "target": abbreviation(c.get("targetRank").and_then(Value::as_str)),
                        "state": state_label(c.get("state").and_then(Value::as_str).unwrap_or("")),
                        "metOn": c.get("metOn").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(on),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}
