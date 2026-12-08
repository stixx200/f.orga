//! Deadline providers for the weekly digest (Nest `MasterdataDeadlines` + `DriverLicenseDeadlines`).

use std::collections::{HashMap, HashSet};

use forga_core::db::Db;
use forga_core::digest::{self, DeadlineInput, Text};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

const WRITE: &str = "masterdata.persons.write";
const CHECK: &str = "masterdata.licenses.check";
const STALE_AFTER_DAYS: i64 = 30;

/// Registers membership/age/qualification and driving-licence deadlines (two Nest providers, same module).
pub fn register_digest() {
    digest::register_deadline_provider("masterdata", "masterdata.membership", |db, as_of| async move {
        membership_deadlines(db, as_of).await
    });
    digest::register_deadline_provider("masterdata", "masterdata.driver-licenses", |db, as_of| async move {
        license_deadlines(db, as_of).await
    });
}

fn add_days(date: &str, days: i64) -> Option<String> {
    let d = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    Some((d + chrono::Duration::days(days)).format("%Y-%m-%d").to_string())
}

fn add_months(date: &str, months: i32) -> Option<String> {
    let parts: Vec<&str> = date.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let y: i32 = parts[0].parse().ok()?;
    let m: i32 = parts[1].parse().ok()?;
    let d: u32 = parts[2].parse().ok()?;
    let total = y * 12 + (m - 1) + months;
    let ty = total.div_euclid(12);
    let tm = (total.rem_euclid(12) + 1) as u32;
    let last = match tm {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (ty % 4 == 0 && ty % 100 != 0) || ty % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => return None,
    };
    Some(format!("{ty:04}-{tm:02}-{:02}", d.min(last)))
}

fn localized(name: &Value, fallback: &str) -> (String, String) {
    match name {
        Value::Object(map) => (
            map.get("de").and_then(Value::as_str).unwrap_or(fallback).to_string(),
            map.get("en").and_then(Value::as_str).unwrap_or(fallback).to_string(),
        ),
        Value::String(s) => (s.clone(), s.clone()),
        _ => (fallback.to_string(), fallback.to_string()),
    }
}

struct MembershipRules {
    minimum_age_incidents: i32,
    age_limit_operational: i32,
    youth_end_age: i32,
    probation_qualifications: Vec<String>,
}

fn membership_rules(value: &Value) -> MembershipRules {
    let int = |key: &str, default: i64| value.get(key).and_then(Value::as_i64).unwrap_or(default) as i32;
    let quals = value
        .get("probationQualifications")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    MembershipRules {
        minimum_age_incidents: int("minimumAgeIncidents", 18),
        age_limit_operational: int("ageLimitOperational", 65),
        youth_end_age: int("youthEndAge", 18),
        probation_qualifications: quals,
    }
}

