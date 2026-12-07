//! Nest respiratory-protection ListRegistry templates.

use std::collections::HashMap;

use forga_core::access::{can_for_departments, forbidden, grant};
use forga_core::access_log;
use forga_core::lists::{
    list_column, list_param, list_param_required, list_param_select, list_purpose, list_title,
    meta_from_catalog, register_list, register_person_parameter, ListData,
};
use serde_json::{json, Value};
use sqlx::Row;

use crate::fitness::{evaluate_fitness, FitnessEvidence, QUALIFICATION_BREATHING_APPARATUS};
use crate::write::{load_rule, redact_status, wearer_ids};

const READ: &str = "respiratory-protection.read";
const EXAMINATIONS: &str = "respiratory-protection.examinations";
const EXAMINATIONS_ACCESS_AREA: &str = "respiratory-protection.examinations";

fn berlin_today() -> String {
    chrono::Utc::now()
        .with_timezone(&chrono_tz::Europe::Berlin)
        .format("%Y-%m-%d")
        .to_string()
}

fn this_year() -> i32 {
    berlin_today()[..4].parse().unwrap_or(2026)
}

fn color_label(color: &str, language: &str) -> String {
    let (de, en) = match color {
        "green" => ("einsatzbereit", "fit"),
        "yellow" => ("läuft bald ab", "expires soon"),
        "red" => ("nicht tauglich", "not fit"),
        "grey" => ("kein Geräteträger", "no wearer"),
        other => return other.to_string(),
    };
    if language == "en" { en } else { de }.into()
}

fn kind_label(kind: &str, language: &str) -> String {
    let (de, en) = match kind {
        "examination" => ("Eignungsuntersuchung", "Medical examination"),
        "stress-exercise" => ("Belastungsübung", "Stress exercise"),
        "training-track" => ("Atemschutzstrecke", "Breathing apparatus track"),
        "briefing" => ("Unterweisung", "Briefing"),
        "exercise" => ("Einsatzübung", "Exercise"),
        "incident" => ("Einsatz", "Incident"),
        "chemical-suit" => ("CSA", "Chemical suit"),
        other => return other.to_string(),
    };
    if language == "en" { en } else { de }.into()
}

fn result_label(result: &str, language: &str) -> String {
    let (de, en) = match result {
        "no-concerns" => ("keine Bedenken", "no concerns"),
        "no-concerns-limited" => ("befristet keine Bedenken", "no concerns for a limited time"),
        "no-concerns-conditional" => (
            "keine Bedenken unter bestimmten Voraussetzungen",
            "no concerns under certain conditions",
        ),
        "concerns" => ("Bedenken", "concerns"),
        other => return other.to_string(),
    };
    if language == "en" { en } else { de }.into()
}

fn device_label(device: &str, language: &str) -> String {
    let (de, en) = match device {
        "compressed-air" => ("Pressluftatmer", "Compressed air"),
        "rebreather" => ("Regenerationsgerät", "Rebreather"),
        "filter" => ("Filtergerät", "Filter device"),
        other => return other.to_string(),
    };
    if language == "en" { en } else { de }.into()
}

fn group_label(group: &str, language: &str) -> String {
    let (de, en) = match group {
        "up-to-5kg" => ("Geräte bis 5 kg (G 26.2)", "Devices up to 5 kg (G 26.2)"),
        "over-5kg" => ("Geräte über 5 kg (G 26.3)", "Devices over 5 kg (G 26.3)"),
        other => return other.to_string(),
    };
    if language == "en" { en } else { de }.into()
}

fn condition_due(conditions: &[Value], key: &str) -> Option<String> {
    conditions
        .iter()
        .find(|c| c.get("key").and_then(Value::as_str) == Some(key))
        .and_then(|c| c.get("dueOn").and_then(Value::as_str).map(str::to_string))
}

fn condition_last(conditions: &[Value], key: &str) -> Option<String> {
    conditions
        .iter()
        .find(|c| c.get("key").and_then(Value::as_str) == Some(key))
        .and_then(|c| c.get("lastDate").and_then(Value::as_str).map(str::to_string))
}

fn condition_of<'a>(conditions: &'a [Value], key: &str) -> Option<&'a Value> {
    conditions
        .iter()
        .find(|c| c.get("key").and_then(Value::as_str) == Some(key))
}

