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
            // Nest: AssignmentLines.load(user) → only readable reports, then aggregate.
            let reports = sqlx::query(
                r#"select r.id, r.primary, r.department_id, r.unit,
                          coalesce(d.name, r.unit, '') as department
                   from incidents.report r
                   left join masterdata.department d on d.id::text = r.department_id
                   where r.alarmed_at >= ($1::date at time zone 'Europe/Berlin')
                     and r.alarmed_at < (($2::date + 1) at time zone 'Europe/Berlin')"#,
            )
            .bind(&from)
            .bind(&to)
            .fetch_all(&auth.db.pool)
            .await?;
            let readable: Vec<(Uuid, bool, String)> = reports
                .into_iter()
                .filter(|r| {
                    can_read(
                        &user,
                        r.get::<Option<String>, _>("department_id").as_deref(),
                        r.get::<Option<String>, _>("unit").as_deref(),
                    )
                })
                .map(|r| {
                    (
                        r.get::<Uuid, _>("id"),
                        r.get::<bool, _>("primary"),
                        r.get::<String, _>("department"),
                    )
                })
                .collect();
            let ids: Vec<Uuid> = readable.iter().map(|(id, _, _)| *id).collect();
            let mut person_stats: HashMap<Uuid, (i32, f64)> = HashMap::new();
            if !ids.is_empty() {
                let stats = sqlx::query(
                    r#"select report_id,
                              count(*)::int as persons,
                              coalesce(round((sum(extract(epoch from ("to" - "from"))) / 3600.0)::numeric, 1), 0)::float8 as hours
                       from incidents.report_personnel
                       where report_id = any($1)
                       group by report_id"#,
                )
                .bind(&ids)
                .fetch_all(&auth.db.pool)
                .await?;
                for s in stats {
                    person_stats.insert(
                        s.get("report_id"),
                        (s.get::<i32, _>("persons"), s.get::<f64, _>("hours")),
                    );
                }
            }
            let mut by_dept: HashMap<String, (HashSet<Uuid>, i32, i32, f64)> = HashMap::new();
            for (id, primary, department) in readable {
                let entry = by_dept.entry(department).or_insert_with(|| {
                    (HashSet::new(), 0, 0, 0.0)
                });
                entry.0.insert(id);
                if primary {
                    entry.1 += 1;
                }
                if let Some((persons, hours)) = person_stats.get(&id) {
                    entry.2 += persons;
                    entry.3 += hours;
                }
            }
            let mut rows: Vec<Value> = by_dept
                .into_iter()
                .map(|(department, (report_ids, primary, persons, hours))| {
                    json!({
                        "department": department,
                        "reports": report_ids.len() as i32,
                        "primary": primary,
                        "persons": persons,
                        "hours": (hours * 10.0).round() / 10.0,
                    })
                })
                .collect();
            rows.sort_by(|a, b| {
                a.get("department")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.get("department").and_then(Value::as_str).unwrap_or(""))
            });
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
            // Nest: AssignmentLines.load(user, …, withoutRestricted: true).
            let reports = sqlx::query(
                r#"select r.id, r.department_id, r.unit
                   from incidents.report r
                   where r.alarmed_at >= ($1::date at time zone 'Europe/Berlin')
                     and r.alarmed_at < (($2::date + 1) at time zone 'Europe/Berlin')"#,
            )
            .bind(&from)
            .bind(&to)
            .fetch_all(&auth.db.pool)
            .await?;
            let readable_ids: Vec<Uuid> = reports
                .into_iter()
                .filter(|r| {
                    let dept: Option<String> = r.get("department_id");
                    let unit: Option<String> = r.get("unit");
                    can_read(&user, dept.as_deref(), unit.as_deref())
                        && department_id.is_none_or(|d| dept.as_deref() == Some(d))
                })
                .map(|r| r.get::<Uuid, _>("id"))
                .collect();
            if readable_ids.is_empty() {
                return Ok(ListData {
                    title: list_title(&name, &language),
                    subtitle: Some(format!("{from} – {to}")),
                    columns,
                    rows: Value::Array(vec![]),
                    personal_data: true,
                    purpose: None,
                    person_ids: Some(vec![]),
                });
            }
            let not_restricted =
                forga_core::privacy::not_restricted_sql(&auth.db.pool, "p.person_id").await;
            let rows_sql = format!(
                r#"select p.person_id, per.last_name, per.first_name,
                          coalesce(d.name, '') as person_department,
                          count(distinct r.incident_id)::int as incidents,
                          coalesce(round((sum(extract(epoch from (p."to" - p."from"))) / 3600.0)::numeric, 1), 0)::float8 as hours,
                          count(*) filter (where p.standby_station_id is not null)::int as standby,
                          coalesce(sum(p.breathing_minutes), 0)::int as breathing
                   from incidents.report_personnel p
                   join incidents.report r on r.id = p.report_id
                   left join masterdata.person per on per.id::text = p.person_id
                   left join masterdata.department d on d.id::text = (
                     select m.department_id::text from masterdata.membership m
                     where m.person_id::text = p.person_id
                     order by m."primary" desc, m."from" desc limit 1)
                   where p.person_id is not null
                     and r.id = any($1)
                     {not_restricted}
                   group by p.person_id, per.last_name, per.first_name, d.name
                   order by hours desc, per.last_name, per.first_name"#
            );
            let rows_db = sqlx::query(&rows_sql)
                .bind(&readable_ids)
                .fetch_all(&auth.db.pool)
                .await?;
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = rows_db
                .into_iter()
                .map(|r| {
                    let pid: String = r.get("person_id");
                    person_ids.push(pid);
                    let display = match (
                        r.get::<Option<String>, _>("last_name"),
                        r.get::<Option<String>, _>("first_name"),
                    ) {
                        (Some(l), Some(f)) => format!("{l}, {f}"),
                        _ => String::new(),
                    };
                    json!({
                        "name": display,
                        "department": r.get::<String, _>("person_department"),
                        "incidents": r.get::<i32, _>("incidents"),
                        "hours": r.get::<f64, _>("hours"),
                        "standby": r.get::<i32, _>("standby"),
                        "breathing": r.get::<i32, _>("breathing"),
                    })
                })
                .collect();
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