async fn membership_deadlines(db: Db, as_of: String) -> anyhow::Result<Vec<DeadlineInput>> {
    let pool = &db.pool;
    let settings = sqlx::query_scalar::<_, Value>("select value from core.setting where section = 'masterdata.membership'")
        .fetch_optional(pool)
        .await?
        .unwrap_or(json!({}));
    let rules = membership_rules(&settings);

    let qualification_names: HashMap<String, Value> = sqlx::query(
        r#"select key, name from masterdata.catalog_entry where kind = 'qualification'"#,
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| (r.get("key"), r.get("name")))
    .collect();

    let persons = sqlx::query(
        r#"select id, first_name, last_name, status, birth_date::text as birth_date, probation_ends_on::text as probation_ends_on
           from masterdata.person where status <> 'left'"#,
    )
    .fetch_all(pool)
    .await?;

    let person_ids: Vec<Uuid> = persons.iter().map(|r| r.get("id")).collect();
    let mut departments: HashMap<Uuid, Vec<String>> = HashMap::new();
    let mut qualifications: HashMap<Uuid, Vec<(String, String, Option<String>)>> = HashMap::new();
    if !person_ids.is_empty() {
        let memberships = sqlx::query(
            r#"select person_id, department_id::text as department_id, "from"::text as m_from, "to"::text as m_to
               from masterdata.membership where person_id = any($1)"#,
        )
        .bind(&person_ids)
        .fetch_all(pool)
        .await?;
        for r in memberships {
            let person_id: Uuid = r.get("person_id");
            let from: String = r.get("m_from");
            let to: Option<String> = r.get("m_to");
            if from <= as_of && to.as_deref().map_or(true, |t| t >= as_of.as_str()) {
                departments.entry(person_id).or_default().push(r.get("department_id"));
            }
        }
        let quals = sqlx::query(
            r#"select person_id, qualification, acquired_on::text as acquired_on, valid_until::text as valid_until
               from masterdata.person_qualification where person_id = any($1)
               order by acquired_on"#,
        )
        .bind(&person_ids)
        .fetch_all(pool)
        .await?;
        for r in quals {
            qualifications.entry(r.get("person_id")).or_default().push((
                r.get("qualification"),
                r.get("acquired_on"),
                r.get("valid_until"),
            ));
        }
    }

    let mut out = Vec::new();
    for r in &persons {
        let id: Uuid = r.get("id");
        let id_str = id.to_string();
        let status: String = r.get("status");
        let first: String = r.get("first_name");
        let last: String = r.get("last_name");
        let label = format!("{last}, {first}");
        let department_ids = departments.get(&id).cloned().unwrap_or_default();
        let quals = qualifications.get(&id).cloned().unwrap_or_default();

        let push = |out: &mut Vec<DeadlineInput>, kind: &str, entry_id: String, de: String, en: String, due_on: String, lead_days: i64| {
            out.push(DeadlineInput {
                id: format!("{kind}:{entry_id}"),
                kind: kind.into(),
                title: Text::new(de, en),
                subject_type: "masterdata.person".into(),
                subject_id: id_str.clone(),
                subject_label: label.clone(),
                due_on,
                lead_days,
                department_ids: department_ids.clone(),
                permissions: vec![WRITE.into()],
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: None,
                held: false,
            });
        };

        if status == "probation" {
            if let Some(ends) = r.get::<Option<String>, _>("probation_ends_on") {
                push(&mut out, "probation-ends", id_str.clone(), "Probezeit endet".into(), "Probation ends".into(), ends.clone(), 30);
                let valid: HashSet<String> = quals
                    .iter()
                    .filter(|(_, acquired, until)| acquired.as_str() <= as_of.as_str() && until.as_deref().map_or(true, |u| u >= as_of.as_str()))
                    .map(|(q, _, _)| q.clone())
                    .collect();
                for key in &rules.probation_qualifications {
                    if valid.contains(key) {
                        continue;
                    }
                    let (de, en) = localized(qualification_names.get(key).unwrap_or(&Value::Null), key);
                    push(
                        &mut out,
                        "basic-training-missing",
                        format!("{id_str}:{key}"),
                        format!("In der Probezeit fehlt: {de}"),
                        format!("Missing in probation: {en}"),
                        ends.clone(),
                        60,
                    );
                }
            }
        }

        if let Some(birth) = r.get::<Option<String>, _>("birth_date") {
            let birthday = |age: i32| add_months(&birth, age * 12);
            if matches!(status.as_str(), "probation" | "active") {
                if let Some(incident_age) = birthday(rules.minimum_age_incidents) {
                    let stale = add_days(&as_of, -STALE_AFTER_DAYS).unwrap_or_else(|| as_of.clone());
                    if incident_age.as_str() >= stale.as_str() {
                        push(
                            &mut out,
                            "incident-age-reached",
                            id_str.clone(),
                            format!("Mindestalter Einsatzdienst ({})", rules.minimum_age_incidents),
                            format!("Minimum age for incidents ({})", rules.minimum_age_incidents),
                            incident_age,
                            30,
                        );
                    }
                }
                if let Some(limit) = birthday(rules.age_limit_operational) {
                    push(
                        &mut out,
                        "age-limit",
                        id_str.clone(),
                        format!("Altersgrenze Einsatzabteilung ({})", rules.age_limit_operational),
                        format!("Age limit operational ({})", rules.age_limit_operational),
                        limit,
                        90,
                    );
                }
            }
            if status == "youth" {
                if let Some(ends) = birthday(rules.youth_end_age) {
                    push(
                        &mut out,
                        "youth-ends",
                        id_str.clone(),
                        format!("Ende Jugendfeuerwehr ({})", rules.youth_end_age),
                        format!("End of youth fire brigade ({})", rules.youth_end_age),
                        ends,
                        90,
                    );
                }
            }
        }

        // Only the latest entry per qualification counts.
        let mut latest: HashMap<String, (String, Option<String>)> = HashMap::new();
        for (qual, acquired, until) in &quals {
            latest.insert(qual.clone(), (acquired.clone(), until.clone()));
        }
        for (qual, (_acquired, until)) in latest {
            let Some(valid_until) = until else { continue };
            let (de, en) = localized(qualification_names.get(&qual).unwrap_or(&Value::Null), &qual);
            push(
                &mut out,
                "qualification-expires",
                format!("{id_str}:{qual}"),
                format!("Qualifikation läuft ab: {de}"),
                format!("Qualification expires: {en}"),
                valid_until,
                60,
            );
        }
    }
    Ok(out)
}

