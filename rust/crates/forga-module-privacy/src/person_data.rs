//! Privacy module person describe + erasure (Nest `PrivacyData`).

use forga_core::person_data::{
    self, AnonymizeContext, DescribeContext, ErasureArea, ErasureAreaInput, ErasureContext, ErasureOutcome,
    LocalizedText, PersonDataBlock, PersonDataRecords, PersonDataSection,
};
use sqlx::{PgPool, Row};

const REASONS: &[(&str, &str, &str)] = &[
    ("accuracy-contested", "Richtigkeit bestritten", "Accuracy contested"),
    ("unlawful-processing", "Unrechtmäßige Verarbeitung", "Unlawful processing"),
    ("legal-claims", "Rechtsansprüche", "Legal claims"),
    ("objection-pending", "Widerspruch wird geprüft", "Objection under review"),
    ("retention", "Aufbewahrungsfrist läuft", "Retention period running"),
];

fn reason_label(ctx: &DescribeContext, key: &str) -> String {
    REASONS
        .iter()
        .find(|(k, _, _)| *k == key)
        .map(|(_, de, en)| ctx.t(de, en))
        .unwrap_or_else(|| key.to_string())
}

fn way_label(ctx: &DescribeContext, way: &str) -> String {
    match way {
        "written" => ctx.t("schriftlich", "in writing"),
        "in-person" => ctx.t("persönlich", "in person"),
        "guardians" => ctx.t("durch Erziehungsberechtigte", "by the legal guardians"),
        "my-area" => ctx.t("in Mein Bereich", "in My area"),
        "first-login" => ctx.t("bei der ersten Anmeldung", "at the first sign-in"),
        "email" => ctx.t("per E-Mail", "by e-mail"),
        "request" => ctx.t("auf Ihre Anfrage", "on your request"),
        _ => way.to_string(),
    }
}

fn area_label(ctx: &DescribeContext, area: &str) -> String {
    match area {
        "privacy.access-report" => ctx.t("Auskunft nach Art. 15", "Access report (Art. 15)"),
        _ => area.to_string(),
    }
}

