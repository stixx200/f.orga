//! Duty-officer person describe + erasure (Nest `DutyOfficerRetention`).

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use forga_core::person_data::{
    self, AnonymizeContext, DescribeContext, ErasureArea, ErasureAreaInput, ErasureContext, ErasureOutcome,
    LocalizedText, PersonDataBlock, PersonDataRecords, PersonDataSection,
};
use serde_json::Value;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::compensation::{duty_compensation, DutyKind};

async fn load_kinds(pool: &PgPool) -> Result<Vec<DutyKind>, sqlx::Error> {
    let value: Option<Value> = sqlx::query_scalar(
        r#"select value from core.setting where section = 'duty-officer.general'"#,
    )
    .fetch_optional(pool)
    .await?;
    let Some(value) = value else {
        return Ok(vec![]);
    };
    let kinds = value
        .get("dutyKinds")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(kinds
        .into_iter()
        .filter_map(|k| {
            let key = k.get("key")?.as_str()?.to_string();
            let unit = k.get("unit").and_then(|v| v.as_str()).unwrap_or("full-day").to_string();
            let rates = k
                .get("rates")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|r| Some((r.get("validFrom")?.as_str()?.to_string(), r.get("amountPerDay")?.as_f64()?)))
                .collect();
            Some(DutyKind { key, unit, rates })
        })
        .collect())
}

fn kind_name(kinds: &Value, key: &str, ctx: &DescribeContext) -> String {
    kinds
        .as_array()
        .into_iter()
        .flatten()
        .find(|k| k.get("key").and_then(|v| v.as_str()) == Some(key))
        .and_then(|k| k.get("name"))
        .map(|name| {
            name.get(ctx.language.as_str())
                .or_else(|| name.get("de"))
                .and_then(|v| v.as_str())
                .unwrap_or(key)
                .to_string()
        })
        .unwrap_or_else(|| ctx.t("Sonderdienst", "special duty"))
}