struct LicenseSettings {
    mode: String,
    interval_months: i32,
    monitored_classes: HashSet<String>,
    driver_qualifications: HashSet<String>,
    lead_days: i64,
    self_check: bool,
    in_person_every_months: i32,
}

fn license_settings(value: &Value) -> LicenseSettings {
    let arr = |key: &str, defaults: &[&str]| -> HashSet<String> {
        value
            .get(key)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_uppercase())).collect())
            .unwrap_or_else(|| defaults.iter().map(|s| s.to_string()).collect())
    };
    LicenseSettings {
        mode: value.get("mode").and_then(Value::as_str).unwrap_or("on-occasion").to_string(),
        interval_months: value.get("intervalMonths").and_then(Value::as_i64).unwrap_or(6) as i32,
        monitored_classes: arr("monitoredClasses", &["C1", "C1E", "C", "CE"]),
        driver_qualifications: value
            .get("driverQualifications")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_else(|| HashSet::from(["machinist".into()])),
        lead_days: value.get("leadDays").and_then(Value::as_i64).unwrap_or(30),
        self_check: value.get("selfCheck").and_then(Value::as_bool).unwrap_or(false),
        in_person_every_months: value.get("inPersonEveryMonths").and_then(Value::as_i64).unwrap_or(12) as i32,
    }
}

fn license_title(kind: &str, classes: &[String]) -> Text {
    match kind {
        "driver-license-first-check" => Text::new("Führerschein: Ersterfassung fehlt", "Driving licence: first check missing"),
        "driver-license-class-expires" => Text::new(
            format!("Führerscheinklasse läuft ab: {}", classes.join(", ")),
            format!("Driving licence class expires: {}", classes.join(", ")),
        ),
        "driver-license-request" => Text::new("Führerschein erneut vorlegen", "Present the driving licence again"),
        "driver-license-check-due" => Text::new("Führerscheinkontrolle fällig", "Driving licence check due"),
        "driver-license-in-person-due" => Text::new("Führerschein im Original vorlegen", "Present the original driving licence"),
        _ => Text::new(kind, kind),
    }
}

