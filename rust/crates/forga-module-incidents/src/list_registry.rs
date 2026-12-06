//! Nest `IncidentsLists` – ListRegistry templates.

use std::collections::{HashMap, HashSet};

use forga_core::lists::{
    list_column, list_param, list_title, meta_from_catalog, register_list, ListData, ListParamDef,
};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::access::{can_read, READ};
use crate::report_value;

fn department_param() -> ListParamDef {
    list_param("departmentId", "Abteilung", "Department", "department")
}

fn period_params() -> Vec<ListParamDef> {
    vec![
        list_param("from", "Von", "From", "date"),
        list_param("to", "Bis", "To", "date"),
        department_param(),
    ]
}

fn period_defaults(params: &Value) -> (String, String) {
    let year = chrono::Utc::now()
        .with_timezone(&chrono_tz::Europe::Berlin)
        .format("%Y")
        .to_string();
    let from = params
        .get("from")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{year}-01-01"));
    let to = params
        .get("to")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{year}-12-31"));
    (from, to)
}

fn status_label(status: &str, language: &str) -> String {
    let (de, en) = match status {
        "draft" => ("Entwurf", "Draft"),
        "review" => ("Zur Prüfung", "For review"),
        "released-compensation" => ("Freigegeben (Entschädigung)", "Released (compensation)"),
        "released-billing" => ("Freigegeben (Abrechnung)", "Released (billing)"),
        other => return other.to_string(),
    };
    if language == "en" { en } else { de }.into()
}

/// Registers incidents ListRegistry templates.
pub fn register_lists() {
    register_open_reports();
    register_incidents();
    register_per_department();
    register_hours_per_person();
}

/// Nest `toLocaleString(locale, { dateStyle: 'short', timeStyle: 'short', timeZone: 'Europe/Berlin' })`:
/// `24.10.26, 01:30` (de-DE), `24/10/2026, 01:30` (en-GB).
fn short_date_time(ts: chrono::DateTime<chrono::Utc>, language: &str) -> String {
    let local = ts.with_timezone(&chrono_tz::Europe::Berlin);
    if language == "en" {
        local.format("%d/%m/%Y, %H:%M").to_string()
    } else {
        local.format("%d.%m.%y, %H:%M").to_string()
    }
}

/// Name of a unit (Nest `IncidentUnitsRegistry`: the duty officer unit is shown as "EvD").
fn unit_label(unit: &str) -> String {
    match unit {
        "duty-officer" => "EvD".to_string(),
        other => other.to_string(),
    }
}