async fn describe_person(pool: PgPool, person_id: String, ctx: DescribeContext) -> Result<Vec<PersonDataSection>, sqlx::Error> {
    let duties = sqlx::query(
        r#"select id::text as id, kind, "from", "to", notes
           from duty_officer.duty_assignment
           where person_id = $1
           order by "from" desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if duties.is_empty() {
        return Ok(vec![]);
    }
    let kinds = load_kinds(&pool).await?;
    let settings: Option<Value> = sqlx::query_scalar(
        r#"select value from core.setting where section = 'duty-officer.general'"#,
    )
    .fetch_optional(&pool)
    .await?;
    let kind_names = settings
        .as_ref()
        .and_then(|v| v.get("dutyKinds"))
        .cloned()
        .unwrap_or_else(|| Value::Array(vec![]));

    let mut years: BTreeMap<String, (i64, i64, f64)> = BTreeMap::new();
    let mut rows = Vec::new();
    for d in &duties {
        let from: DateTime<Utc> = d.get("from");
        let to: DateTime<Utc> = d.get("to");
        let from_iso = from.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let to_iso = to.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let kind: String = d.get("kind");
        let comp = duty_compensation(&from_iso, &to_iso, &kind, &kinds);
        let year = ctx.date_of(from).chars().rev().take(4).collect::<String>().chars().rev().collect::<String>();
        let entry = years.entry(year).or_insert((0, 0, 0.0));
        entry.0 += 1;
        entry.1 += comp.days;
        entry.2 += comp.amount;
        let notes: String = d.get("notes");
        rows.push(vec![
            kind_name(&kind_names, &kind, &ctx),
            ctx.date_time_of(from),
            ctx.date_time_of(to),
            ctx.number(comp.days as f64, None),
            if comp.rate.is_none() {
                "–".into()
            } else {
                ctx.money(Some(comp.amount))
            },
            ctx.value(Some(notes.as_str()).filter(|s| !s.is_empty())),
        ]);
    }

    let ids: Vec<String> = duties.iter().map(|d| d.get("id")).collect();
    Ok(vec![PersonDataSection {
        key: "duty-officer".into(),
        title: ctx.t("Einsatzleiter vom Dienst", "Duty officer"),
        activity: "duty-officer.roster".into(),
        categories: vec![ctx.t("Dienstplan (Sonderdienste)", "Duty roster (special duties)")],
        health: false,
        blocks: vec![PersonDataBlock::Table {
            title: Some(ctx.t("Dienste im Dienstplan", "Duties in the roster")),
            columns: vec![
                ctx.t("Dienst", "Duty"),
                ctx.t("Von", "From"),
                ctx.t("Bis", "To"),
                ctx.t("Tage", "Days"),
                ctx.t("Entschädigung", "Compensation"),
                ctx.t("Notiz", "Note"),
            ],
            rows,
            summary: years
                .iter()
                .map(|(year, (duties, days, amount))| {
                    ctx.t(
                        &format!("{year}: {duties} Dienste, {} Tage, {}", ctx.number(*days as f64, None), ctx.money(Some(*amount))),
                        &format!("{year}: {duties} duties, {} days, {}", ctx.number(*days as f64, None), ctx.money(Some(*amount))),
                    )
                })
                .collect(),
        }],
        records: vec![PersonDataRecords {
            entity: "duty_officer.duty_assignment".into(),
            ids,
            label: Some(ctx.t("Dienst", "Duty")),
        }],
        labels: vec![],
    }])
}

async fn anonymize_duties(pool: &PgPool, person_ids: &[String]) -> Result<(), sqlx::Error> {
    let duties: Vec<Uuid> = sqlx::query_scalar(
        "select id from duty_officer.duty_assignment where person_id = any($1)",
    )
    .bind(person_ids)
    .fetch_all(pool)
    .await?;
    if duties.is_empty() {
        return Ok(());
    }
    sqlx::query("update duty_officer.duty_assignment set notes = '' where person_id = any($1)")
        .bind(person_ids)
        .execute(pool)
        .await?;
    let ids: Vec<String> = duties.iter().map(ToString::to_string).collect();
    sqlx::query("delete from core.history where entity = 'duty_officer.duty_assignment' and entity_id = any($1)")
        .bind(&ids)
        .execute(pool)
        .await?;
    Ok(())
}

async fn erasure(pool: PgPool, person_id: String, _ctx: ErasureContext) -> Result<Vec<ErasureAreaInput>, sqlx::Error> {
    let count: i64 = sqlx::query_scalar("select count(*) from duty_officer.duty_assignment where person_id = $1")
        .bind(&person_id)
        .fetch_one(&pool)
        .await?;
    if count == 0 {
        return Ok(vec![]);
    }
    Ok(vec![ErasureAreaInput {
        key: "duty-officer.roster".into(),
        title: LocalizedText::new("Einsatzleiter vom Dienst", "Duty officer"),
        data: LocalizedText::new(
            format!("{count} {} im Dienstplan", if count == 1 { "Dienst" } else { "Dienste" }),
            format!("{count} {} in the roster", if count == 1 { "duty" } else { "duties" }),
        ),
        count,
        outcome: ErasureOutcome::Anonymize,
        keep_until: None,
        reason: Some(LocalizedText::new(
            "Dienste bleiben für Entschädigung und Einsätze, ohne Notizen",
            "Duties stay for allowance and incidents, without notes",
        )),
        identity: false,
    }])
}

async fn erase(pool: PgPool, person_id: String, _areas: Vec<ErasureArea>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    anonymize_duties(&pool, &[person_id]).await
}

async fn anonymize(pool: PgPool, person_ids: Vec<String>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    anonymize_duties(&pool, &person_ids).await
}

pub fn register_person_data() {
    person_data::register("duty-officer")
        .describe(describe_person)
        .erasure(erasure)
        .erase(erase)
        .anonymize(anonymize)
        .finish();
}