async fn license_deadlines(db: Db, as_of: String) -> anyhow::Result<Vec<DeadlineInput>> {
    let pool = &db.pool;
    let settings_val = sqlx::query_scalar::<_, Value>("select value from core.setting where section = 'masterdata.driverLicense'")
        .fetch_optional(pool)
        .await?
        .unwrap_or(json!({}));
    let settings = license_settings(&settings_val);

    let persons = sqlx::query(
        r#"select id, first_name, last_name, status, driver_license
           from masterdata.person where status in ('probation', 'active')"#,
    )
    .fetch_all(pool)
    .await?;
    let person_ids: Vec<Uuid> = persons.iter().map(|r| r.get("id")).collect();
    if person_ids.is_empty() {
        return Ok(vec![]);
    }

    let mut departments: HashMap<Uuid, Vec<String>> = HashMap::new();
    let memberships = sqlx::query(
        r#"select person_id, department_id::text as department_id, "from"::text as m_from, "to"::text as m_to
           from masterdata.membership where person_id = any($1)"#,
    )
    .bind(&person_ids)
    .fetch_all(pool)
    .await?;
    for r in memberships {
        let person_id: Uuid = r.get("person_id");
        let from: String = r.get("m_from");
        let to: Option<String> = r.get("m_to");
        if from <= as_of && to.as_deref().map_or(true, |t| t >= as_of.as_str()) {
            departments.entry(person_id).or_default().push(r.get("department_id"));
        }
    }

    let mut qualifications: HashMap<Uuid, HashSet<String>> = HashMap::new();
    let quals = sqlx::query(
        r#"select person_id, qualification from masterdata.person_qualification
           where person_id = any($1) and acquired_on::text <= $2
             and (valid_until is null or valid_until::text >= $2)"#,
    )
    .bind(&person_ids)
    .bind(&as_of)
    .fetch_all(pool)
    .await?;
    for r in quals {
        qualifications.entry(r.get("person_id")).or_default().insert(r.get("qualification"));
    }

    let mut checks: HashMap<Uuid, Vec<(String, String, bool)>> = HashMap::new();
    let check_rows = sqlx::query(
        r#"select person_id, checked_on::text as checked_on, method, cancelled_at
           from masterdata.driver_license_check where person_id = any($1)"#,
    )
    .bind(&person_ids)
    .fetch_all(pool)
    .await?;
    for r in check_rows {
        checks.entry(r.get("person_id")).or_default().push((
            r.get("checked_on"),
            r.get("method"),
            r.get::<Option<chrono::DateTime<chrono::Utc>>, _>("cancelled_at").is_some(),
        ));
    }

    let mut open_requests: HashMap<Uuid, Vec<String>> = HashMap::new();
    let req_rows = sqlx::query(
        r#"select person_id, due_on::text as due_on from masterdata.driver_license_request
           where person_id = any($1) and completed_by_check_id is null and withdrawn_at is null
           order by due_on"#,
    )
    .bind(&person_ids)
    .fetch_all(pool)
    .await?;
    for r in req_rows {
        open_requests.entry(r.get("person_id")).or_default().push(r.get("due_on"));
    }

    let mut out = Vec::new();
    for r in &persons {
        let id: Uuid = r.get("id");
        let id_str = id.to_string();
        let status: String = r.get("status");
        let license: Value = crate::persons_write::read_driver_license(&r.get::<Value, _>("driver_license"));
        let first: String = r.get("first_name");
        let last: String = r.get("last_name");
        let label = format!("{last}, {first}");
        let quals = qualifications.get(&id).cloned().unwrap_or_default();
        let classes = license
            .get("classes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let monitored_classes: Vec<&Value> = classes
            .iter()
            .filter(|c| {
                c.get("class")
                    .and_then(Value::as_str)
                    .map(|cl| settings.monitored_classes.contains(&cl.to_uppercase()))
                    .unwrap_or(false)
            })
            .collect();
        let monitored = (status == "probation" || status == "active")
            && (!monitored_classes.is_empty() || quals.iter().any(|q| settings.driver_qualifications.contains(q)));
        if !monitored {
            continue;
        }

        let mut groups: HashMap<String, Vec<String>> = HashMap::new();
        for c in &monitored_classes {
            if let (Some(expires), Some(class)) = (
                c.get("expiresOn").and_then(Value::as_str),
                c.get("class").and_then(Value::as_str),
            ) {
                groups.entry(expires.to_string()).or_default().push(class.to_string());
            }
        }
        let mut expiries: Vec<(String, Vec<String>)> = groups.into_iter().collect();
        expiries.sort_by(|a, b| a.0.cmp(&b.0));

        let person_checks = checks.get(&id).cloned().unwrap_or_default();
        let valid: Vec<&(String, String, bool)> = person_checks.iter().filter(|(_, _, cancelled)| !cancelled).collect();
        let last_any = valid.iter().map(|(d, _, _)| d.as_str()).max().map(str::to_string);
        let last_in_person = valid
            .iter()
            .filter(|(_, method, _)| method == "in-person")
            .map(|(d, _, _)| d.as_str())
            .max()
            .map(str::to_string);
        let periodic = settings.mode == "periodic";
        let self_checks = periodic && settings.self_check;
        let in_person_due_on = if self_checks {
            last_in_person.as_ref().and_then(|d| add_months(d, settings.in_person_every_months))
        } else {
            None
        };

        let mut dues: Vec<(String, String, Vec<String>)> = Vec::new();
        if last_in_person.is_none() {
            dues.push(("driver-license-first-check".into(), as_of.clone(), vec![]));
        }
        for (due_on, classes) in &expiries {
            dues.push(("driver-license-class-expires".into(), due_on.clone(), classes.clone()));
        }
        for due_on in open_requests.get(&id).cloned().unwrap_or_default() {
            dues.push(("driver-license-request".into(), due_on, vec![]));
        }
        if periodic {
            if let Some(last) = &last_any {
                if let Some(due) = add_months(last, settings.interval_months) {
                    dues.push(("driver-license-check-due".into(), due, vec![]));
                }
            }
        }
        if let Some(due) = in_person_due_on {
            dues.push(("driver-license-in-person-due".into(), due, vec![]));
        }
        dues.sort_by(|a, b| a.1.cmp(&b.1));

        let department_ids = departments.get(&id).cloned().unwrap_or_default();
        for (kind, due_on, classes) in dues {
            let suffix = if kind == "driver-license-class-expires" || kind == "driver-license-request" {
                format!(":{due_on}")
            } else {
                String::new()
            };
            out.push(DeadlineInput {
                id: format!("{kind}:{id_str}{suffix}"),
                kind: kind.clone(),
                title: license_title(&kind, &classes),
                subject_type: "masterdata.person".into(),
                subject_id: id_str.clone(),
                subject_label: label.clone(),
                due_on,
                lead_days: settings.lead_days,
                department_ids: department_ids.clone(),
                permissions: vec![CHECK.into()],
                person_ids: None,
                group: None,
                health: false,
                person_id: None,
                to: Some(format!("/masterdata/persons/{id_str}/driver-license")),
                held: false,
            });
        }
    }
    Ok(out)
}