async fn describe_person(pool: PgPool, person_id: String, ctx: DescribeContext) -> Result<Vec<PersonDataSection>, sqlx::Error> {
    let mut sections = Vec::new();

    let consents = sqlx::query(
        r#"select id::text as id, title, definition_version, given_on::text as given_on, given_via,
                  recorded_by, withdrawn_on::text as withdrawn_on, withdrawn_via,
                  superseded_on::text as superseded_on
           from privacy.consent where person_id = $1
           order by given_on asc, created_at asc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if !consents.is_empty() {
        let mut rows = Vec::new();
        let mut ids = Vec::new();
        for c in &consents {
            ids.push(c.get::<String, _>("id"));
            let title: serde_json::Value = c.get("title");
            let title_s = title
                .get(ctx.language.as_str())
                .or_else(|| title.get("de"))
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_string();
            let state = if let Some(w) = c.get::<Option<String>, _>("withdrawn_on") {
                let via = c.get::<Option<String>, _>("withdrawn_via").unwrap_or_else(|| "written".into());
                ctx.t(
                    &format!("widerrufen am {} ({})", ctx.date(Some(&w)), way_label(&ctx, &via)),
                    &format!("withdrawn on {} ({})", ctx.date(Some(&w)), way_label(&ctx, &via)),
                )
            } else if let Some(s) = c.get::<Option<String>, _>("superseded_on") {
                ctx.t(
                    &format!("ersetzt durch eine neue Fassung am {}", ctx.date(Some(&s))),
                    &format!("replaced by a new version on {}", ctx.date(Some(&s))),
                )
            } else {
                ctx.t("erteilt", "given")
            };
            let given_via = c.get::<String, _>("given_via");
            rows.push(vec![
                title_s,
                c.get::<i32, _>("definition_version").to_string(),
                format!("{} ({})", ctx.date(c.get::<Option<String>, _>("given_on").as_deref()), way_label(&ctx, &given_via)),
                ctx.actor(c.get::<Option<String>, _>("recorded_by").as_deref()).await,
                state,
            ]);
        }
        sections.push(PersonDataSection {
            key: "privacy.consents".into(),
            title: ctx.t("Einwilligungen", "Consents"),
            activity: "privacy.data-protection".into(),
            categories: vec![ctx.t("Einwilligungen mit Fassung und Nachweis", "Consents with version and proof")],
            health: false,
            blocks: vec![PersonDataBlock::Table {
                title: None,
                columns: vec![
                    ctx.t("Einwilligung", "Consent"),
                    ctx.t("Fassung", "Version"),
                    ctx.t("Erteilt", "Given"),
                    ctx.t("Erfasst von", "Recorded by"),
                    ctx.t("Stand", "State"),
                ],
                rows,
                summary: vec![],
            }],
            records: vec![PersonDataRecords {
                entity: "privacy.consent".into(),
                ids,
                label: Some(ctx.t("Einwilligung", "Consent")),
            }],
            labels: vec![],
        });
    }

    let restriction = sqlx::query(
        r#"select restricted_at, reason, until::text as until_text from privacy.restriction where person_id = $1"#,
    )
    .bind(&person_id)
    .fetch_optional(&pool)
    .await?;
    let information = sqlx::query(r#"select informed_on::text as informed_on from privacy.information where person_id = $1"#)
        .bind(&person_id)
        .fetch_optional(&pool)
        .await?;
    if restriction.is_some() || information.is_some() {
        let mut rows = Vec::new();
        if let Some(r) = &restriction {
            rows.push((
                ctx.t("Verarbeitung eingeschränkt seit", "Processing restricted since"),
                ctx.date_time_of(r.get("restricted_at")),
            ));
            rows.push((ctx.t("Grund", "Reason"), reason_label(&ctx, &r.get::<String, _>("reason"))));
            rows.push((ctx.t("Geplantes Ende", "Planned end"), ctx.date(r.get::<Option<String>, _>("until_text").as_deref())));
        }
        if let Some(i) = &information {
            rows.push((ctx.t("Information erteilt am", "Informed on"), ctx.date(i.get::<Option<String>, _>("informed_on").as_deref())));
        }
        sections.push(PersonDataSection {
            key: "privacy.person".into(),
            title: ctx.t("Einschränkung und Information", "Restriction and information"),
            activity: "privacy.data-protection".into(),
            categories: vec![ctx.t(
                "Einschränkung der Verarbeitung, Information nach Art. 13/14",
                "Restriction of processing, information under Art. 13/14",
            )],
            health: false,
            blocks: vec![PersonDataBlock::Fields { title: None, rows }],
            records: vec![],
            labels: vec![],
        });
    }

    let accesses = sqlx::query(
        r#"select user_id, area, day, count from privacy.access_log where person_id = $1 order by day asc"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if !accesses.is_empty() {
        let mut rows = Vec::new();
        for a in &accesses {
            rows.push(vec![
                ctx.date(Some(&a.get::<String, _>("day"))),
                ctx.actor(Some(&a.get::<String, _>("user_id"))).await,
                area_label(&ctx, &a.get::<String, _>("area")),
                a.get::<i32, _>("count").to_string(),
            ]);
        }
        sections.push(PersonDataSection {
            key: "privacy.access-log".into(),
            title: ctx.t("Zugriffe auf besonders geschützte Daten", "Access to especially protected data"),
            activity: "privacy.data-protection".into(),
            categories: vec![ctx.t("Leseprotokoll", "Read log")],
            health: false,
            blocks: vec![PersonDataBlock::Table {
                title: Some(ctx.t(
                    "Wer hat wann auf Gesundheitsdaten und andere besonders geschützte Daten zugegriffen",
                    "Who accessed health data and other especially protected data when",
                )),
                columns: vec![
                    ctx.t("Tag", "Day"),
                    ctx.t("Funktion", "Function"),
                    ctx.t("Bereich", "Area"),
                    ctx.t("Zugriffe", "Accesses"),
                ],
                rows,
                summary: vec![],
            }],
            records: vec![],
            labels: vec![],
        });
    }

    Ok(sections)
}

async fn anonymize_requests(pool: &PgPool, person_ids: &[String]) -> Result<(), sqlx::Error> {
    let request_ids: Vec<String> = sqlx::query_scalar("select id::text from privacy.request where person_id = any($1)")
        .bind(person_ids)
        .fetch_all(pool)
        .await?;
    if !request_ids.is_empty() {
        sqlx::query(
            r#"update privacy.request set content = '', identity_note = '', notes = '', activity = '', rectification = null
               where id::text = any($1)"#,
        )
        .bind(&request_ids)
        .execute(pool)
        .await?;
        sqlx::query("delete from core.history where entity = 'privacy.request' and entity_id = any($1)")
            .bind(&request_ids)
            .execute(pool)
            .await?;
    }
    sqlx::query(
        r#"update privacy.document set content = null, deleted_at = now()
           where person_id = any($1) and deleted_at is null"#,
    )
    .bind(person_ids)
    .execute(pool)
    .await?;
    Ok(())
}

async fn erasure(pool: PgPool, person_id: String, ctx: ErasureContext) -> Result<Vec<ErasureAreaInput>, sqlx::Error> {
    let mut areas = Vec::new();
    let requests: i64 = sqlx::query_scalar("select count(*) from privacy.request where person_id = $1")
        .bind(&person_id)
        .fetch_one(&pool)
        .await?;
    let consents: i64 = sqlx::query_scalar("select count(*) from privacy.consent where person_id = $1")
        .bind(&person_id)
        .fetch_one(&pool)
        .await?;
    let reports: i64 = sqlx::query_scalar("select count(*) from privacy.document where person_id = $1 and deleted_at is null")
        .bind(&person_id)
        .fetch_one(&pool)
        .await?;
    if requests > 0 || consents > 0 || reports > 0 {
        let mut parts_de = Vec::new();
        let mut parts_en = Vec::new();
        if requests > 0 {
            parts_de.push(format!("{requests} {}", if requests == 1 { "Anfrage" } else { "Anfragen" }));
            parts_en.push(format!("{requests} {}", if requests == 1 { "request" } else { "requests" }));
        }
        if consents > 0 {
            parts_de.push(format!("{consents} {}", if consents == 1 { "Einwilligung" } else { "Einwilligungen" }));
            parts_en.push(format!("{consents} {}", if consents == 1 { "consent" } else { "consents" }));
        }
        if reports > 0 {
            parts_de.push(format!("{reports} {}", if reports == 1 { "Auskunft" } else { "Auskünfte" }));
            parts_en.push(format!(
                "{reports} access {}",
                if reports == 1 { "report" } else { "reports" }
            ));
        }
        areas.push(ErasureAreaInput {
            key: "privacy.requests".into(),
            title: LocalizedText::new("Datenschutz", "Data protection"),
            data: LocalizedText::new(parts_de.join(", "), parts_en.join(", ")),
            count: requests + consents + reports,
            outcome: ErasureOutcome::Anonymize,
            keep_until: None,
            reason: Some(LocalizedText::new(
                "Art, Daten und Ergebnis bleiben als Nachweis, Texte und Auskünfte werden gelöscht",
                "Kind, dates and outcome stay as proof, texts and access reports are deleted",
            )),
            identity: false,
        });
    }
    let reads = sqlx::query(r#"select id, day from privacy.access_log where person_id = $1 order by day desc"#)
        .bind(&person_id)
        .fetch_all(&pool)
        .await?;
    if !reads.is_empty() {
        let hold = ctx.retain("privacy.access-log", Some(&reads[0].get::<String, _>("day")));
        areas.push(ErasureAreaInput {
            key: "privacy.access-log".into(),
            title: LocalizedText::new("Leseprotokoll", "Read log"),
            data: LocalizedText::new(
                format!("{} Einträge im Leseprotokoll", reads.len()),
                format!("{} read log entries", reads.len()),
            ),
            count: reads.len() as i64,
            outcome: if hold.is_some() { ErasureOutcome::Keep } else { ErasureOutcome::Delete },
            keep_until: hold.as_ref().and_then(|h| h.until.clone()),
            reason: hold.map(|h| h.reason),
            identity: false,
        });
    }
    Ok(areas)
}

async fn erase(pool: PgPool, person_id: String, areas: Vec<ErasureArea>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    let keys: std::collections::HashSet<_> = areas.iter().map(|a| a.key.as_str()).collect();
    if keys.contains("privacy.requests") {
        anonymize_requests(&pool, &[person_id.clone()]).await?;
    }
    if keys.contains("privacy.access-log") {
        sqlx::query("delete from privacy.access_log where person_id = $1")
            .bind(&person_id)
            .execute(&pool)
            .await?;
    }
    Ok(())
}

async fn anonymize(pool: PgPool, person_ids: Vec<String>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    anonymize_requests(&pool, &person_ids).await?;
    sqlx::query("delete from privacy.restriction where person_id = any($1)")
        .bind(&person_ids)
        .execute(&pool)
        .await?;
    sqlx::query("delete from privacy.information where person_id = any($1)")
        .bind(&person_ids)
        .execute(&pool)
        .await?;
    let user_ids: Vec<String> = sqlx::query_scalar(r#"select id::text from core."user" where person_id = any($1)"#)
        .bind(&person_ids)
        .fetch_all(&pool)
        .await?;
    if !user_ids.is_empty() {
        sqlx::query("delete from privacy.notice_acknowledgement where user_id = any($1)")
            .bind(&user_ids)
            .execute(&pool)
            .await?;
    }
    Ok(())
}

pub fn register_person_data() {
    person_data::register("privacy")
        .describe(describe_person)
        .erasure(erasure)
        .erase(erase)
        .anonymize(anonymize)
        .finish();
}