async fn department_names(auth: &forga_core::auth::AuthState) -> forga_core::error::ApiResult<HashMap<String, String>> {
    Ok(sqlx::query(r#"select id::text as id, coalesce(nullif(short_name, ''), name) as name from masterdata.department"#)
        .fetch_all(&auth.db.pool)
        .await?
        .into_iter()
        .map(|r| (r.get("id"), r.get("name")))
        .collect())
}

struct StatusRow {
    person_id: String,
    first_name: String,
    last_name: String,
    department_ids: Vec<String>,
    color: String,
    conditions: Vec<Value>,
    next_due: Option<String>,
}

async fn statuses(
    auth: &forga_core::auth::AuthState,
    department_id: Option<&str>,
) -> forga_core::error::ApiResult<Vec<StatusRow>> {
    let today = berlin_today();
    let rule = load_rule(&auth.db.pool).await?;
    let wearer = wearer_ids(&auth.db.pool, &today).await?;
    if wearer.is_empty() {
        return Ok(vec![]);
    }
    let persons = sqlx::query(
        r#"select p.id::text as id, p.first_name, p.last_name, p.birth_date::text as birth_date,
                  coalesce((select jsonb_agg(m.department_id::text order by m."from")
                     from masterdata.membership m
                     where m.person_id = p.id and m."from"::text <= $2
                       and (m."to" is null or m."to"::text >= $2)), '[]'::jsonb) as department_ids,
                  coalesce((select jsonb_agg(q.qualification order by q.qualification)
                     from masterdata.person_qualification q
                     where q.person_id = p.id and (q.valid_until is null or q.valid_until::text >= $2)), '[]'::jsonb) as qualifications
           from masterdata.person p
           where p.id::text = any($1)
           order by p.last_name, p.first_name"#,
    )
    .bind(&wearer)
    .bind(&today)
    .fetch_all(&auth.db.pool)
    .await?;

    let mut evidence_by: HashMap<String, Vec<FitnessEvidence>> = HashMap::new();
    let rows = sqlx::query(
        r#"select person_id, kind, date::text as date, valid_until::text as valid_until, kilojoules, passed, withdrawn,
                  examination_group, result
           from respiratory_protection.evidence
           where person_id = any($1)"#,
    )
    .bind(&wearer)
    .fetch_all(&auth.db.pool)
    .await?;
    for r in rows {
        evidence_by.entry(r.get("person_id")).or_default().push(FitnessEvidence {
            kind: r.get("kind"),
            date: r.get("date"),
            valid_until: r.get("valid_until"),
            kilojoules: r.get("kilojoules"),
            passed: r.get("passed"),
            withdrawn: r.get("withdrawn"),
            examination_group: r.get("examination_group"),
            result: r.get("result"),
        });
    }

    let mut out = Vec::new();
    for r in persons {
        let id: String = r.get("id");
        let dept_val: Value = r.get("department_ids");
        let department_ids: Vec<String> = dept_val
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if let Some(filter) = department_id {
            if !department_ids.iter().any(|d| d == filter) {
                continue;
            }
        }
        let quals_val: Value = r.get("qualifications");
        let quals: Vec<String> = quals_val
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if !quals.iter().any(|q| q == QUALIFICATION_BREATHING_APPARATUS) {
            continue;
        }
        let empty = Vec::new();
        let evidence = evidence_by.get(&id).unwrap_or(&empty);
        let birth: Option<String> = r.get("birth_date");
        let (color, conditions, next_due) =
            evaluate_fitness(birth.as_deref(), &quals, evidence, &rule, &today);
        out.push(StatusRow {
            person_id: id,
            first_name: r.get("first_name"),
            last_name: r.get("last_name"),
            department_ids,
            color,
            conditions,
            next_due,
        });
    }
    out.sort_by(|a, b| format!("{} {}", a.last_name, a.first_name).cmp(&format!("{} {}", b.last_name, b.first_name)));
    Ok(out)
}

/// Nest `visibleStatuses`: READ wearers only; redact examination concerns without EXAMINATIONS.
async fn visible_statuses(
    auth: &forga_core::auth::AuthState,
    user: &forga_core::auth::AuthedUser,
    department_id: Option<&str>,
) -> forga_core::error::ApiResult<Vec<StatusRow>> {
    let rows = statuses(auth, department_id).await?;
    Ok(rows
        .into_iter()
        .filter(|s| can_for_departments(user, READ, &s.department_ids))
        .map(|s| {
            if can_for_departments(user, EXAMINATIONS, &s.department_ids) {
                s
            } else {
                redact_row(s)
            }
        })
        .collect())
}

fn redact_row(s: StatusRow) -> StatusRow {
    let mut status = json!({
        "conditions": s.conditions,
        "nextDue": s.next_due,
        "color": s.color,
    });
    status = redact_status(status);
    StatusRow {
        person_id: s.person_id,
        first_name: s.first_name,
        last_name: s.last_name,
        department_ids: s.department_ids,
        color: status
            .get("color")
            .and_then(Value::as_str)
            .unwrap_or("red")
            .to_string(),
        conditions: status
            .get("conditions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        next_due: status
            .get("nextDue")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

/// Registers respiratory-protection list templates.
pub fn register_lists() {
    forga_core::access_log::register_area(
        EXAMINATIONS_ACCESS_AREA,
        "Eignungsuntersuchungen (Gesundheitsdaten)",
        "Medical examinations (health data)",
    );
    register_fitness();
    register_examinations_due();
    register_record();
    register_minutes();
    register_track_planning();
    register_missing_this_year();
    register_person_parameter("respiratory-protection.record", "personId");
}

fn department_param() -> forga_core::lists::ListParamDef {
    list_param("departmentId", "Abteilung", "Department", "department")
}

fn color_param() -> forga_core::lists::ListParamDef {
    list_param_select(
        "color",
        "Ampel",
        "Traffic light",
        &[
            ("green", "einsatzbereit", "fit"),
            ("yellow", "läuft bald ab", "expires soon"),
            ("red", "nicht tauglich", "not fit"),
        ],
    )
}

fn register_fitness() {
    let meta = meta_from_catalog("respiratory-protection.fitness", READ, true)
        .expect("catalog")
        .with_orientation("landscape")
        .with_parameters(vec![department_param(), color_param()]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", None, None),
        list_column("status", "Ampel", "Traffic light", Some(1.2), None),
        list_column("examination", "Untersuchung bis", "Examination until", None, None),
        list_column("briefing", "Unterweisung bis", "Briefing until", None, None),
        list_column("stress", "Belastungsübung bis", "Stress exercise until", None, None),
        list_column("exercise", "Übung/Einsatz bis", "Exercise/incident until", None, None),
        list_column("next", "Nächste Fälligkeit", "Next due", None, None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let color_filter = params.get("color").and_then(Value::as_str);
            let names = department_names(&auth).await?;
            let statuses = visible_statuses(&auth, &user, department_id).await?;
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = statuses
                .into_iter()
                .filter(|s| color_filter.is_none_or(|c| c == s.color))
                .map(|s| {
                    person_ids.push(s.person_id.clone());
                    json!({
                        "name": format!("{}, {}", s.last_name, s.first_name),
                        "department": s.department_ids.iter().map(|d| names.get(d).cloned().unwrap_or_default()).collect::<Vec<_>>().join(", "),
                        "status": color_label(&s.color, &language),
                        "examination": condition_due(&s.conditions, "examination"),
                        "briefing": condition_due(&s.conditions, "briefing"),
                        "stress": condition_due(&s.conditions, "stress-exercise"),
                        "exercise": condition_due(&s.conditions, "exercise"),
                        "next": s.next_due,
                    })
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(berlin_today()),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_examinations_due() {
    let meta = meta_from_catalog("respiratory-protection.examinations-due", EXAMINATIONS, true)
        .expect("catalog")
        .with_personal_data_kind("health")
        .with_parameters(vec![
            list_param("from", "Von", "From", "date"),
            list_param("to", "Bis", "To", "date"),
            department_param(),
        ])
        .with_purposes(vec![
            list_purpose(
                "appointments",
                "Termine für die Untersuchung vereinbaren",
                "Arranging appointments for the examination",
                Some(&["name", "department", "due"]),
                None,
            ),
            list_purpose(
                "overview",
                "Übersicht für den Atemschutzgerätewart (mit letzter Untersuchung)",
                "Overview for the breathing apparatus officer (with last examination)",
                None,
                None,
            ),
        ]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", None, None),
        list_column("last", "Letzte Untersuchung", "Last examination", None, None),
        list_column("due", "Fällig am", "Due on", None, None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let from = params
                .get("from")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(berlin_today);
            let to = params
                .get("to")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("{}-12-31", &from[..4.min(from.len())]));
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let names = department_names(&auth).await?;
            let mut rows_raw: Vec<(StatusRow, Value)> = Vec::new();
            for s in visible_statuses(&auth, &user, department_id).await? {
                if !can_for_departments(&user, EXAMINATIONS, &s.department_ids) {
                    continue;
                }
                let Some(c) = condition_of(&s.conditions, "examination").cloned() else {
                    continue;
                };
                let due = c.get("dueOn").and_then(Value::as_str);
                let met = c.get("met").and_then(Value::as_bool).unwrap_or(false);
                let include = match due {
                    None => true,
                    Some(d) => d <= to.as_str() && (d >= from.as_str() || !met),
                };
                if include {
                    rows_raw.push((s, c));
                }
            }
            rows_raw.sort_by(|a, b| {
                a.1.get("dueOn")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.1.get("dueOn").and_then(Value::as_str).unwrap_or(""))
            });
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = rows_raw
                .into_iter()
                .map(|(s, c)| {
                    person_ids.push(s.person_id);
                    json!({
                        "name": format!("{}, {}", s.last_name, s.first_name),
                        "department": s.department_ids.iter().map(|d| names.get(d).cloned().unwrap_or_default()).collect::<Vec<_>>().join(", "),
                        "last": c.get("lastDate"),
                        "due": c.get("dueOn"),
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

fn register_record() {
    let meta = meta_from_catalog("respiratory-protection.record", READ, true)
        .expect("catalog")
        .with_personal_data_kind("health")
        .with_signature_column()
        .with_parameters(vec![list_param_required("personId", "Person", "Person", "person")])
        .with_purposes(vec![list_purpose(
            "fwdv7",
            "Atemschutznachweis nach FwDV 7 (Bestätigung durch den Kommandanten)",
            "Breathing apparatus record under FwDV 7 (confirmation by the commander)",
            None,
            None,
        )]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("date", "Datum", "Date", None, None),
        list_column("kind", "Art", "Kind", Some(1.3), None),
        list_column("details", "Ort / Tätigkeit", "Place / activity", Some(2.5), None),
        list_column("minutes", "Minuten", "Minutes", Some(0.7), Some("right")),
    ]);
    register_list(meta, move |auth, user, params, language, purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            // Nest `personView` failures → list throws `auth.forbidden` with READ.
            let deny = || Err(forbidden(READ));
            let Some(person_id) = params.get("personId").and_then(Value::as_str) else {
                return deny();
            };
            let today = berlin_today();
            let person = sqlx::query(
                r#"select p.id::text as id, p.first_name, p.last_name,
                          coalesce((select jsonb_agg(m.department_id::text order by m."from")
                             from masterdata.membership m
                             where m.person_id = p.id and m."from"::text <= $2
                               and (m."to" is null or m."to"::text >= $2)), '[]'::jsonb) as department_ids
                   from masterdata.person p
                   where p.id::text = $1"#,
            )
            .bind(person_id)
            .bind(&today)
            .fetch_optional(&auth.db.pool)
            .await?;
            let Some(person) = person else {
                return deny();
            };
            let dept_val: Value = person.get("department_ids");
            let department_ids: Vec<String> = dept_val
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            if !can_for_departments(&user, READ, &department_ids) {
                return deny();
            }
            let restricted = forga_core::privacy::is_restricted(&auth.db.pool, person_id).await?;
            if restricted && grant(&user, "privacy.manage").is_none() {
                return deny();
            }
            let examinations = can_for_departments(&user, EXAMINATIONS, &department_ids);
            let rows_db = sqlx::query(
                r#"select date::text as date, kind, result, device, examination_group, facility,
                          kilojoules, restrictions, note, minutes, withdrawn
                   from respiratory_protection.evidence
                   where person_id = $1 and withdrawn = false
                   order by date"#,
            )
            .bind(person_id)
            .fetch_all(&auth.db.pool)
            .await?;
            if examinations && rows_db.iter().any(|r| r.get::<String, _>("kind") == "examination") {
                access_log::record(
                    &auth.db.pool,
                    &user,
                    &[Some(person_id)],
                    EXAMINATIONS_ACCESS_AREA,
                )
                .await;
            }
            let rows: Vec<Value> = rows_db
                .into_iter()
                .filter(|r| examinations || r.get::<String, _>("kind") != "examination")
                .map(|r| {
                    let kind: String = r.get("kind");
                    let mut details = Vec::new();
                    if let Some(result) = r.get::<Option<String>, _>("result") {
                        details.push(result_label(&result, &language));
                    }
                    if let Some(device) = r.get::<Option<String>, _>("device") {
                        details.push(device_label(&device, &language));
                    }
                    if let Some(group) = r.get::<Option<String>, _>("examination_group") {
                        details.push(group_label(&group, &language));
                    }
                    if let Some(facility) = r.get::<Option<String>, _>("facility").filter(|s| !s.is_empty()) {
                        details.push(facility);
                    }
                    if let Some(kj) = r.get::<Option<i32>, _>("kilojoules") {
                        details.push(format!("{kj} kJ"));
                    }
                    if let Some(rest) = r.get::<Option<String>, _>("restrictions").filter(|s| !s.is_empty()) {
                        details.push(rest);
                    }
                    if let Some(note) = r.get::<Option<String>, _>("note").filter(|s| !s.is_empty()) {
                        details.push(note);
                    }
                    json!({
                        "date": r.get::<String, _>("date"),
                        "kind": kind_label(&kind, &language),
                        "details": details.join(" · "),
                        "minutes": r.get::<Option<i32>, _>("minutes"),
                    })
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(format!(
                    "{} {}",
                    person.get::<String, _>("first_name"),
                    person.get::<String, _>("last_name")
                )),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose,
                person_ids: Some(vec![person_id.to_string()]),
            })
        }
    });
}

fn register_minutes() {
    let meta = meta_from_catalog("respiratory-protection.minutes", READ, true)
        .expect("catalog")
        .with_parameters(vec![list_param("year", "Jahr", "Year", "year"), department_param()]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("incidents", "Einsätze", "Incidents", Some(1.0), Some("right")),
        list_column("incidentMinutes", "Minuten Einsatz", "Minutes incidents", Some(1.0), Some("right")),
        list_column("exerciseMinutes", "Minuten Übung", "Minutes exercises", Some(1.0), Some("right")),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let year = params
                .get("year")
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                .map(|y| y as i32)
                .unwrap_or_else(this_year);
            let department_id = params.get("departmentId").and_then(Value::as_str);
            // Nest `wearers` (READ), no examination redaction needed for minutes.
            let wearers: Vec<StatusRow> = statuses(&auth, department_id)
                .await?
                .into_iter()
                .filter(|s| can_for_departments(&user, READ, &s.department_ids))
                .collect();
            let ids: Vec<String> = wearers.iter().map(|s| s.person_id.clone()).collect();
            let evidence = if ids.is_empty() {
                vec![]
            } else {
                sqlx::query(
                    r#"select person_id, kind, minutes from respiratory_protection.evidence
                       where person_id = any($1) and withdrawn = false
                         and date >= $2 and date <= $3"#,
                )
                .bind(&ids)
                .bind(format!("{year}-01-01"))
                .bind(format!("{year}-12-31"))
                .fetch_all(&auth.db.pool)
                .await?
            };
            let mut rows: Vec<Value> = wearers
                .into_iter()
                .map(|s| {
                    let own: Vec<_> = evidence.iter().filter(|e| e.get::<String, _>("person_id") == s.person_id).collect();
                    let incidents: Vec<_> = own.iter().filter(|e| e.get::<String, _>("kind") == "incident").collect();
                    let incident_minutes: i32 = incidents.iter().filter_map(|e| e.get::<Option<i32>, _>("minutes")).sum();
                    let exercise_minutes: i32 = own
                        .iter()
                        .filter(|e| {
                            let k: String = e.get("kind");
                            k != "incident" && k != "examination"
                        })
                        .filter_map(|e| e.get::<Option<i32>, _>("minutes"))
                        .sum();
                    json!({
                        "name": format!("{}, {}", s.last_name, s.first_name),
                        "incidents": incidents.len() as i32,
                        "incidentMinutes": incident_minutes,
                        "exerciseMinutes": exercise_minutes,
                    })
                })
                .collect();
            rows.sort_by(|a, b| {
                a.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
            });
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(year.to_string()),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(ids),
            })
        }
    });
}

fn register_track_planning() {
    let meta = meta_from_catalog("respiratory-protection.track-planning", READ, true)
        .expect("catalog")
        .with_signature_column()
        .with_parameters(vec![department_param()]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", None, None),
        list_column("last", "Letzte Belastungsübung", "Last stress exercise", None, None),
        list_column("due", "Gültig bis", "Valid until", None, None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let year = berlin_today()[..4].to_string();
            let start = format!("{year}-01-01");
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let names = department_names(&auth).await?;
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = visible_statuses(&auth, &user, department_id)
                .await?
                .into_iter()
                .filter(|s| {
                    let last = condition_last(&s.conditions, "stress-exercise");
                    last.as_ref().is_none_or(|d| d.as_str() < start.as_str())
                })
                .map(|s| {
                    person_ids.push(s.person_id.clone());
                    json!({
                        "name": format!("{}, {}", s.last_name, s.first_name),
                        "department": s.department_ids.iter().map(|d| names.get(d).cloned().unwrap_or_default()).collect::<Vec<_>>().join(", "),
                        "last": condition_last(&s.conditions, "stress-exercise"),
                        "due": condition_due(&s.conditions, "stress-exercise"),
                    })
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(year),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}

fn register_missing_this_year() {
    let meta = meta_from_catalog("respiratory-protection.missing-this-year", READ, true)
        .expect("catalog")
        .with_orientation("landscape")
        .with_parameters(vec![department_param()]);
    let name = meta.name.clone();
    let columns = json!([
        list_column("name", "Name", "Name", Some(2.0), None),
        list_column("department", "Abteilung", "Department", None, None),
        list_column("briefing", "Unterweisung", "Briefing", None, None),
        list_column("stress", "Belastungsübung", "Stress exercise", None, None),
        list_column("exercise", "Übung/Einsatz", "Exercise/incident", None, None),
    ]);
    register_list(meta, move |auth, user, params, language, _purpose| {
        let columns = columns.clone();
        let name = name.clone();
        async move {
            let year = berlin_today()[..4].to_string();
            let start = format!("{year}-01-01");
            let missing = if language == "en" { "missing" } else { "fehlt" };
            let department_id = params.get("departmentId").and_then(Value::as_str);
            let names = department_names(&auth).await?;
            let yearly = [("briefing", "briefing"), ("stress-exercise", "stress"), ("exercise", "exercise")];
            let mut person_ids = Vec::new();
            let rows: Vec<Value> = visible_statuses(&auth, &user, department_id)
                .await?
                .into_iter()
                .filter_map(|s| {
                    let mut open = false;
                    let mut cells = serde_json::Map::new();
                    for (key, column) in yearly {
                        let c = condition_of(&s.conditions, key);
                        let value = match c {
                            None => String::new(),
                            Some(c) => {
                                let last = c.get("lastDate").and_then(Value::as_str);
                                match last {
                                    Some(d) if d >= start.as_str() => d.to_string(),
                                    Some(d) => {
                                        open = true;
                                        format!("{missing} ({d})")
                                    }
                                    None => {
                                        open = true;
                                        missing.to_string()
                                    }
                                }
                            }
                        };
                        cells.insert(column.into(), json!(value));
                    }
                    if !open {
                        return None;
                    }
                    person_ids.push(s.person_id.clone());
                    cells.insert(
                        "name".into(),
                        json!(format!("{}, {}", s.last_name, s.first_name)),
                    );
                    cells.insert(
                        "department".into(),
                        json!(s
                            .department_ids
                            .iter()
                            .map(|d| names.get(d).cloned().unwrap_or_default())
                            .collect::<Vec<_>>()
                            .join(", ")),
                    );
                    Some(Value::Object(cells))
                })
                .collect();
            Ok(ListData {
                title: list_title(&name, &language),
                subtitle: Some(year),
                columns,
                rows: Value::Array(rows),
                personal_data: true,
                purpose: None,
                person_ids: Some(person_ids),
            })
        }
    });
}
