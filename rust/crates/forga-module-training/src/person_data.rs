//! Training person describe + erasure (Nest `TrainingData`).

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use forga_core::person_data::{
    self, AnonymizeContext, DescribeContext, ErasureArea, ErasureAreaInput, ErasureContext, ErasureOutcome,
    LocalizedText, PersonDataBlock, PersonDataRecords, PersonDataSection,
};
use serde_json::Value;
use sqlx::{PgPool, Row};
use uuid::Uuid;

fn hours(from: DateTime<Utc>, to: DateTime<Utc>) -> f64 {
    ((to.timestamp_millis() - from.timestamp_millis()) as f64) / 3_600_000.0
}

async fn describe_person(pool: PgPool, person_id: String, ctx: DescribeContext) -> Result<Vec<PersonDataSection>, sqlx::Error> {
    let attendance = sqlx::query(
        r#"select a.id::text as id, a.status, a."from", a."to", a.role, a.breathing_apparatus, a.kilojoules,
                  a.passed, a.injured, a.checked_in_via, a.excuse_reason, a.note,
                  s.id as session_id, s.title, s.type, s.starts_at, s.ends_at
           from training.attendance a
           join training.session s on s.id = a.session_id
           where a.person_id = $1
           order by s.starts_at desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;

    let led = sqlx::query(
        r#"select id::text as id, title, type, starts_at, ends_at, responsible_person_id, instructor_ids
           from training.session
           where responsible_person_id = $1 or $1 = any(instructor_ids)
           order by starts_at desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;

    if attendance.is_empty() && led.is_empty() {
        return Ok(vec![]);
    }

    let types: BTreeMap<String, String> = sqlx::query("select key, name from training.session_type")
        .fetch_all(&pool)
        .await?
        .into_iter()
        .map(|r| {
            let key: String = r.get("key");
            let name: Value = r.get("name");
            let label = name
                .get(ctx.language.as_str())
                .or_else(|| name.get("de"))
                .and_then(|v| v.as_str())
                .unwrap_or(&key)
                .to_string();
            (key, label)
        })
        .collect();

    let session_label = |title: &str, ty: &str| -> String {
        let type_name = types.get(ty).cloned().unwrap_or_default();
        [title.to_string(), type_name].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
    };

    let status = |s: &str| match s {
        "present" => ctx.t("anwesend", "present"),
        "excused" => ctx.t("entschuldigt", "excused"),
        "absent" => ctx.t("abwesend", "absent"),
        _ => s.to_string(),
    };
    let reason = |r: &str| match r {
        "work" => ctx.t("Arbeit", "work"),
        "private" => ctx.t("privat", "private"),
        "sick" => ctx.t("krank", "sick"),
        "vacation" => ctx.t("Urlaub", "vacation"),
        "other" => ctx.t("sonstiges", "other"),
        _ => r.to_string(),
    };

    let mut blocks = Vec::new();
    let mut years: BTreeMap<String, (i64, f64, i64)> = BTreeMap::new();
    if !attendance.is_empty() {
        let mut rows = Vec::new();
        for a in &attendance {
            let starts_at: DateTime<Utc> = a.get("starts_at");
            let ends_at: DateTime<Utc> = a.get("ends_at");
            let from: DateTime<Utc> = a.get::<Option<DateTime<Utc>>, _>("from").unwrap_or(starts_at);
            let to: DateTime<Utc> = a.get::<Option<DateTime<Utc>>, _>("to").unwrap_or(ends_at);
            let year = ctx.date_of(starts_at).chars().rev().take(4).collect::<String>().chars().rev().collect::<String>();
            let entry = years.entry(year).or_insert((0, 0.0, 0));
            entry.2 += 1;
            if a.get::<String, _>("status") == "present" {
                entry.0 += 1;
                entry.1 += hours(from, to).max(0.0);
            }
            let mut status_parts = vec![status(&a.get::<String, _>("status"))];
            if let Some(r) = a.get::<Option<String>, _>("excuse_reason") {
                status_parts.push(reason(&r));
            }
            match a.get::<Option<String>, _>("checked_in_via").as_deref() {
                Some("info-terminal") => status_parts.push(ctx.t("am Infoterminal eingetragen", "checked in at the info terminal")),
                Some("qr") => status_parts.push(ctx.t("per QR-Code eingetragen", "checked in by QR code")),
                _ => {}
            }
            let breathing = if a.get::<bool, _>("breathing_apparatus") {
                let mut parts = vec![ctx.t("ja", "yes")];
                if let Some(kj) = a.get::<Option<i32>, _>("kilojoules") {
                    parts.push(format!("{} kJ", ctx.number(kj as f64, None)));
                }
                match a.get::<Option<bool>, _>("passed") {
                    Some(true) => parts.push(ctx.t("bestanden", "passed")),
                    Some(false) => parts.push(ctx.t("nicht bestanden", "not passed")),
                    None => {}
                }
                parts.join(", ")
            } else {
                ctx.t("nein", "no")
            };
            let note = [
                if a.get::<bool, _>("injured") {
                    Some(ctx.t("verletzt", "injured"))
                } else {
                    None
                },
                a.get::<Option<String>, _>("note").filter(|s| !s.is_empty()),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("; ");
            rows.push(vec![
                ctx.date_of(starts_at),
                session_label(&a.get::<String, _>("title"), &a.get::<String, _>("type")),
                format!("{}–{}", ctx.time_of(from), ctx.time_of(to)),
                status_parts.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", "),
                ctx.value(a.get::<Option<String>, _>("role").as_deref()),
                breathing,
                if note.is_empty() { "–".into() } else { note },
            ]);
        }
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Anwesenheit bei Diensten", "Attendance at sessions")),
            columns: vec![
                ctx.t("Datum", "Date"),
                ctx.t("Dienst", "Session"),
                ctx.t("Zeit", "Time"),
                ctx.t("Stand", "Status"),
                ctx.t("Funktion", "Function"),
                ctx.t("Atemschutz", "Breathing apparatus"),
                ctx.t("Bemerkung", "Remark"),
            ],
            rows,
            summary: years
                .iter()
                .map(|(year, (present, hours, total))| {
                    ctx.t(
                        &format!("{year}: {present} von {total} Diensten anwesend, {} Stunden", ctx.number(*hours, Some(1))),
                        &format!("{year}: present at {present} of {total} sessions, {} hours", ctx.number(*hours, Some(1))),
                    )
                })
                .collect(),
        });
    }

    if !led.is_empty() {
        let mut rows = Vec::new();
        for s in &led {
            let starts_at: DateTime<Utc> = s.get("starts_at");
            let mut tasks = Vec::new();
            if s.get::<Option<String>, _>("responsible_person_id").as_deref() == Some(person_id.as_str()) {
                tasks.push(ctx.t("verantwortlich", "responsible"));
            }
            let instructors: Vec<String> = s.get("instructor_ids");
            if instructors.iter().any(|id| id == &person_id) {
                tasks.push(ctx.t("Ausbilder", "instructor"));
            }
            rows.push(vec![
                ctx.date_of(starts_at),
                session_label(&s.get::<String, _>("title"), &s.get::<String, _>("type")),
                tasks.join(", "),
            ]);
        }
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t(
                "Dienste, die Sie verantwortet oder ausgebildet haben",
                "Sessions you were responsible for or taught",
            )),
            columns: vec![ctx.t("Datum", "Date"), ctx.t("Dienst", "Session"), ctx.t("Aufgabe", "Task")],
            rows,
            summary: vec![],
        });
    }

    let health = attendance.iter().any(|a| {
        a.get::<Option<String>, _>("excuse_reason").as_deref() == Some("sick") || a.get::<bool, _>("injured")
    });
    let ids: Vec<String> = attendance.iter().map(|a| a.get("id")).collect();

    Ok(vec![PersonDataSection {
        key: "training".into(),
        title: ctx.t("Dienste", "Sessions"),
        activity: "training.sessions".into(),
        categories: vec![
            ctx.t("Anwesenheit und Dienstzeiten", "Attendance and times"),
            ctx.t("Entschuldigungen mit Grund", "Excuses with reason"),
        ],
        health,
        blocks,
        records: vec![PersonDataRecords {
            entity: "training.attendance".into(),
            ids,
            label: Some(ctx.t("Anwesenheit", "Attendance")),
        }],
        labels: vec![],
    }])
}

