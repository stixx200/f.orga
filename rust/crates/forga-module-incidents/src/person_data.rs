//! Incidents person describe + erasure (Nest `IncidentsData` / `IncidentsPersonData`).

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Utc};
use forga_core::person_data::{
    self, AnonymizeContext, DescribeContext, ErasureArea, ErasureAreaInput, ErasureContext, ErasureOutcome,
    LocalizedText, PersonDataBlock, PersonDataRecords, PersonDataSection,
};
use serde_json::Value;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::units::get_unit;

async fn describe_person(pool: PgPool, person_id: String, ctx: DescribeContext) -> Result<Vec<PersonDataSection>, sqlx::Error> {
    let assignments = sqlx::query(
        r#"select p.id::text as id, p.function, p.vehicle_id, p.standby_station_id, p.breathing_apparatus,
                  p.breathing_minutes, p.chemical_suit, p."from", p."to", p.injured, p.killed,
                  p.loss_of_earnings, p.during_working_hours, p.booked_via,
                  r.id as report_id, r.department_id, r.unit, r.number, r.alarmed_at as report_alarmed,
                  r.returned_at as report_returned,
                  i.id as incident_id, i.alarm_keyword, i.alarmed_at, i.location
           from incidents.report_personnel p
           join incidents.report r on r.id = p.report_id
           join incidents.incident i on i.id = r.incident_id
           where p.person_id = $1
           order by i.alarmed_at desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;

    let authored = sqlx::query(
        r#"select r.id::text as id, r.department_id, r.unit, r.number, r.status,
                  i.alarm_keyword, i.alarmed_at
           from incidents.report r
           join incidents.incident i on i.id = r.incident_id
           where r.author_person_id = $1
           order by i.alarmed_at desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;

    if assignments.is_empty() && authored.is_empty() {
        return Ok(vec![]);
    }

    let vehicles: HashMap<String, String> = sqlx::query(
        "select id::text as id, designation from masterdata.vehicle",
    )
    .fetch_all(&pool)
    .await?
    .into_iter()
    .map(|r| (r.get("id"), r.get("designation")))
    .collect();
    let stations: HashMap<String, String> = sqlx::query("select id::text as id, name from masterdata.station")
        .fetch_all(&pool)
        .await?
        .into_iter()
        .map(|r| (r.get("id"), r.get("name")))
        .collect();
    let functions: HashMap<String, String> = sqlx::query(
        "select key, name from masterdata.catalog_entry where kind = 'function'",
    )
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
    let departments: HashMap<String, String> = sqlx::query(
        "select id::text as id, coalesce(nullif(short_name, ''), name) as label from masterdata.department",
    )
    .fetch_all(&pool)
    .await?
    .into_iter()
    .map(|r| (r.get("id"), r.get("label")))
    .collect();
    let keywords: HashMap<String, String> = sqlx::query("select key, name from incidents.alarm_keyword")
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

    let keyword = |key: &str| -> String {
        match keywords.get(key) {
            Some(name) if name != key => format!("{key} {name}"),
            _ => key.to_string(),
        }
    };
    let place = |location: &Value| {
        let district = location.get("district").and_then(|v| v.as_str()).unwrap_or("");
        let city = location.get("city").and_then(|v| v.as_str()).unwrap_or("");
        ctx.value(Some(if !district.is_empty() { district } else { city }).filter(|s| !s.is_empty()))
    };
    let unit = |department_id: Option<&str>, unit_key: Option<&str>| -> String {
        if let Some(id) = department_id {
            if let Some(name) = departments.get(id) {
                return name.clone();
            }
        }
        if let Some(u) = get_unit(unit_key) {
            return match ctx.language {
                forga_core::person_data::Language::De => u.label.0.to_string(),
                forga_core::person_data::Language::En => u.label.1.to_string(),
            };
        }
        String::new()
    };

    let mut blocks = Vec::new();
    let mut years: BTreeMap<String, (HashSet<String>, f64)> = BTreeMap::new();
    if !assignments.is_empty() {
        let mut rows = Vec::new();
        for a in &assignments {
            let alarmed_at: DateTime<Utc> = a.get("alarmed_at");
            let report_alarmed: DateTime<Utc> = a.get("report_alarmed");
            let report_returned: DateTime<Utc> = a.get("report_returned");
            let from: DateTime<Utc> = a.get::<Option<DateTime<Utc>>, _>("from").unwrap_or(report_alarmed);
            let to: DateTime<Utc> = a.get::<Option<DateTime<Utc>>, _>("to").unwrap_or(report_returned);
            let year = ctx.date_of(alarmed_at).chars().rev().take(4).collect::<String>().chars().rev().collect::<String>();
            let entry = years.entry(year).or_insert((HashSet::new(), 0.0));
            entry.0.insert(a.get::<Uuid, _>("incident_id").to_string());
            entry.1 += ((to.timestamp_millis() - from.timestamp_millis()) as f64 / 3_600_000.0).max(0.0);

            let breathing = if a.get::<bool, _>("breathing_apparatus") {
                let mut parts = vec![ctx.t("ja", "yes")];
                if let Some(m) = a.get::<Option<i32>, _>("breathing_minutes") {
                    parts.push(format!("{m} min"));
                }
                if a.get::<bool, _>("chemical_suit") {
                    parts.push(ctx.t("Chemikalienschutzanzug", "chemical protection suit"));
                }
                parts.join(", ")
            } else if a.get::<bool, _>("chemical_suit") {
                ctx.t("Chemikalienschutzanzug", "chemical protection suit")
            } else {
                ctx.t("nein", "no")
            };
            let vehicle = if let Some(station) = a.get::<Option<String>, _>("standby_station_id") {
                let name = stations.get(&station).cloned().unwrap_or_default();
                ctx.t(
                    &format!("Bereitschaft {name}").trim_end().to_string(),
                    &format!("standby {name}").trim_end().to_string(),
                )
            } else {
                ctx.value(
                    a.get::<Option<String>, _>("vehicle_id")
                        .as_ref()
                        .and_then(|id| vehicles.get(id).map(|s| s.as_str())),
                )
            };
            let notes = [
                if a.get::<bool, _>("loss_of_earnings") {
                    Some(ctx.t("Verdienstausfall", "loss of earnings"))
                } else {
                    None
                },
                if a.get::<bool, _>("during_working_hours") {
                    Some(ctx.t("während der Arbeitszeit", "during working hours"))
                } else {
                    None
                },
                if a.get::<Option<String>, _>("booked_via").as_deref() == Some("info-terminal") {
                    Some(ctx.t("am Infoterminal eingetragen", "booked at the info terminal"))
                } else {
                    None
                },
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(", ");
            let function = a.get::<Option<String>, _>("function");
            rows.push(vec![
                ctx.date_of(alarmed_at),
                keyword(&a.get::<String, _>("alarm_keyword")),
                place(&a.get::<Value, _>("location")),
                {
                    let u = unit(
                        a.get::<Option<String>, _>("department_id").as_deref(),
                        a.get::<Option<String>, _>("unit").as_deref(),
                    );
                    if u.is_empty() { "–".into() } else { u }
                },
                {
                    let label = function
                        .as_ref()
                        .map(|f| functions.get(f).map(|s| s.as_str()).unwrap_or(f.as_str()));
                    ctx.value(label)
                },
                vehicle,
                format!("{}–{}", ctx.time_of(from), ctx.time_of(to)),
                breathing,
                if a.get::<bool, _>("killed") {
                    ctx.t("tödlich verletzt", "killed")
                } else {
                    ctx.yes_no(Some(a.get::<bool, _>("injured")))
                },
                if notes.is_empty() { "–".into() } else { notes },
            ]);
        }
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Ihre Einsätze", "Your incidents")),
            columns: vec![
                ctx.t("Datum", "Date"),
                ctx.t("Stichwort", "Keyword"),
                ctx.t("Ort", "Place"),
                ctx.t("Abteilung", "Department"),
                ctx.t("Funktion", "Function"),
                ctx.t("Fahrzeug", "Vehicle"),
                ctx.t("Zeit", "Time"),
                ctx.t("Atemschutz", "Breathing apparatus"),
                ctx.t("Verletzt", "Injured"),
                ctx.t("Hinweise", "Notes"),
            ],
            rows,
            summary: years
                .iter()
                .map(|(year, (incidents, hours))| {
                    let n = incidents.len();
                    ctx.t(
                        &format!(
                            "{year}: {n} {}, {} Stunden",
                            if n == 1 { "Einsatz" } else { "Einsätze" },
                            ctx.number(*hours, Some(1))
                        ),
                        &format!(
                            "{year}: {n} {}, {} hours",
                            if n == 1 { "incident" } else { "incidents" },
                            ctx.number(*hours, Some(1))
                        ),
                    )
                })
                .collect(),
        });
    }

    if !authored.is_empty() {
        let status = |s: &str| match s {
            "draft" => ctx.t("Entwurf", "draft"),
            "review" => ctx.t("zur Prüfung", "in review"),
            "released-compensation" => ctx.t("freigegeben (Entschädigung)", "released (compensation)"),
            "released-billing" => ctx.t("freigegeben (Abrechnung)", "released (billing)"),
            _ => s.to_string(),
        };
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Einsatzberichte, die Sie verfasst haben", "Incident reports you wrote")),
            columns: vec![
                ctx.t("Datum", "Date"),
                ctx.t("Stichwort", "Keyword"),
                ctx.t("Bericht", "Report"),
                ctx.t("Stand", "Status"),
            ],
            rows: authored
                .iter()
                .map(|r| {
                    let alarmed_at: DateTime<Utc> = r.get("alarmed_at");
                    let report = [
                        unit(
                            r.get::<Option<String>, _>("department_id").as_deref(),
                            r.get::<Option<String>, _>("unit").as_deref(),
                        ),
                        r.get::<String, _>("number"),
                    ]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                    vec![
                        ctx.date_of(alarmed_at),
                        keyword(&r.get::<String, _>("alarm_keyword")),
                        report,
                        status(&r.get::<String, _>("status")),
                    ]
                })
                .collect(),
            summary: vec![],
        });
    }

    blocks.push(PersonDataBlock::Text {
        title: None,
        text: ctx.t(
            "Andere Einsatzkräfte, Geschädigte, Zeugen und die Beschreibung des Einsatzes sind nicht aufgeführt (Art. 15 Abs. 4 DSGVO).",
            "Other members of the crew, injured parties, witnesses and the description of the incident are not listed (Art. 15(4) GDPR).",
        ),
    });

    let health = assignments.iter().any(|a| a.get::<bool, _>("injured") || a.get::<bool, _>("killed"));
    let ids: Vec<String> = assignments.iter().map(|a| a.get("id")).collect();

    Ok(vec![PersonDataSection {
        key: "incidents".into(),
        title: ctx.t("Einsätze", "Incidents"),
        activity: "incidents.reports".into(),
        categories: vec![
            ctx.t("Einsatzzeiten und Funktionen", "Incident times and functions"),
            ctx.t("Atemschutzeinsätze", "Breathing apparatus operations"),
        ],
        health,
        blocks,
        records: vec![PersonDataRecords {
            entity: "incidents.report_personnel".into(),
            ids,
            label: Some(ctx.t("Einsatzteilnahme", "Participation")),
        }],
        labels: vec![],
    }])
}

