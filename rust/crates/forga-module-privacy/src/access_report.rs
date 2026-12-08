//! Access-report PDF generation (Nest `AccessReportService.generate` / `renderAccessReport`).
//! Uses `forga_core::documents::render_letter_pdf`; layout is pragmatic, content Nest-shaped.
//! History protocol + origins (Art. 15(1) g) from `core.history`; JSON as PDF file attachment.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use forga_core::crypto::encrypt_bytes;
use forga_core::documents::{Block, LetterOptions, PdfAttachment};
use forga_core::person_data::{
    create_describe_context, describe_person, format_report_day, DescribeContext, Language, PersonDataBlock,
    PersonDataSection,
};
use forga_core::validate::berlin_today;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::notice::{brigade_name, fill_placeholders, privacy_contacts, privacy_texts};

const IMPORT_WINDOW_MS: i64 = 5_000;

/// Generates and stores an encrypted access-report PDF. Returns `true` when status is `ready`.
pub async fn generate(pool: &PgPool, document_id: Uuid, key: [u8; 32]) -> bool {
    match generate_inner(pool, document_id, key).await {
        Ok(ready) => ready,
        Err(error) => {
            tracing::error!(%document_id, ?error, "Access report failed");
            let _ = sqlx::query("update privacy.document set status = 'failed', error = 'privacy.generationFailed' where id = $1")
                .bind(document_id)
                .execute(pool)
                .await;
            false
        }
    }
}

async fn generate_inner(pool: &PgPool, document_id: Uuid, key: [u8; 32]) -> Result<bool, anyhow::Error> {
    let doc = sqlx::query(
        r#"select person_id, language, include_json, request_id, third_party
           from privacy.document where id = $1"#,
    )
    .bind(document_id)
    .fetch_one(pool)
    .await?;
    let language = Language::parse(&doc.get::<String, _>("language"));
    let include_json: bool = doc.get("include_json");
    let request_id: Option<String> = doc.get("request_id");
    let request_date = if let Some(rid) = &request_id {
        sqlx::query_scalar::<_, String>("select received_on::text from privacy.request where id::text = $1")
            .bind(rid)
            .fetch_optional(pool)
            .await?
    } else {
        None
    };

    let third_party: Option<Value> = doc.get("third_party");
    let pdf = if let Some(third) = third_party {
        render_third_party_report(pool, &third, language, request_date.as_deref()).await?
    } else {
        let person_id: String = doc
            .get::<Option<String>, _>("person_id")
            .ok_or_else(|| anyhow::anyhow!("missing person_id"))?;
        render_person_report(pool, &person_id, language, include_json, request_date.as_deref()).await?
    };

    let encrypted = encrypt_bytes(&pdf, &key).ok_or_else(|| anyhow::anyhow!("encrypt failed"))?;
    sqlx::query(
        r#"update privacy.document set content = $2, size = $3, status = 'ready', error = null where id = $1"#,
    )
    .bind(document_id)
    .bind(&encrypted)
    .bind(pdf.len() as i32)
    .execute(pool)
    .await?;
    Ok(true)
}

/// Nest `AccessReportService.renderThirdParty`: sections of the chosen places, letter to the given name/address.
async fn render_third_party_report(
    pool: &PgPool,
    third: &Value,
    language: Language,
    request_date: Option<&str>,
) -> Result<Vec<u8>, anyhow::Error> {
    let name = third
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let address = third.get("address").and_then(Value::as_str).unwrap_or("");
    let refs: Vec<(String, String)> = third
        .get("refs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| {
            Some((
                r.get("source")?.as_str()?.to_string(),
                r.get("id")?.as_str()?.to_string(),
            ))
        })
        .collect();
    let now = Utc::now();
    let ctx = create_describe_context(pool.clone(), language, now, String::new(), name.clone(), vec![]);
    let sections = forga_core::third_party::describe(pool, &refs, &ctx)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let letter = letter_texts(pool, language, &name, request_date.unwrap_or(&berlin_today())).await?;
    let brigade = brigade_name(pool).await.unwrap_or_default();
    let address_lines: Vec<String> = {
        let mut lines: Vec<String> = address
            .split(['\n', '\r'])
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        if lines.is_empty() {
            lines.push(name.clone());
        } else {
            lines.insert(0, name.clone());
        }
        lines
    };
    Ok(render_pdf_with_address(
        language,
        &brigade,
        &name,
        &address_lines,
        &letter,
        &sections,
        &HashMap::new(),
        request_date,
        None,
        None,
    )
    .await)
}

