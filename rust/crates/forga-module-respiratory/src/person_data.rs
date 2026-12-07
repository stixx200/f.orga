//! Respiratory-protection person describe + erasure (Nest `RespiratoryProtectionData`).

use std::collections::BTreeMap;

use forga_core::person_data::{
    self, AnonymizeContext, DescribeContext, ErasureArea, ErasureAreaInput, ErasureContext, ErasureOutcome,
    LocalizedText, PersonDataBlock, PersonDataRecords, PersonDataSection,
};
use sqlx::{PgPool, Row};

async fn describe_person(pool: PgPool, person_id: String, ctx: DescribeContext) -> Result<Vec<PersonDataSection>, sqlx::Error> {
    let evidence = sqlx::query(
        r#"select id::text as id, kind, date, valid_until, result, examination_group, restrictions,
                  examiner, facility, device, kilojoules, passed, minutes, note, withdrawn, source
           from respiratory_protection.evidence
           where person_id = $1
           order by date desc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if evidence.is_empty() {
        return Ok(vec![]);
    }

    let kind = |k: &str| match k {
        "examination" => ctx.t("Eignungsuntersuchung", "Medical examination"),
        "stress-exercise" => ctx.t("Belastungsübung", "Stress exercise"),
        "training-track" => ctx.t("Übungsstrecke", "Training track"),
        "briefing" => ctx.t("Unterweisung", "Briefing"),
        "exercise" => ctx.t("Einsatzübung unter Atemschutz", "Exercise under breathing apparatus"),
        "incident" => ctx.t("Einsatz unter Atemschutz", "Operation under breathing apparatus"),
        "chemical-suit" => ctx.t("Übung mit Chemikalienschutzanzug", "Chemical suit exercise"),
        _ => k.to_string(),
    };
    let result = |r: &str| match r {
        "no-concerns" => ctx.t("keine Bedenken", "no concerns"),
        "no-concerns-limited" => ctx.t("keine Bedenken, befristet", "no concerns, limited in time"),
        "no-concerns-conditional" => ctx.t("keine Bedenken unter Voraussetzungen", "no concerns under conditions"),
        "concerns" => ctx.t("Bedenken", "concerns"),
        _ => r.to_string(),
    };
    let device = |d: &str| match d {
        "compressed-air" => ctx.t("Pressluftatmer", "compressed air breathing apparatus"),
        "rebreather" => ctx.t("Kreislaufgerät", "rebreather"),
        "filter" => ctx.t("Filtergerät", "filter device"),
        _ => d.to_string(),
    };
    let group = |g: &str| match g {
        "up-to-5kg" => ctx.t("Geräte bis 5 kg", "devices up to 5 kg"),
        "over-5kg" => ctx.t("Geräte über 5 kg", "devices over 5 kg"),
        _ => g.to_string(),
    };
    let source = |s: &str| match s {
        "manual" => ctx.t("erfasst", "entered"),
        "training" => ctx.t("aus einem Dienst", "from a session"),
        "incidents" => ctx.t("aus einem Einsatzbericht", "from an incident report"),
        "import" => ctx.t("Tabellen-Import", "table import"),
        _ => "–".into(),
    };

    let mut years: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    let mut rows = Vec::new();
    for e in &evidence {
        let kind_s: String = e.get("kind");
        if kind_s == "incident" || kind_s == "exercise" {
            let year = e.get::<String, _>("date")[..4].to_string();
            let entry = years.entry(year).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += e.get::<Option<i32>, _>("minutes").unwrap_or(0) as i64;
        }
        let mut details = Vec::new();
        if let Some(r) = e.get::<Option<String>, _>("result") {
            details.push(result(&r));
        }
        if let Some(g) = e.get::<Option<String>, _>("examination_group") {
            details.push(group(&g));
        }
        if let Some(r) = e.get::<Option<String>, _>("restrictions").filter(|s| !s.is_empty()) {
            details.push(ctx.t(&format!("Einschränkungen: {r}"), &format!("restrictions: {r}")));
        }
        if let Some(ex) = e.get::<Option<String>, _>("examiner").filter(|s| !s.is_empty()) {
            details.push(ctx.t(&format!("Untersucher: {ex}"), &format!("examiner: {ex}")));
        }
        if let Some(f) = e.get::<Option<String>, _>("facility").filter(|s| !s.is_empty()) {
            details.push(ctx.t(&format!("Einrichtung: {f}"), &format!("facility: {f}")));
        }
        if let Some(d) = e.get::<Option<String>, _>("device") {
            details.push(device(&d));
        }
        if let Some(kj) = e.get::<Option<i32>, _>("kilojoules") {
            details.push(format!("{} kJ", ctx.number(kj as f64, None)));
        }
        match e.get::<Option<bool>, _>("passed") {
            Some(true) => details.push(ctx.t("bestanden", "passed")),
            Some(false) => details.push(ctx.t("nicht bestanden", "not passed")),
            None => {}
        }
        if let Some(m) = e.get::<Option<i32>, _>("minutes") {
            details.push(ctx.t(
                &format!("{} Minuten", ctx.number(m as f64, None)),
                &format!("{} minutes", ctx.number(m as f64, None)),
            ));
        }
        if let Some(n) = e.get::<Option<String>, _>("note").filter(|s| !s.is_empty()) {
            // The note of an incident names its location, which may point to third parties (e.g. the home of an
            // involved person): the record keeps it, the access report leaves it out.
            if e.get::<String, _>("source") == "incidents" {
                let parts: Vec<&str> = n.split(" · ").collect();
                let total = parts.len();
                let kept: Vec<&str> = parts
                    .into_iter()
                    .enumerate()
                    .filter(|(i, _)| total < 3 || *i != 1)
                    .map(|(_, p)| p)
                    .collect();
                details.push(kept.join(" · "));
            } else {
                details.push(n);
            }
        }
        if e.get::<bool, _>("withdrawn") {
            details.push(ctx.t("zurückgezogen", "withdrawn"));
        }
        rows.push(vec![
            ctx.date(Some(&e.get::<String, _>("date"))),
            kind(&kind_s),
            if details.is_empty() { "–".into() } else { details.join(", ") },
            ctx.date(e.get::<Option<String>, _>("valid_until").as_deref()),
            source(&e.get::<String, _>("source")),
        ]);
    }

    let health = evidence.iter().any(|e| e.get::<String, _>("kind") == "examination");
    let ids: Vec<String> = evidence.iter().map(|e| e.get("id")).collect();

    Ok(vec![PersonDataSection {
        key: "respiratory-protection".into(),
        title: ctx.t("Atemschutz", "Breathing apparatus"),
        activity: "respiratory-protection.fitness".into(),
        categories: vec![
            ctx.t("Atemschutznachweise", "Breathing apparatus records"),
            ctx.t("Eignungsuntersuchungen mit Ergebnis", "Medical examinations with result"),
        ],
        health,
        blocks: vec![PersonDataBlock::Table {
            title: None,
            columns: vec![
                ctx.t("Datum", "Date"),
                ctx.t("Nachweis", "Record"),
                ctx.t("Ergebnis und Angaben", "Result and details"),
                ctx.t("Gültig bis", "Valid until"),
                ctx.t("Herkunft", "Source"),
            ],
            rows,
            summary: years
                .iter()
                .map(|(year, (count, minutes))| {
                    ctx.t(
                        &format!("{year}: {count} Einsätze und Übungen unter Atemschutz, {} Minuten", ctx.number(*minutes as f64, None)),
                        &format!(
                            "{year}: {count} operations and exercises under breathing apparatus, {} minutes",
                            ctx.number(*minutes as f64, None)
                        ),
                    )
                })
                .collect(),
        }],
        records: vec![PersonDataRecords {
            entity: "respiratory_protection.evidence".into(),
            ids,
            label: Some(ctx.t("Nachweis", "Record")),
        }],
        labels: vec![],
    }])
}

async fn anonymize_evidence(pool: &PgPool, person_ids: &[String]) -> Result<(), sqlx::Error> {
    let ids: Vec<String> = sqlx::query_scalar("select id::text from respiratory_protection.evidence where person_id = any($1)")
        .bind(person_ids)
        .fetch_all(pool)
        .await?;
    if !ids.is_empty() {
        sqlx::query("delete from core.history where entity = 'respiratory_protection.evidence' and entity_id = any($1)")
            .bind(&ids)
            .execute(pool)
            .await?;
        sqlx::query("delete from respiratory_protection.evidence where person_id = any($1) and kind = 'examination'")
            .bind(person_ids)
            .execute(pool)
            .await?;
        sqlx::query(
            r#"update respiratory_protection.evidence
               set examiner = '', facility = '', restrictions = '', note = ''
               where person_id = any($1)"#,
        )
        .bind(person_ids)
        .execute(pool)
        .await?;
    }
    sqlx::query("delete from respiratory_protection.status where person_id = any($1)")
        .bind(person_ids)
        .execute(pool)
        .await?;
    Ok(())
}

async fn erasure(pool: PgPool, person_id: String, _ctx: ErasureContext) -> Result<Vec<ErasureAreaInput>, sqlx::Error> {
    let rows = sqlx::query("select id::text as id, kind from respiratory_protection.evidence where person_id = $1")
        .bind(&person_id)
        .fetch_all(&pool)
        .await?;
    if rows.is_empty() {
        return Ok(vec![]);
    }
    let examinations = rows.iter().filter(|r| r.get::<String, _>("kind") == "examination").count() as i64;
    let other = rows.len() as i64 - examinations;
    let mut parts_de = Vec::new();
    let mut parts_en = Vec::new();
    if other > 0 {
        parts_de.push(format!("{other} {}", if other == 1 { "Nachweis" } else { "Nachweise" }));
        parts_en.push(format!("{other} {}", if other == 1 { "record" } else { "records" }));
    }
    if examinations > 0 {
        parts_de.push(format!(
            "{examinations} {}",
            if examinations == 1 {
                "Eignungsuntersuchung"
            } else {
                "Eignungsuntersuchungen"
            }
        ));
        parts_en.push(format!(
            "{examinations} medical {}",
            if examinations == 1 { "examination" } else { "examinations" }
        ));
    }
    Ok(vec![ErasureAreaInput {
        key: "respiratory-protection.evidence".into(),
        title: LocalizedText::new("Atemschutz", "Breathing apparatus"),
        data: LocalizedText::new(parts_de.join(", "), parts_en.join(", ")),
        count: rows.len() as i64,
        outcome: ErasureOutcome::Delete,
        keep_until: None,
        reason: None,
        identity: false,
    }])
}

async fn erase(pool: PgPool, person_id: String, _areas: Vec<ErasureArea>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    let ids: Vec<String> = sqlx::query_scalar("select id::text from respiratory_protection.evidence where person_id = $1")
        .bind(&person_id)
        .fetch_all(&pool)
        .await?;
    if !ids.is_empty() {
        sqlx::query("delete from core.history where entity = 'respiratory_protection.evidence' and entity_id = any($1)")
            .bind(&ids)
            .execute(&pool)
            .await?;
    }
    sqlx::query("delete from respiratory_protection.evidence where person_id = $1")
        .bind(&person_id)
        .execute(&pool)
        .await?;
    sqlx::query("delete from respiratory_protection.status where person_id = $1")
        .bind(&person_id)
        .execute(&pool)
        .await?;
    Ok(())
}

async fn anonymize(pool: PgPool, person_ids: Vec<String>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    anonymize_evidence(&pool, &person_ids).await
}

pub fn register_person_data() {
    person_data::register("respiratory-protection")
        .describe(describe_person)
        .erasure(erasure)
        .erase(erase)
        .anonymize(anonymize)
        .finish();
}