async fn anonymize_personnel(pool: &PgPool, person_ids: &[String]) -> Result<(), sqlx::Error> {
    let rows = sqlx::query(
        r#"select id, compensation_override from incidents.report_personnel where person_id = any($1)"#,
    )
    .bind(person_ids)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(());
    }
    for r in &rows {
        let id: Uuid = r.get("id");
        let override_val: Option<Value> = r.get("compensation_override");
        if let Some(mut o) = override_val {
            if o.get("reason").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty()) {
                if let Some(obj) = o.as_object_mut() {
                    obj.insert("reason".into(), Value::String(String::new()));
                }
                sqlx::query("update incidents.report_personnel set compensation_override = $2 where id = $1")
                    .bind(id)
                    .bind(&o)
                    .execute(pool)
                    .await?;
            }
        }
    }
    let ids: Vec<String> = rows.iter().map(|r| r.get::<Uuid, _>("id").to_string()).collect();
    sqlx::query("delete from core.history where entity = 'incidents.report_personnel' and entity_id = any($1)")
        .bind(&ids)
        .execute(pool)
        .await?;
    Ok(())
}

async fn erasure(pool: PgPool, person_id: String, _ctx: ErasureContext) -> Result<Vec<ErasureAreaInput>, sqlx::Error> {
    let rows = sqlx::query(
        r#"select p.id, r.id as report_id
           from incidents.report_personnel p
           join incidents.report r on r.id = p.report_id
           where p.person_id = $1"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    let authored: i64 = sqlx::query_scalar("select count(*) from incidents.report where author_person_id = $1")
        .bind(&person_id)
        .fetch_one(&pool)
        .await?;
    if rows.is_empty() && authored == 0 {
        return Ok(vec![]);
    }
    let incidents = rows.iter().map(|r| r.get::<Uuid, _>("report_id")).collect::<HashSet<_>>().len();
    let mut parts_de = Vec::new();
    let mut parts_en = Vec::new();
    if incidents > 0 {
        parts_de.push(format!(
            "{incidents} {} als Einsatzkraft",
            if incidents == 1 { "Einsatzbericht" } else { "Einsatzberichte" }
        ));
        parts_en.push(format!(
            "{incidents} incident {} as crew member",
            if incidents == 1 { "report" } else { "reports" }
        ));
    }
    if authored > 0 {
        parts_de.push(format!("{authored} als Verfasser"));
        parts_en.push(format!("{authored} as author"));
    }
    Ok(vec![ErasureAreaInput {
        key: "incidents.personnel".into(),
        title: LocalizedText::new("Einsätze", "Incidents"),
        data: LocalizedText::new(parts_de.join(", "), parts_en.join(", ")),
        count: rows.len() as i64 + authored,
        outcome: ErasureOutcome::Anonymize,
        keep_until: None,
        reason: Some(LocalizedText::new(
            "Einsätze bleiben im Wachbuch und in der Statistik; der Name folgt den Grunddaten",
            "Incidents stay in the record and the statistics; the name follows the basic data",
        )),
        identity: false,
    }])
}

async fn erase(pool: PgPool, person_id: String, _areas: Vec<ErasureArea>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    anonymize_personnel(&pool, &[person_id]).await
}

async fn anonymize(pool: PgPool, person_ids: Vec<String>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    anonymize_personnel(&pool, &person_ids).await
}

pub fn register_person_data() {
    person_data::register("incidents")
        .describe(describe_person)
        .erasure(erasure)
        .erase(erase)
        .anonymize(anonymize)
        .finish();
}