async fn render_person_report(
    pool: &PgPool,
    person_id: &str,
    language: Language,
    include_json: bool,
    request_date: Option<&str>,
) -> Result<Vec<u8>, anyhow::Error> {
    let person = sqlx::query(
        r#"select first_name, last_name, salutation, title, street, postal_code, city,
                  anonymized_at is not null as anonymized
           from masterdata.person where id::text = $1"#,
    )
    .bind(person_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| anyhow::anyhow!("data.unknownPerson"))?;
    if person.get::<bool, _>("anonymized") {
        anyhow::bail!("privacy.personAnonymized");
    }
    let person_name = format!("{} {}", person.get::<String, _>("first_name"), person.get::<String, _>("last_name")).trim().to_string();
    let own_user_ids: Vec<String> = sqlx::query_scalar(r#"select id::text from core."user" where person_id = $1"#)
        .bind(person_id)
        .fetch_all(pool)
        .await?;
    let now = Utc::now();
    let ctx = create_describe_context(pool.clone(), language, now, person_id.to_string(), person_name.clone(), own_user_ids);
    let mut sections = describe_person(pool, person_id, &ctx).await?;
    let (protocol, origins) = history_protocol(&sections, &ctx, pool).await?;
    if let Some(protocol) = protocol {
        sections.push(protocol);
    }
    let letter = letter_texts(pool, language, &person_name, request_date.unwrap_or(&berlin_today())).await?;
    let brigade = brigade_name(pool).await.unwrap_or_default();
    let json_bytes = if include_json {
        Some(serde_json::to_vec_pretty(&sections_json(&sections))?)
    } else {
        None
    };
    let mut address_lines = Vec::new();
    if let Some(s) = person.get::<Option<String>, _>("salutation").filter(|s| !s.is_empty()) {
        address_lines.push(s);
    }
    let name_line = [
        person.get::<Option<String>, _>("title"),
        Some(person.get::<String, _>("first_name")),
        Some(person.get::<String, _>("last_name")),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    if !name_line.is_empty() {
        address_lines.push(name_line);
    }
    if let Some(street) = person.get::<Option<String>, _>("street").filter(|s| !s.is_empty()) {
        address_lines.push(street);
    }
    let city_line = [person.get::<Option<String>, _>("postal_code"), person.get::<Option<String>, _>("city")]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if !city_line.is_empty() {
        address_lines.push(city_line);
    }
    if address_lines.is_empty() {
        address_lines.push(person_name.clone());
    }
    let city = person.get::<Option<String>, _>("city").unwrap_or_default();
    let greeting = salutation(language, &person, &person_name);
    Ok(render_pdf_with_address(
        language,
        &brigade,
        &person_name,
        &address_lines,
        &letter,
        &sections,
        &origins,
        request_date,
        json_bytes,
        Some((city, greeting)),
    )
    .await)
}

/// Nest `AccessReportService.history`: change protocol + origins from `created` history entries.
pub(crate) async fn history_protocol(
    sections: &[PersonDataSection],
    ctx: &DescribeContext,
    pool: &PgPool,
) -> Result<(Option<PersonDataSection>, HashMap<String, Vec<String>>), anyhow::Error> {
    struct Group<'a> {
        entity: String,
        ids: HashSet<String>,
        label: Option<String>,
        section: &'a PersonDataSection,
    }
    let groups: Vec<Group<'_>> = sections
        .iter()
        .flat_map(|section| {
            section.records.iter().filter(|r| !r.ids.is_empty()).map(move |r| Group {
                entity: r.entity.clone(),
                ids: r.ids.iter().cloned().collect(),
                label: r.label.clone(),
                section,
            })
        })
        .collect();
    let mut origins: HashMap<String, Vec<String>> = HashMap::new();
    if groups.is_empty() {
        return Ok((None, origins));
    }

    let mut by_entity: HashMap<String, Vec<String>> = HashMap::new();
    for g in &groups {
        by_entity.entry(g.entity.clone()).or_default().extend(g.ids.iter().cloned());
    }
    let entities: Vec<String> = by_entity.keys().cloned().collect();
    let all_ids: Vec<String> = by_entity.values().flatten().cloned().collect::<HashSet<_>>().into_iter().collect();

    let entries = sqlx::query(
        r#"select entity, entity_id, parent_entity, parent_id, action, user_id, "timestamp"
           from core.history
           where (entity = any($1) and entity_id = any($2))
              or (parent_entity = any($1) and parent_id = any($2))
           order by "timestamp" desc
           limit 5000"#,
    )
    .bind(&entities)
    .bind(&all_ids)
    .fetch_all(pool)
    .await?;

    let imports = sqlx::query(
        r#"select action, user_id, details, "timestamp" from core.audit
           where action = any($1) order by "timestamp" asc limit 2000"#,
    )
    .bind(&["imports.applied", "mp-feuer.run-applied"][..])
    .fetch_all(pool)
    .await?;

    let actions = |a: &str| match a {
        "created" => ctx.t("angelegt", "created"),
        "updated" => ctx.t("geändert", "changed"),
        "deleted" => ctx.t("gelöscht", "deleted"),
        _ => a.to_string(),
    };

    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut sources: HashMap<String, HashSet<String>> = HashMap::new();
    for entry in &entries {
        let entity: String = entry.get("entity");
        let entity_id: String = entry.get("entity_id");
        let parent_entity: Option<String> = entry.get("parent_entity");
        let parent_id: Option<String> = entry.get("parent_id");
        let action: String = entry.get("action");
        let user_id: Option<String> = entry.get("user_id");
        let timestamp: DateTime<Utc> = entry.get("timestamp");

        let direct = groups.iter().find(|g| g.entity == entity && g.ids.contains(&entity_id));
        let parent = if direct.is_some() {
            None
        } else {
            groups.iter().find(|g| {
                parent_entity.as_ref() == Some(&g.entity) && parent_id.as_ref().is_some_and(|id| g.ids.contains(id))
            })
        };
        let Some(group) = direct.or(parent) else {
            continue;
        };
        let label = if direct.is_some() {
            group.label.clone().unwrap_or_else(|| group.section.title.clone())
        } else {
            group
                .section
                .labels
                .iter()
                .find(|(e, _)| e == &entity)
                .map(|(_, l)| l.clone())
                .unwrap_or_else(|| ctx.t("Eintrag", "Entry"))
        };
        let by = ctx.actor(user_id.as_deref()).await;
        rows.push(vec![
            ctx.date_time_of(timestamp),
            group.section.title.clone(),
            format!("{} {}", label, actions(&action)),
            by,
        ]);
        if direct.is_some() && action == "created" {
            let origin = origin_of(entry, &imports, ctx).await;
            sources.entry(group.section.key.clone()).or_default().insert(origin);
        }
    }
    for (key, set) in sources {
        origins.insert(key, set.into_iter().collect());
    }
    if rows.is_empty() {
        return Ok((None, origins));
    }
    let protocol = PersonDataSection {
        key: "core.protocol".into(),
        title: ctx.t("Änderungen an Ihren Daten", "Changes to your data"),
        activity: "core.accounts".into(),
        categories: vec![ctx.t("Protokolle", "Protocols")],
        health: false,
        blocks: vec![PersonDataBlock::Table {
            title: None,
            columns: vec![
                ctx.t("Zeitpunkt", "Time"),
                ctx.t("Bereich", "Area"),
                ctx.t("Änderung", "Change"),
                ctx.t("Durch", "By"),
            ],
            rows,
            summary: vec![],
        }],
        records: vec![],
        labels: vec![],
    };
    Ok((Some(protocol), origins))
}

async fn origin_of(entry: &sqlx::postgres::PgRow, imports: &[sqlx::postgres::PgRow], ctx: &DescribeContext) -> String {
    let user_id: Option<String> = entry.get("user_id");
    let timestamp: DateTime<Utc> = entry.get("timestamp");
    let imported = imports.iter().find(|a| {
        let a_user: Option<String> = a.get("user_id");
        let a_ts: DateTime<Utc> = a.get("timestamp");
        a_user == user_id
            && a_ts >= timestamp - Duration::milliseconds(IMPORT_WINDOW_MS)
            && a_ts - timestamp <= Duration::milliseconds(IMPORT_WINDOW_MS)
    });
    if let Some(imported) = imported {
        let action: String = imported.get("action");
        let details: Value = imported.get("details");
        let from_mp = action == "mp-feuer.run-applied"
            || details
                .get("source")
                .and_then(|s| s.get("module"))
                .and_then(Value::as_str)
                == Some("mp-feuer");
        let day = ctx.date_of(imported.get::<DateTime<Utc>, _>("timestamp"));
        return if from_mp {
            ctx.t(
                &format!("Datenübernahme aus MP-Feuer am {day}"),
                &format!("data transfer from MP-Feuer on {day}"),
            )
        } else {
            ctx.t(
                &format!("Tabellen-Import am {day}"),
                &format!("table import on {day}"),
            )
        };
    }
    let Some(uid) = user_id.filter(|id| !id.is_empty()) else {
        return ctx.t("automatisch (z. B. Infoterminal)", "automatically (e.g. info terminal)");
    };
    if ctx.own_user_ids.contains(&uid) {
        return ctx.t("Ihre Angaben in Mein Bereich", "your own entries in \"My area\"");
    }
    let actor = ctx.actor(Some(&uid)).await;
    let interface = ctx.t("Schnittstelle", "interface");
    if actor.starts_with(&interface) {
        actor
    } else {
        ctx.t("Erfassung durch die Feuerwehr", "entered by the fire brigade")
    }
}

struct LetterTexts {
    template: bool,
    controller: String,
    dpo: String,
    authority: String,
    introduction: String,
    rights: String,
    automated: String,
    third_country: String,
    closing: String,
}

async fn letter_texts(pool: &PgPool, language: Language, name: &str, received_on: &str) -> Result<LetterTexts, anyhow::Error> {
    let contacts = privacy_contacts(pool).await.map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let texts = privacy_texts(pool).await.map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let brigade = brigade_name(pool).await.unwrap_or_default();
    let de = language == Language::De;
    let missing = if de {
        "[in den Einstellungen Datenschutz eintragen]"
    } else {
        "[enter in the data protection settings]"
    };
    let inline = |obj: &Value| -> String {
        let represented = obj.get("representedBy").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(|r| {
            if de {
                format!("vertreten durch {r}")
            } else {
                format!("represented by {r}")
            }
        });
        let parts = [
            obj.get("name").and_then(|v| v.as_str()),
            obj.get("address").and_then(|v| v.as_str()),
            obj.get("email").and_then(|v| v.as_str()),
            obj.get("phone").and_then(|v| v.as_str()),
            obj.get("website").and_then(|v| v.as_str()),
            represented.as_deref(),
        ];
        let joined = parts.into_iter().flatten().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ");
        if joined.is_empty() {
            missing.to_string()
        } else {
            joined
        }
    };
    let filled = |key: &str| -> String {
        let block = texts.get(key).cloned().unwrap_or(json!({}));
        let text = block
            .get("text")
            .and_then(|t| t.get(language.as_str()))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        fill_placeholders(text, &[("brigade", &brigade), ("name", name), ("receivedOn", &format_report_day(received_on, language))])
    };
    let letter_blocks = ["accessReportIntro", "rights", "automatedDecisions", "thirdCountry"];
    let template = letter_blocks.iter().any(|key| {
        texts
            .get(*key)
            .and_then(|b| b.get("reviewedAt"))
            .and_then(|v| v.as_str())
            .is_none()
    });
    Ok(LetterTexts {
        template,
        controller: inline(contacts.get("controller").unwrap_or(&json!({}))),
        dpo: inline(contacts.get("dpo").unwrap_or(&json!({}))),
        authority: inline(contacts.get("authority").unwrap_or(&json!({}))),
        introduction: filled("accessReportIntro"),
        rights: filled("rights"),
        automated: filled("automatedDecisions"),
        third_country: filled("thirdCountry"),
        closing: if de { "Mit freundlichen Grüßen".into() } else { "Kind regards".into() },
    })
}

fn l(language: Language, de: &str, en: &str) -> String {
    match language {
        Language::De => de.to_string(),
        Language::En => en.to_string(),
    }
}

fn salutation(language: Language, person: &sqlx::postgres::PgRow, name: &str) -> String {
    if language == Language::En {
        return format!("Dear {name},");
    }
    let last: String = person.get("last_name");
    let title: Option<String> = person.get("title");
    let title_s = title.filter(|t| !t.is_empty()).map(|t| format!("{t} ")).unwrap_or_default();
    let sal: String = person.get::<Option<String>, _>("salutation").unwrap_or_default();
    if sal.to_lowercase().starts_with("herr") {
        format!("Sehr geehrter Herr {title_s}{last},")
    } else if sal.to_lowercase().starts_with("frau") {
        format!("Sehr geehrte Frau {title_s}{last},")
    } else {
        format!("Guten Tag {name},")
    }
}

fn block_to_letter(block: &PersonDataBlock) -> Vec<Block> {
    let mut out = Vec::new();
    match block {
        PersonDataBlock::Fields { title, rows } => {
            if let Some(t) = title {
                out.push(Block::BoldParagraph(t.clone()));
            }
            out.push(Block::KeyValue(rows.clone()));
        }
        PersonDataBlock::Table { title, columns, rows, summary } => {
            if let Some(t) = title {
                out.push(Block::BoldParagraph(t.clone()));
            }
            out.push(Block::Table {
                headers: columns.clone(),
                rows: rows.clone(),
            });
            for line in summary {
                out.push(Block::Small(line.clone()));
            }
        }
        PersonDataBlock::Text { title, text } => {
            if let Some(t) = title {
                out.push(Block::BoldParagraph(t.clone()));
            }
            out.push(Block::Paragraph(text.clone()));
        }
    }
    out
}

fn sections_json(sections: &[PersonDataSection]) -> Value {
    Value::Array(
        sections
            .iter()
            .map(|s| {
                json!({
                    "key": s.key,
                    "title": s.title,
                    "activity": s.activity,
                    "categories": s.categories,
                    "health": s.health,
                    "blocks": s.blocks.iter().map(|b| match b {
                        PersonDataBlock::Fields { title, rows } => json!({
                            "kind": "fields", "title": title,
                            "rows": rows.iter().map(|(l,v)| json!({"label": l, "value": v})).collect::<Vec<_>>(),
                        }),
                        PersonDataBlock::Table { title, columns, rows, summary } => json!({
                            "kind": "table", "title": title, "columns": columns, "rows": rows, "summary": summary,
                        }),
                        PersonDataBlock::Text { title, text } => json!({ "kind": "text", "title": title, "text": text }),
                    }).collect::<Vec<_>>(),
                })
            })
            .collect(),
    )
}

#[allow(clippy::too_many_arguments)]
async fn render_pdf_with_address(
    language: Language,
    brigade: &str,
    person_name: &str,
    address_lines: &[String],
    letter: &LetterTexts,
    sections: &[PersonDataSection],
    origins: &HashMap<String, Vec<String>>,
    request_date: Option<&str>,
    json: Option<Vec<u8>>,
    place_and_greeting: Option<(String, String)>,
) -> Vec<u8> {
    let today = format_report_day(&berlin_today(), language);
    let (city, greeting) = place_and_greeting.unwrap_or_else(|| {
        (
            String::new(),
            if language == Language::En {
                format!("Dear {person_name},")
            } else {
                format!("Sehr geehrte(r) {person_name},")
            },
        )
    });

    let categories: Vec<String> = sections
        .iter()
        .flat_map(|s| {
            s.categories.iter().map(|c| {
                if s.health {
                    format!("{c} ({})", l(language, "Gesundheitsdaten", "health data"))
                } else {
                    c.clone()
                }
            })
        })
        .collect();
    let unique = |values: Vec<String>| {
        let mut seen = std::collections::HashSet::new();
        values.into_iter().filter(|v| !v.is_empty() && seen.insert(v.clone())).collect::<Vec<_>>()
    };
    let categories = unique(categories);
    let all_origins: Vec<String> = unique(origins.values().flatten().cloned().collect());
    let none = l(language, "keine", "none");
    let join = |values: &[String]| if values.is_empty() { none.clone() } else { values.join("; ") };

    let information = vec![
        (l(language, "Verantwortlicher", "Controller"), letter.controller.clone()),
        (l(language, "Datenschutzbeauftragter", "Data protection officer"), letter.dpo.clone()),
        (
            l(language, "Zwecke (a)", "Purposes (a)"),
            if sections.is_empty() {
                none.clone()
            } else {
                l(language, "Je Bereich auf den folgenden Seiten.", "Per area on the following pages.")
            },
        ),
        (l(language, "Kategorien (b)", "Categories (b)"), join(&categories)),
        (l(language, "Empfänger (c)", "Recipients (c)"), none.clone()),
        (
            l(language, "Speicherdauer (d)", "Storage period (d)"),
            l(
                language,
                "je Bereich nach dem Aufbewahrungsplan; Angaben auf den folgenden Seiten",
                "per area according to the retention plan; see the following pages",
            ),
        ),
        (l(language, "Ihre Rechte (e)", "Your rights (e)"), letter.rights.clone()),
        (l(language, "Beschwerderecht (f)", "Right to lodge a complaint (f)"), letter.authority.clone()),
        (l(language, "Herkunft (g)", "Source (g)"), join(&all_origins)),
        (l(language, "Automatisierte Entscheidung (h)", "Automated decision-making (h)"), letter.automated.clone()),
        (l(language, "Drittländer (Abs. 2)", "Third countries (para. 2)"), letter.third_country.clone()),
    ];

    let mut blocks = vec![
        Block::Lines(address_lines.to_vec()),
        Block::Right(
            [city.as_str(), today.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", "),
        ),
        Block::BoldParagraph(l(
            language,
            "Auskunft über Ihre personenbezogenen Daten (Art. 15 DSGVO)",
            "Access to your personal data (Art. 15 GDPR)",
        )),
    ];
    if let Some(rd) = request_date {
        blocks.push(Block::Paragraph(format!(
            "{} {}",
            l(language, "Ihre Anfrage vom", "Your request of"),
            format_report_day(rd, language)
        )));
    }
    blocks.push(Block::Paragraph(greeting));
    blocks.push(Block::Paragraph(letter.introduction.clone()));
    if letter.template {
        blocks.push(Block::Warning(l(
            language,
            "Vorlage: Die Textbausteine dieses Schreibens sind noch nicht vom Datenschutzbeauftragten geprüft.",
            "Template: the text blocks of this letter have not yet been checked by the data protection officer.",
        )));
    }
    blocks.push(Block::Heading(l(language, "Angaben nach Art. 15 Abs. 1 DSGVO", "Information under Art. 15(1) GDPR")));
    blocks.push(Block::KeyValue(information));
    blocks.push(Block::Paragraph(letter.closing.clone()));
    blocks.push(Block::Paragraph(brigade.to_string()));

    if sections.is_empty() {
        blocks.push(Block::Heading(l(language, "Zu Ihrer Person sind keine Daten gespeichert.", "No data is stored about you.")));
    } else {
        for (index, section) in sections.iter().enumerate() {
            let title = if section.health {
                format!(
                    "{} {}  ·  {}",
                    index + 1,
                    section.title,
                    l(language, "Gesundheitsdaten", "Health data")
                )
            } else {
                format!("{} {}", index + 1, section.title)
            };
            blocks.push(Block::Title(title));
            if section.health {
                blocks.push(Block::Warning(l(
                    language,
                    "Dieser Bereich enthält Gesundheitsdaten (Art. 9 DSGVO).",
                    "This area contains health data (Art. 9 GDPR).",
                )));
            }
            if let Some(srcs) = origins.get(&section.key) {
                if !srcs.is_empty() {
                    blocks.push(Block::Small(format!(
                        "{}: {}",
                        l(language, "Herkunft", "Source"),
                        srcs.join(", ")
                    )));
                }
            }
            for block in &section.blocks {
                blocks.extend(block_to_letter(block));
            }
        }
    }
    blocks.push(Block::Small(l(
        language,
        "Andere Personen sind nicht genannt (Art. 15 Abs. 4 DSGVO).",
        "Other persons are not named (Art. 15(4) GDPR).",
    )));
    let mut attachments = Vec::new();
    if let Some(json) = json {
        blocks.push(Block::Small(l(
            language,
            "Anhang: maschinenlesbare Fassung (JSON) als Datei in diesem PDF beigefügt.",
            "Attachment: machine-readable version (JSON) embedded as file in this PDF.",
        )));
        let file_name = if language == Language::En {
            "access-report.json"
        } else {
            "auskunft.json"
        };
        attachments.push(PdfAttachment {
            file_name: file_name.into(),
            description: l(
                language,
                "Anhang: maschinenlesbare Fassung (JSON) als Datei in diesem PDF beigefügt.",
                "Attachment: machine-readable version (JSON) embedded as file in this PDF.",
            ),
            mime: "application/json".into(),
            bytes: json,
        });
    } else {
        blocks.push(Block::Small(l(
            language,
            "Anhang: maschinenlesbare Fassung nicht beigefügt.",
            "Attachment: machine-readable version not included.",
        )));
    }
    let title = format!(
        "{} · {} · {} {}",
        l(language, "Auskunft nach Art. 15 DSGVO", "Access report under Art. 15 GDPR"),
        person_name,
        l(language, "Stand", "as of"),
        today
    );
    forga_core::documents::render_letter_pdf(&LetterOptions {
        title,
        brigade: brigade.to_string(),
        language: language.as_str().to_string(),
        date_label: today,
        blocks,
        attachments,
    })
}

