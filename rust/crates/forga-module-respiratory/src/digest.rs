//! Deadline provider for the weekly digest (Nest `RespiratoryProtectionData.deadlines`).

use forga_core::db::Db;
use forga_core::digest::{self, DeadlineInput, Text};
use forga_core::error::ForgaError;
use forga_core::validate::berlin_today;
use serde_json::Value;
use sqlx::Row;

use crate::fitness::{evaluate_fitness, FitnessEvidence};
use crate::write::{self, load_persons, load_rule, Person};

const EVIDENCE: &str = "respiratory-protection.evidence";
const SELF: &str = "respiratory-protection.self";

const TITLES: &[(&str, &str, &str)] = &[
    ("examination", "Eignungsuntersuchung erforderlich", "Medical examination required"),
    ("briefing", "Atemschutz-Unterweisung fällig", "BA briefing due"),
    ("stress-exercise", "Belastungsübung fällig", "Stress exercise due"),
    ("exercise", "Einsatzübung unter Atemschutz fällig", "Exercise under BA due"),
    ("chemical-suit", "CSA-Übung fällig", "Chemical suit exercise due"),
];

const OWN_TITLES: &[(&str, &str, &str)] = &[
    ("examination", "Ihre Eignungsuntersuchung ist fällig", "Your medical examination is due"),
    ("briefing", "Ihre Atemschutz-Unterweisung ist fällig", "Your BA briefing is due"),
    ("stress-exercise", "Ihre Belastungsübung ist fällig", "Your stress exercise is due"),
    ("exercise", "Ihre Einsatzübung unter Atemschutz ist fällig", "Your exercise under BA is due"),
    ("chemical-suit", "Ihre CSA-Übung ist fällig", "Your chemical suit exercise is due"),
];

fn title(table: &[(&str, &str, &str)], key: &str) -> Option<Text> {
    table.iter().find(|(k, _, _)| *k == key).map(|(_, de, en)| Text::new(*de, *en))
}

fn api_error(error: ForgaError) -> anyhow::Error {
    anyhow::anyhow!("{}", error.body.code)
}

/// Registers this module with the digest registry (Nest `DeadlineRegistry.register`).
pub fn register() {
    digest::register_deadline_provider("respiratory-protection", "respiratory-protection.evidence", |db, as_of| async move {
        deadlines(db, as_of).await
    });
}

async fn deadlines(db: Db, as_of: String) -> anyhow::Result<Vec<DeadlineInput>> {
    let pool = &db.pool;
    let rule = load_rule(pool).await.map_err(api_error)?;
    let today = if as_of.is_empty() { berlin_today() } else { as_of.clone() };
    let wearer_ids = write::wearer_ids(pool, &today).await.map_err(api_error)?;
    if wearer_ids.is_empty() {
        return Ok(Vec::new());
    }
    let persons = load_persons(pool, &wearer_ids).await.map_err(api_error)?;
    let rows = sqlx::query(
        r#"select person_id, kind, date, valid_until, kilojoules, passed, withdrawn, examination_group, result
           from respiratory_protection.evidence where person_id = any($1)"#,
    )
    .bind(&wearer_ids)
    .fetch_all(pool)
    .await?;
    let mut by_person: std::collections::HashMap<String, Vec<FitnessEvidence>> = std::collections::HashMap::new();
    for r in rows {
        by_person.entry(r.get("person_id")).or_default().push(FitnessEvidence {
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
    for person in &persons {
        if !person.is_wearer() {
            continue;
        }
        let evidence = by_person.get(&person.id).map(Vec::as_slice).unwrap_or(&[]);
        let (_, conditions, _) =
            evaluate_fitness(person.birth_date.as_deref(), &person.qualifications, evidence, &rule, &today);
        out.extend(own_deadlines(person, &conditions, &today, rule.lead_days as i64));
        out.extend(staff_deadlines(person, &conditions, &today, rule.lead_days as i64));
    }
    Ok(out)
}

fn own_deadlines(person: &Person, conditions: &[Value], today: &str, lead_days: i64) -> Vec<DeadlineInput> {
    conditions
        .iter()
        .filter_map(|c| {
            let key = c.get("key")?.as_str()?;
            let title = title(OWN_TITLES, key)?;
            Some(DeadlineInput {
                id: format!("own:{key}:{}", person.id),
                kind: format!("breathing-apparatus-own-{key}"),
                title,
                subject_type: "core.me".into(),
                subject_id: person.id.clone(),
                subject_label: person.subject_label(),
                due_on: due_on(c, today),
                lead_days,
                department_ids: person.department_ids.clone(),
                permissions: vec![SELF.into()],
                person_ids: Some(vec![person.id.clone()]),
                group: None,
                health: false,
                person_id: Some(person.id.clone()),
                to: None,
                held: false,
            })
        })
        .collect()
}

fn staff_deadlines(person: &Person, conditions: &[Value], today: &str, lead_days: i64) -> Vec<DeadlineInput> {
    conditions
        .iter()
        .filter_map(|c| {
            let key = c.get("key")?.as_str()?;
            let title = title(TITLES, key)?;
            let concerns = c.get("concerns").and_then(Value::as_bool).unwrap_or(false);
            let due = if !concerns {
                c.get("dueOn").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(today)
            } else {
                today
            };
            Some(DeadlineInput {
                id: format!("{key}:{}", person.id),
                kind: format!("breathing-apparatus-{key}"),
                title,
                subject_type: "masterdata.person".into(),
                subject_id: person.id.clone(),
                subject_label: person.subject_label(),
                due_on: due.to_string(),
                lead_days,
                department_ids: person.department_ids.clone(),
                permissions: vec![EVIDENCE.into()],
                person_ids: None,
                group: None,
                health: key == "examination",
                person_id: Some(person.id.clone()),
                to: Some(format!("/masterdata/persons/{}?tab=respiratory-protection", person.id)),
                held: false,
            })
        })
        .collect()
}

fn due_on(c: &Value, today: &str) -> String {
    c.get("dueOn")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(today)
        .to_string()
}