fn register_open_reports() {
    let meta = meta_from_catalog("incidents.open-reports", READ, true)
        .expect("catalog")
        .with_orientation("landscape")
        .with_parameters(vec![department_param()]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("author", "Verfasser", "Author", Some(1.5), None),
        list_column("department", "Abteilung", "Department", Some(1.3), None),
        list_column("dispatchNumber", "Leitstellen-Nr.", "Dispatch no.", Some(1.2), None),
        list_column("alarmedAt", "Alarmierung", "Alarm", None, None),
        list_column("keyword", "Stichwort", "Keyword", None, None),
        list_column("status", "Status", "Status", None, None),
        list_column("errors", "Fehler", "Errors", Some(0.6), Some("right")),
        list_column("warnings", "Warnungen", "Warnings", Some(0.7), Some("right")),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let rows_db = sqlx::query(
                r#"select r.id, r.number, r.status, r.department_id, r.unit, r.author_person_id,
                          r.alarmed_at, i.dispatch_number, i.alarm_keyword,
                          d.name as department_name,
                          p.last_name, p.first_name
                   from incidents.report r
                   join incidents.incident i on i.id = r.incident_id
                   left join masterdata.department d on d.id::text = r.department_id
                   left join masterdata.person p on p.id::text = r.author_person_id
                   where r.status in ('draft', 'review')
                   order by r.alarmed_at asc"#,
            )
            .fetch_all(&auth.db.pool)
            .await?;
            let author_candidates: Vec<String> = rows_db
                .iter()
                .filter_map(|r| r.get::<Option<String>, _>("author_person_id"))
                .collect();
            // Nest: Art. 18 restricted authors are not named (while privacy is active).
            let restricted =
                forga_core::privacy::restricted_ids(&auth.db.pool, Some(&author_candidates)).await?;
            let mut person_ids = Vec::new();
            let mut rows: Vec<Value> = Vec::new();
            for r in rows_db {
                let dept: Option<String> = r.get("department_id");
                let unit: Option<String> = r.get("unit");
                if !can_read(&user, dept.as_deref(), unit.as_deref()) {
                    continue;
                }
                if let Some(filter) = department_id {
                    if dept.as_deref() != Some(filter) {
                        continue;
                    }
                }
                let author_id = r.get::<Option<String>, _>("author_person_id");
                let named = author_id
                    .as_ref()
                    .is_some_and(|id| !restricted.contains(id));
                let author = if named {
                    match (
                        r.get::<Option<String>, _>("last_name"),
                        r.get::<Option<String>, _>("first_name"),
                    ) {
                        (Some(l), Some(f)) => format!("{l}, {f}"),
                        _ => "–".into(),
                    }
                } else {
                    "–".into()
                };
                if named {
                    if let Some(pid) = author_id {
                        person_ids.push(pid);
                    }
                }
                let report_id: Uuid = r.get("id");
                let dto = report_value(&auth, report_id, None).await?;
                let findings = dto
                    .get("findings")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let errors = findings
                    .iter()
                    .filter(|f| f.get("level").and_then(Value::as_str) == Some("error"))
                    .count() as i64;
                let warnings = findings
                    .iter()
                    .filter(|f| {
                        f.get("level").and_then(Value::as_str) == Some("warning")
                            && f.get("acknowledged").and_then(Value::as_bool) != Some(true)
                    })
                    .count() as i64;
                let status: String = r.get("status");
                let ts: chrono::DateTime<chrono::Utc> = r.get("alarmed_at");
                rows.push(json!({
                    "author": author,
                    "department": r.get::<Option<String>, _>("department_name").or(unit.map(|u| unit_label(&u))).unwrap_or_default(),
                    "dispatchNumber": r.get::<String, _>("dispatch_number"),
                    "alarmedAt": short_date_time(ts, &language),
                    "keyword": r.get::<String, _>("alarm_keyword"),
                    "status": status_label(&status, &language),
                    "errors": errors,
                    "warnings": warnings,
                }));
            }
            // Nest: `rows.toSorted((a, b) => a.author.localeCompare(b.author))` (stable), authors listed once.
            rows.sort_by(|a, b| {
                forga_core::collation::locale_compare(
                    a.get("author").and_then(Value::as_str).unwrap_or(""),
                    b.get("author").and_then(Value::as_str).unwrap_or(""),
                )
            });
            let mut seen = std::collections::HashSet::new();
            person_ids.retain(|id| seen.insert(id.clone()));
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: None,
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_incidents() {
    let meta = meta_from_catalog("incidents.incidents", READ, false)
        .expect("catalog")
        .with_orientation("landscape")
        .with_parameters(period_params());
    let name = meta.name.clone();
    let columns = json!([
        list_column("alarmedAt", "Alarmierung", "Alarm", None, None),
        list_column("dispatchNumber", "Leitstellen-Nr.", "Dispatch no.", None, None),
        list_column("keyword", "Stichwort", "Keyword", None, None),
        list_column("location", "Einsatzort", "Location", Some(2.0), None),
        list_column("department", "Abteilung", "Department", Some(1.3), None),
        list_column("primary", "Hauptbericht", "Primary", Some(0.8), Some("center")),
        list_column("status", "Status", "Status", Some(1.3), None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let (from, to) = period_defaults(&params);
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let rows_db = sqlx::query(
                r#"select r.status, r.department_id, r.unit, r.primary, r.alarmed_at,
                          i.dispatch_number, i.alarm_keyword, i.location,
                          d.name as department_name
                   from incidents.report r
                   join incidents.incident i on i.id = r.incident_id
                   left join masterdata.department d on d.id::text = r.department_id
                   where r.alarmed_at >= ($1::date at time zone 'Europe/Berlin')
                     and r.alarmed_at < (($2::date + 1) at time zone 'Europe/Berlin')
                   order by r.alarmed_at asc"#,
            )
            .bind(&from)
            .bind(&to)
            .fetch_all(&auth.db.pool)
            .await?;
            let rows: Vec<Value> = rows_db
                .into_iter()
                .filter(|r| {
                    let dept: Option<String> = r.get("department_id");
                    let unit: Option<String> = r.get("unit");
                    can_read(&user, dept.as_deref(), unit.as_deref())
                        && department_id.is_none_or(|d| dept.as_deref() == Some(d))
                })
                .map(|r| {
                    let status: String = r.get("status");
                    let ts: chrono::DateTime<chrono::Utc> = r.get("alarmed_at");
                    let location_json: Value = r.get("location");
                    let location = [
                        location_json.get("street").and_then(Value::as_str),
                        location_json.get("houseNumber").and_then(Value::as_str),
                        location_json.get("city").and_then(Value::as_str),
                    ]
                    .into_iter()
                    .flatten()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                    json!({
                        "alarmedAt": short_date_time(ts, &language),
                        "dispatchNumber": r.get::<String, _>("dispatch_number"),
                        "keyword": r.get::<String, _>("alarm_keyword"),
                        "location": location,
                        "department": r.get::<Option<String>, _>("department_name")
                            .or_else(|| r.get::<Option<String>, _>("unit").map(|u| unit_label(&u)))
                            .unwrap_or_default(),
                        "primary": r.get::<bool, _>("primary"),
                        "status": status_label(&status, &language),
                    })
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(format!("{from} – {to}")),
                columns,
                rows: Value::Array(rows),
                personal_data: false,
                purpose: None,
                person_ids: None,
            })
        }
    });
}

fn register_per_department() {
    let meta = meta_from_catalog("incidents.per-department", READ, false)
        .expect("catalog")
        .with_parameters(vec![
            list_param("from", "Von", "From", "date"),
            list_param("to", "Bis", "To", "date"),
        ]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("department", "Abteilung", "Department", Some(2.0), None),
        list_column("reports", "Berichte", "Reports", Some(1.0), Some("right")),
        list_column("primary", "davon Hauptbericht", "thereof primary", Some(1.0), Some("right")),
        list_column("persons", "Einsatzkräfte", "Assignments", Some(1.0), Some("right")),
        list_column("hours", "Stunden", "Hours", Some(1.0), Some("right")),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let (from, to) = period_defaults(&params);
            let rows = crate::lists::per_department_rows(&auth, &user, &from, &to, &language).await?;
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(format!("{from} – {to}")),
                columns,
                rows: Value::Array(rows),
                personal_data: false,
                purpose: None,
                person_ids: None,
            })
        }
    });
}

fn register_hours_per_person() {
    let meta = meta_from_catalog("incidents.hours-per-person", READ, true)
        .expect("catalog")
        .with_parameters(period_params());
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", Some(1.5), None),
        list_column("incidents", "Einsätze", "Incidents", Some(0.8), Some("right")),
        list_column("hours", "Stunden", "Hours", Some(0.8), Some("right")),
        list_column("standby", "Bereitschaft", "Standby", Some(0.8), Some("right")),
        list_column("breathing", "Atemschutz (min)", "Breathing apparatus (min)", Some(1.0), Some("right")),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let (from, to) = period_defaults(&params);
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let (rows, person_ids) =
                crate::lists::hours_per_person_rows(&auth, &user, &from, &to, department_id, &language).await?;
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(format!("{from} – {to}")),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}