async fn anonymize_attendances(pool: &PgPool, person_ids: &[String]) -> Result<(), sqlx::Error> {
    let ids: Vec<Uuid> = sqlx::query_scalar("select id from training.attendance where person_id = any($1)")
        .bind(person_ids)
        .fetch_all(pool)
        .await?;
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query("update training.attendance set note = '', excuse_reason = null where person_id = any($1)")
        .bind(person_ids)
        .execute(pool)
        .await?;
    let id_strs: Vec<String> = ids.iter().map(ToString::to_string).collect();
    sqlx::query("delete from core.history where entity = 'training.attendance' and entity_id = any($1)")
        .bind(&id_strs)
        .execute(pool)
        .await?;
    Ok(())
}

async fn erasure(pool: PgPool, person_id: String, _ctx: ErasureContext) -> Result<Vec<ErasureAreaInput>, sqlx::Error> {
    let count: i64 = sqlx::query_scalar("select count(*) from training.attendance where person_id = $1")
        .bind(&person_id)
        .fetch_one(&pool)
        .await?;
    if count == 0 {
        return Ok(vec![]);
    }
    Ok(vec![ErasureAreaInput {
        key: "training.attendance".into(),
        title: LocalizedText::new("Dienste", "Sessions"),
        data: LocalizedText::new(
            format!(
                "{count} {}",
                if count == 1 {
                    "Eintrag in einer Anwesenheitsliste"
                } else {
                    "Einträge in Anwesenheitslisten"
                }
            ),
            format!(
                "{count} {}",
                if count == 1 {
                    "entry in an attendance list"
                } else {
                    "entries in attendance lists"
                }
            ),
        ),
        count,
        outcome: ErasureOutcome::Anonymize,
        keep_until: None,
        reason: Some(LocalizedText::new(
            "Anwesenheit bleibt im Dienst, ohne Entschuldigungen",
            "Attendance stays in the session, without excuses",
        )),
        identity: false,
    }])
}

async fn erase(pool: PgPool, person_id: String, _areas: Vec<ErasureArea>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    anonymize_attendances(&pool, &[person_id]).await
}

async fn anonymize(pool: PgPool, person_ids: Vec<String>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    anonymize_attendances(&pool, &person_ids).await
}

pub fn register_person_data() {
    person_data::register("training")
        .describe(describe_person)
        .erasure(erasure)
        .erase(erase)
        .anonymize(anonymize)
        .finish();
}
