//! Privacy notice versions (Nest `PrivacyNoticeService` / `PrivacyNoticeController`): compose from brigade,
//! `privacy.contacts` and `privacy.texts`, publish on change, public read, PDF, session state, first-login text and
//! acknowledgement.
//!
//! Nest republishes on settings change (`brigade` / `privacy.contacts` / `privacy.texts`) via
//! [`register_settings_hooks`]; a failed publish still leaves the next notice read as fallback.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, Utc};
use forga_core::auth::AuthState;
use forga_core::documents::{self, Block, LetterOptions};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_user};
use forga_core::history::{self, HistoryActor, HistoryEntry};
use forga_core::settings_change;
use forga_core::validate::parse_body;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sqlx::{PgPool, Row};

use crate::write::{audit, iso, setting_value};

const NOTICE_SOURCES: &[&str] = &["brigade", "privacy.contacts", "privacy.texts"];

/// Nest `settings.onChange(NOTICE_SOURCES, …)`.
pub(crate) fn register_settings_hooks() {
    settings_change::on_change(NOTICE_SOURCES, |pool, _section| async move {
        if let Err(error) = publish_on_change(&pool, &HistoryActor::system()).await {
            tracing::error!(?error, "Publishing the privacy notice failed");
        }
    });
}

const TEXTS_SECTION: &str = "privacy.texts";
const CONTACTS_SECTION: &str = "privacy.contacts";
const NOTICE_BLOCKS: &[&str] = &[
    "noticeIntro",
    "noticeProcessing",
    "rights",
    "automatedDecisions",
    "thirdCountry",
];
/// Nest `PRIVACY_TEXT_KEYS` — also used by the onboarding “texts reviewed” checklist.
pub(crate) const TEXT_KEYS: &[&str] = &[
    "noticeIntro",
    "noticeProcessing",
    "rights",
    "automatedDecisions",
    "thirdCountry",
    "firstLogin",
    "accessReportIntro",
    "replyAccess",
    "replyRectification",
    "replyErasure",
    "replyRestriction",
    "replyObjection",
    "replyConsentWithdrawal",
    "replyRejection",
    "replyExtension",
];
const DEFAULT_AUTHORITY: &str =
    "Der Landesbeauftragte für den Datenschutz und die Informationsfreiheit Baden-Württemberg";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/privacy/notice", get(notice))
        .route("/api/privacy/notice.pdf", get(notice_pdf))
        .route("/api/privacy/notice/state", get(state))
        .route("/api/privacy/notice/first-login", get(first_login))
        .route("/api/privacy/notice/acknowledge", post(acknowledge))
        .with_state(auth)
}

fn template(key: &str) -> Value {
    let (de, en) = match key {
        "noticeIntro" => (
            "[Vorlage] Die {brigade} verwaltet mit der Anwendung f.orga die Daten ihrer Mitglieder: Personalakte, Einsätze, Dienste, Ausbildung, Atemschutz, Entschädigung und Ausrüstung. Dieser Hinweis informiert nach Art. 13 und Art. 14 DSGVO (Informationspflicht), wer verantwortlich ist, welche Daten wofür verarbeitet werden, wie lange sie gespeichert bleiben und welche Rechte Sie haben.",
            "[Template] The {brigade} manages the data of its members with the application f.orga: personnel file, incidents, duty sessions, training, breathing protection, compensation and equipment. Following Art. 13 and Art. 14 GDPR (information to be provided), this notice says who is responsible, which data are processed for which purpose, how long they are kept and which rights you have.",
        ),
        "noticeProcessing" => (
            "[Vorlage]\n- Personalverwaltung der Feuerwehr: Stammdaten, Kontakt, Mitgliedschaft, Laufbahn, Qualifikationen\n- Einsatzdokumentation: Einsatzzeiten, Funktion, Fahrzeug, Atemschutz\n- Dienstbetrieb und Ausbildung: Anwesenheit, Entschuldigungen\n- Atemschutzüberwachung: Nachweise und Eignungsuntersuchungen (Gesundheitsdaten)\n- Entschädigung: Posten, Auszahlungen, Bankverbindung\n- Benutzerkonten und Protokolle: Anmeldungen, Änderungen\n\nRechtsgrundlagen: [von der Gemeinde einzutragen]\nEmpfänger: [z. B. Gemeindeverwaltung bzw. Kämmerei für die Entschädigung]\nSpeicherdauer: nach dem Aufbewahrungsplan der Feuerwehr [Fristen einzutragen]",
            "[Template]\n- Personnel administration of the fire brigade: master data, contact, membership, career, qualifications\n- Incident documentation: times, function, vehicle, breathing protection\n- Duty sessions and training: attendance, excuses\n- Breathing protection: records and medical examinations (health data)\n- Compensation: items, payouts, bank account\n- User accounts and logs: sign-ins, changes\n\nLegal bases: [to be entered by the municipality]\nRecipients: [e.g. municipal administration or treasury for the compensation]\nStorage period: according to the retention plan of the fire brigade [periods to be entered]",
        ),
        "rights" => (
            "[Vorlage] Sie haben das Recht auf Auskunft (Art. 15 DSGVO), Berichtigung (Art. 16), Löschung (Art. 17), Einschränkung der Verarbeitung (Art. 18) und Widerspruch (Art. 21) sowie auf Widerruf einer Einwilligung (Art. 7 Abs. 3). Mitglieder mit Benutzerkonto stellen Anfragen in f.orga unter „Mein Bereich“, alle anderen beim Kommandanten oder beim Datenschutzbeauftragten.",
            "[Template] You have the right of access (Art. 15 GDPR), to rectification (Art. 16), to erasure (Art. 17), to restriction of processing (Art. 18) and to object (Art. 21), and to withdraw a consent (Art. 7(3)). Members with a user account make requests in f.orga under “My area”, everybody else with the commander or the data protection officer.",
        ),
        "automatedDecisions" => (
            "[Vorlage] Eine automatisierte Entscheidung im Einzelfall einschließlich Profiling (Art. 22 DSGVO) findet nicht statt. Ampeln, Fristen und Vorschläge in f.orga (z. B. zur Beförderung) sind Entscheidungshilfen; es entscheiden die zuständigen Personen.",
            "[Template] There is no automated individual decision-making, including profiling (Art. 22 GDPR). Traffic lights, deadlines and suggestions in f.orga (e.g. for promotions) support decisions; the responsible persons decide.",
        ),
        "thirdCountry" => (
            "[Vorlage] Die Daten werden nicht in ein Drittland oder an eine internationale Organisation übermittelt.",
            "[Template] The data are not transferred to a third country or to an international organisation.",
        ),
        "firstLogin" => (
            "[Vorlage] f.orga speichert Daten der Mitglieder der {brigade}, darunter Ihre eigenen. Wofür, wie lange und welche Rechte Sie haben, steht im Datenschutzhinweis.\n\n- Nutzen Sie die Daten nur für Ihre Aufgabe in der Feuerwehr.\n- Geben Sie Listen und Ausdrucke nicht weiter und vernichten Sie sie nach Gebrauch.\n- Tragen Sie in Bemerkungen keine Gesundheitsangaben ein.",
            "[Template] f.orga stores data of the members of the {brigade}, including your own. What for, how long and which rights you have is explained in the privacy notice.\n\n- Use the data only for your task in the fire brigade.\n- Do not pass on lists and printouts and destroy them after use.\n- Do not enter health details in notes.",
        ),
        "accessReportIntro" => (
            "[Vorlage] Sie haben am {receivedOn} Auskunft über die zu Ihrer Person gespeicherten Daten verlangt. Auf den folgenden Seiten finden Sie alle Daten, die die {brigade} in f.orga zu Ihnen speichert, und die Angaben nach Art. 15 Abs. 1 DSGVO.",
            "[Template] On {receivedOn} you requested access to the personal data stored about you. The following pages list all data the {brigade} stores about you in f.orga and the information under Art. 15(1) GDPR.",
        ),
        "replyAccess" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nSie haben am {receivedOn} Auskunft nach Art. 15 DSGVO verlangt. Die Auskunft liegt diesem Schreiben bei bzw. steht für Sie in f.orga unter „Mein Bereich“ bereit.\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nOn {receivedOn} you requested access under Art. 15 GDPR. The information is enclosed with this letter or available for you in f.orga under “My area”.\n\nKind regards",
        ),
        "replyRectification" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nSie haben am {receivedOn} die Berichtigung Ihrer Daten verlangt (Art. 16 DSGVO). Wir haben die Angaben berichtigt [bzw.: Begründung, warum nicht]. Empfänger, denen die Daten offengelegt wurden, haben wir unterrichtet (Art. 19 DSGVO).\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nOn {receivedOn} you requested the rectification of your data (Art. 16 GDPR). We have rectified the data [or: reason why not]. We have informed recipients to whom the data were disclosed (Art. 19 GDPR).\n\nKind regards",
        ),
        "replyErasure" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nSie haben am {receivedOn} die Löschung Ihrer Daten verlangt (Art. 17 DSGVO). [Ergebnis der Prüfung: gelöschte Daten; Daten, die aufzubewahren sind, mit Grund und Frist.]\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nOn {receivedOn} you requested the erasure of your data (Art. 17 GDPR). [Result of the review: erased data; data that have to be kept, with reason and period.]\n\nKind regards",
        ),
        "replyRestriction" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nSie haben am {receivedOn} die Einschränkung der Verarbeitung Ihrer Daten verlangt (Art. 18 DSGVO). Die Verarbeitung ist eingeschränkt [bis …]. Wir unterrichten Sie, bevor die Einschränkung aufgehoben wird.\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nOn {receivedOn} you requested the restriction of processing of your data (Art. 18 GDPR). The processing is restricted [until …]. We will inform you before the restriction is lifted.\n\nKind regards",
        ),
        "replyObjection" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nSie haben am {receivedOn} Widerspruch gegen die Verarbeitung Ihrer Daten eingelegt (Art. 21 DSGVO), Bezug: {activity}. [Ergebnis der Abwägung mit Begründung.]\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nOn {receivedOn} you objected to the processing of your data (Art. 21 GDPR), regarding: {activity}. [Result of the assessment with reasons.]\n\nKind regards",
        ),
        "replyConsentWithdrawal" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nSie haben am {receivedOn} Ihre Einwilligung widerrufen (Art. 7 Abs. 3 DSGVO). Die Einwilligung gilt ab diesem Tag nicht mehr.\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nOn {receivedOn} you withdrew your consent (Art. 7(3) GDPR). The consent no longer applies from that day.\n\nKind regards",
        ),
        "replyRejection" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nIhre Anfrage vom {receivedOn} ({kind}) können wir nicht erfüllen. Begründung: {reason}\n\nSie können sich bei der Aufsichtsbehörde beschweren: {authority}.\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nWe cannot comply with your request of {receivedOn} ({kind}). Reason: {reason}\n\nYou can lodge a complaint with the supervisory authority: {authority}.\n\nKind regards",
        ),
        "replyExtension" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nIhre Anfrage vom {receivedOn} ({kind}) beantworten wir bis zum {extendedUntil}. Die Frist verlängert sich nach Art. 12 Abs. 3 DSGVO. Grund: {reason}\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nWe will answer your request of {receivedOn} ({kind}) by {extendedUntil}. The period is extended under Art. 12(3) GDPR. Reason: {reason}\n\nKind regards",
        ),
        _ => ("", ""),
    };
    json!({ "de": de, "en": en })
}

fn normalize_block(raw: Option<&Value>, key: &str) -> Value {
    let mut map: Map<String, Value> = raw.and_then(Value::as_object).cloned().unwrap_or_default();
    if !map.contains_key("text") {
        map.insert("text".into(), template(key));
    } else if let Some(text) = map.get_mut("text").and_then(Value::as_object_mut) {
        text.entry("de".to_string()).or_insert_with(|| template(key)["de"].clone());
        text.entry("en".to_string()).or_insert_with(|| template(key)["en"].clone());
    }
    map.entry("version").or_insert(json!(1));
    for field in ["changedAt", "changedBy", "reviewedAt", "reviewedBy"] {
        map.entry(field.to_string()).or_insert(Value::Null);
    }
    Value::Object(map)
}

/// Nest `PrivacyTexts.parse` with templates for missing blocks.
pub(crate) async fn privacy_texts(pool: &PgPool) -> ApiResult<Value> {
    let stored = setting_value(pool, TEXTS_SECTION).await?;
    let mut out = Map::new();
    for key in TEXT_KEYS {
        out.insert((*key).into(), normalize_block(stored.get(*key), key));
    }
    Ok(Value::Object(out))
}

pub(crate) fn is_text_key(key: &str) -> bool {
    TEXT_KEYS.contains(&key)
}

fn contact_person(raw: Option<&Value>, defaults: Value) -> Value {
    let mut map: Map<String, Value> = raw.and_then(Value::as_object).cloned().unwrap_or_default();
    if let Some(Value::Object(defs)) = Some(defaults).filter(|v| v.is_object()) {
        for (k, v) in defs {
            map.entry(k).or_insert(v);
        }
    }
    for (k, max) in [("name", 500usize), ("address", 2000), ("representedBy", 500), ("email", 500), ("phone", 500), ("website", 500)] {
        if let Some(Value::String(s)) = map.get(k) {
            let trimmed: String = s.trim().chars().take(max).collect();
            map.insert(k.into(), json!(trimmed));
        } else if !map.contains_key(k) {
            map.insert(k.into(), json!(""));
        }
    }
    Value::Object(map)
}

pub(crate) async fn privacy_contacts(pool: &PgPool) -> ApiResult<Value> {
    let stored = setting_value(pool, CONTACTS_SECTION).await?;
    Ok(json!({
        "controller": contact_person(stored.get("controller"), json!({
            "name": "", "address": "", "representedBy": ""
        })),
        "dpo": contact_person(stored.get("dpo"), json!({
            "name": "", "address": "", "email": "", "phone": ""
        })),
        "authority": contact_person(stored.get("authority"), json!({
            "name": DEFAULT_AUTHORITY, "address": "", "website": ""
        })),
    }))
}

pub(crate) async fn brigade_name(pool: &PgPool) -> ApiResult<String> {
    let brigade = setting_value(pool, "brigade").await?;
    Ok(brigade
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string())
}

pub(crate) fn fill_placeholders(text: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        rest = &rest[start + 1..];
        if let Some(end) = rest.find('}') {
            let key = &rest[..end];
            if let Some((_, value)) = values.iter().find(|(k, _)| *k == key) {
                out.push_str(value);
            } else {
                out.push('{');
                out.push_str(key);
                out.push('}');
            }
            rest = &rest[end + 1..];
        } else {
            out.push('{');
            break;
        }
    }
    out.push_str(rest);
    out
}

fn lines(parts: &[Option<String>]) -> String {
    parts
        .iter()
        .flatten()
        .filter(|p| !p.trim().is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

fn both(make: impl Fn(&str) -> String) -> Value {
    json!({ "de": make("de"), "en": make("en") })
}

fn block_text(texts: &Value, key: &str, language: &str) -> String {
    texts
        .get(key)
        .and_then(|b| b.get("text"))
        .and_then(|t| t.get(language))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn compose_notice(brigade: &str, contacts: &Value, texts: &Value) -> (Value, bool) {
    let controller = contacts.get("controller").cloned().unwrap_or(json!({}));
    let dpo = contacts.get("dpo").cloned().unwrap_or(json!({}));
    let authority = contacts.get("authority").cloned().unwrap_or(json!({}));
    let missing = |language: &str| {
        if language == "en" {
            "[to be entered in the settings “Data protection → Contacts”]".to_string()
        } else {
            "[in den Einstellungen „Datenschutz → Kontakte“ eintragen]".to_string()
        }
    };
    let fill = |key: &str, language: &str| {
        fill_placeholders(&block_text(texts, key, language), &[("brigade", brigade)])
    };
    let controller_text = |language: &str| {
        let name = controller.get("name").and_then(Value::as_str).unwrap_or("");
        let address = controller.get("address").and_then(Value::as_str).unwrap_or("");
        let represented = controller
            .get("representedBy")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if language == "en" {
                    format!("represented by {s}")
                } else {
                    format!("vertreten durch {s}")
                }
            });
        let for_brigade = if brigade.is_empty() {
            None
        } else if language == "en" {
            Some(format!("for the {brigade}"))
        } else {
            Some(format!("für die {brigade}"))
        };
        let head = lines(&[
            Some(if name.is_empty() {
                missing(language)
            } else {
                name.to_string()
            }),
            Some(address.to_string()),
            represented,
            for_brigade,
            Some(String::new()),
        ]);
        let dpo_name = dpo.get("name").and_then(Value::as_str).unwrap_or("");
        let dpo_label = if language == "en" {
            "Data protection officer"
        } else {
            "Datenschutzbeauftragter"
        };
        let email = dpo
            .get("email")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if language == "en" {
                    format!("E-mail: {s}")
                } else {
                    format!("E-Mail: {s}")
                }
            });
        let phone = dpo
            .get("phone")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if language == "en" {
                    format!("Phone: {s}")
                } else {
                    format!("Telefon: {s}")
                }
            });
        let tail = lines(&[
            Some(format!(
                "{dpo_label}: {}",
                if dpo_name.is_empty() {
                    missing(language)
                } else {
                    dpo_name.to_string()
                }
            )),
            Some(dpo.get("address").and_then(Value::as_str).unwrap_or("").to_string()),
            email,
            phone,
        ]);
        format!("{head}\n\n{tail}")
    };
    let complaint = |language: &str| {
        let intro = if language == "en" {
            "Right to lodge a complaint with a supervisory authority (Art. 77 GDPR):"
        } else {
            "Beschwerderecht bei einer Aufsichtsbehörde (Art. 77 DSGVO):"
        };
        lines(&[
            Some(intro.to_string()),
            Some(authority.get("name").and_then(Value::as_str).unwrap_or("").to_string()),
            Some(authority.get("address").and_then(Value::as_str).unwrap_or("").to_string()),
            Some(authority.get("website").and_then(Value::as_str).unwrap_or("").to_string()),
        ])
    };
    let sections = json!([
        { "key": "noticeIntro", "title": { "de": "Worum es geht", "en": "About this notice" }, "text": both(|l| fill("noticeIntro", l)) },
        { "key": "controller", "title": { "de": "Verantwortlicher und Datenschutzbeauftragter", "en": "Controller and data protection officer" }, "text": both(controller_text) },
        { "key": "noticeProcessing", "title": { "de": "Welche Daten wir wofür verarbeiten", "en": "Which data we process for which purpose" }, "text": both(|l| fill("noticeProcessing", l)) },
        { "key": "rights", "title": { "de": "Ihre Rechte", "en": "Your rights" }, "text": both(|l| fill("rights", l)) },
        { "key": "complaint", "title": { "de": "Beschwerde", "en": "Complaint" }, "text": both(complaint) },
        { "key": "automatedDecisions", "title": { "de": "Automatisierte Entscheidungen", "en": "Automated decisions" }, "text": both(|l| fill("automatedDecisions", l)) },
        { "key": "thirdCountry", "title": { "de": "Übermittlung in Drittländer", "en": "Transfer to third countries" }, "text": both(|l| fill("thirdCountry", l)) },
    ]);
    let template = NOTICE_BLOCKS.iter().any(|key| {
        texts
            .get(*key)
            .and_then(|b| b.get("reviewedAt"))
            .map(|v| v.is_null())
            .unwrap_or(true)
    });
    (sections, template)
}

async fn latest(pool: &PgPool) -> ApiResult<Option<sqlx::postgres::PgRow>> {
    Ok(sqlx::query(
        "select version, published_at, sections, template from privacy.notice order by version desc limit 1",
    )
    .fetch_optional(pool)
    .await?)
}

async fn versions_list(pool: &PgPool) -> ApiResult<Vec<Value>> {
    let rows = sqlx::query(
        "select version, published_at from privacy.notice order by version desc",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            json!({
                "version": r.get::<i32, _>("version"),
                "publishedAt": iso(r.get::<DateTime<Utc>, _>("published_at")),
            })
        })
        .collect())
}

/// Publishes a new version when the composed notice differs from the latest one (Nest `publishIfChanged`).
pub(crate) async fn publish_if_changed(pool: &PgPool, actor: &HistoryActor) -> ApiResult<sqlx::postgres::PgRow> {
    publish_notice(pool, actor, false).await
}

/// The change of a source setting (brigade, contacts, texts) publishes a version. Nest compares the composed sections
/// with the stored ones as JSON text, where the key order of the database never equals that of the composition, so
/// every change publishes (`force`); reading the notice only publishes when nothing is stored yet.
pub(crate) async fn publish_on_change(pool: &PgPool, actor: &HistoryActor) -> ApiResult<sqlx::postgres::PgRow> {
    publish_notice(pool, actor, true).await
}

async fn publish_notice(pool: &PgPool, actor: &HistoryActor, force: bool) -> ApiResult<sqlx::postgres::PgRow> {
    let brigade = brigade_name(pool).await?;
    let contacts = privacy_contacts(pool).await?;
    let texts = privacy_texts(pool).await?;
    let (sections, template) = compose_notice(&brigade, &contacts, &texts);
    for _ in 0..3 {
        let latest = latest(pool).await?;
        if let Some(row) = &latest {
            let same_template = row.get::<bool, _>("template") == template;
            let same_sections = row.get::<Value, _>("sections") == sections;
            if same_template && same_sections && !force {
                return Ok(sqlx::query(
                    "select version, published_at, sections, template from privacy.notice where version = $1",
                )
                .bind(row.get::<i32, _>("version"))
                .fetch_one(pool)
                .await?);
            }
        }
        let version = latest
            .as_ref()
            .map(|r| r.get::<i32, _>("version") + 1)
            .unwrap_or(1);
        let mut tx = pool.begin().await?;
        let inserted = sqlx::query(
            r#"insert into privacy.notice (version, published_at, sections, template)
               values ($1, now(), $2, $3)
               on conflict (version) do nothing
               returning version, published_at, sections, template"#,
        )
        .bind(version)
        .bind(&sections)
        .bind(template)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = inserted {
            let fields = history::fields_from_row(
                json!({
                    "version": version,
                    "published_at": iso(row.get::<DateTime<Utc>, _>("published_at")),
                    "sections": sections.clone(),
                    "template": template,
                }),
                &[],
                &[],
            );
            history::record_history(
                &mut tx,
                actor,
                HistoryEntry {
                    entity: "privacy.notice",
                    entity_id: version.to_string(),
                    parent: None,
                    action: history::CREATED,
                    changes: history::created_changes(&fields),
                },
            )
            .await?;
            tx.commit().await?;
            audit(
                pool,
                actor.user_id.as_deref(),
                actor.impersonator_id.as_deref(),
                "privacy.notice-published",
                json!({ "version": version, "template": template }),
            )
            .await?;
            return Ok(row);
        }
        tx.rollback().await?;
    }
    latest(pool)
        .await?
        .ok_or_else(|| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))
}

async fn current(pool: &PgPool) -> ApiResult<sqlx::postgres::PgRow> {
    if let Some(row) = latest(pool).await? {
        Ok(row)
    } else {
        publish_if_changed(pool, &HistoryActor::system()).await
    }
}

async fn to_dto(pool: &PgPool, row: &sqlx::postgres::PgRow) -> ApiResult<Value> {
    Ok(json!({
        "version": row.get::<i32, _>("version"),
        "publishedAt": iso(row.get::<DateTime<Utc>, _>("published_at")),
        "brigadeName": brigade_name(pool).await?,
        "template": row.get::<bool, _>("template"),
        "sections": row.get::<Value, _>("sections"),
        "versions": versions_list(pool).await?,
    }))
}

async fn find(pool: &PgPool, version: Option<&str>) -> ApiResult<sqlx::postgres::PgRow> {
    match version {
        None => current(pool).await,
        Some(v) if v.chars().all(|c| c.is_ascii_digit()) && !v.is_empty() && v.len() <= 6 => {
            let n: i32 = v.parse().unwrap_or(-1);
            sqlx::query(
                "select version, published_at, sections, template from privacy.notice where version = $1",
            )
            .bind(n)
            .fetch_optional(pool)
            .await?
            .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "privacy.noticeUnknown"))
        }
        _ => Err(ForgaError::new(StatusCode::NOT_FOUND, "privacy.noticeUnknown")),
    }
}

#[derive(Deserialize)]
struct NoticeQuery {
    version: Option<String>,
    language: Option<String>,
}

async fn notice(State(auth): State<AuthState>, Query(q): Query<NoticeQuery>) -> ApiResult<Json<Value>> {
    // Fallback publish when a settings write did not notify (or Nest wrote while Rust was idle).
    let _ = publish_if_changed(&auth.db.pool, &HistoryActor::system()).await?;
    let row = find(&auth.db.pool, q.version.as_deref()).await?;
    Ok(Json(to_dto(&auth.db.pool, &row).await?))
}

fn format_day_notice(date: &str, language: &str) -> String {
    let day = &date[..date.len().min(10)];
    let parts: Vec<&str> = day.split('-').collect();
    if parts.len() == 3 && language == "de" {
        format!("{}.{}.{}", parts[2], parts[1], parts[0])
    } else {
        day.to_string()
    }
}

fn notice_text_blocks(text: &str) -> Vec<Block> {
    let mut out = Vec::new();
    for paragraph in text.split("\n\n") {
        let rows: Vec<&str> = paragraph.lines().collect();
        let non_empty: Vec<&str> = rows.iter().copied().filter(|r| !r.trim().is_empty()).collect();
        if non_empty.is_empty() {
            continue;
        }
        let bullets: Vec<&str> = non_empty.iter().copied().filter(|r| r.starts_with("- ")).collect();
        if !bullets.is_empty() && bullets.len() == non_empty.len() {
            out.push(Block::Bullets(
                bullets.into_iter().map(|b| b[2..].to_string()).collect(),
            ));
        } else {
            out.push(Block::Paragraph(paragraph.trim().to_string()));
        }
    }
    out
}

async fn notice_pdf(
    State(auth): State<AuthState>,
    Query(q): Query<NoticeQuery>,
) -> ApiResult<Response> {
    let _ = publish_if_changed(&auth.db.pool, &HistoryActor::system()).await?;
    let row = find(&auth.db.pool, q.version.as_deref()).await?;
    let language = match q.language.as_deref() {
        Some("en") => "en",
        _ => "de",
    };
    let version: i32 = row.get("version");
    let template: bool = row.get("template");
    let published_at: DateTime<Utc> = row.get("published_at");
    let sections: Value = row.get("sections");
    let title = if language == "en" {
        "Privacy notice"
    } else {
        "Datenschutzhinweis"
    };
    let published = format_day_notice(&iso(published_at), language);
    let version_line = if language == "en" {
        format!("Version {version} of {published}")
    } else {
        format!("Fassung {version} vom {published}")
    };
    let mut blocks = vec![
        Block::Title(title.into()),
        Block::Small(version_line),
    ];
    if template {
        blocks.push(Block::Warning(
            if language == "en" {
                "Template – not yet reviewed with the data protection officer"
            } else {
                "Vorlage – noch nicht mit dem Datenschutzbeauftragten geprüft"
            }
            .into(),
        ));
    }
    if let Some(arr) = sections.as_array() {
        for section in arr {
            let section_title = section
                .get("title")
                .and_then(|t| t.get(language))
                .and_then(Value::as_str)
                .unwrap_or("");
            let section_text = section
                .get("text")
                .and_then(|t| t.get(language))
                .and_then(Value::as_str)
                .unwrap_or("");
            blocks.push(Block::Heading(section_title.into()));
            blocks.extend(notice_text_blocks(section_text));
        }
    }
    let brigade = brigade_name(&auth.db.pool).await?;
    let pdf = documents::render_letter_pdf(&LetterOptions {
        title: title.into(),
        brigade,
        language: language.into(),
        date_label: published,
        blocks,
        attachments: vec![],
    });
    let filename = format!(
        "{}-{version}.pdf",
        if language == "de" {
            "datenschutzhinweis"
        } else {
            "privacy-notice"
        }
    );
    Ok(documents::file_response(
        pdf,
        documents::PDF_CONTENT_TYPE,
        &filename,
        true,
    ))
}

async fn state(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let current = current(&auth.db.pool).await?;
    let version: i32 = current.get("version");
    let template: bool = current.get("template");
    let ack: Option<i32> = sqlx::query_scalar(
        "select version from privacy.notice_acknowledgement where user_id = $1",
    )
    .bind(user.id.to_string())
    .fetch_optional(&auth.db.pool)
    .await?;
    let technical: bool = sqlx::query_scalar(r#"select technical from core."user" where id = $1"#)
        .bind(user.id)
        .fetch_optional(&auth.db.pool)
        .await?
        .unwrap_or(false);
    let due = !template
        && user.impersonator.is_none()
        && !technical
        && ack.unwrap_or(0) < version;
    Ok(Json(json!({
        "version": version,
        "acknowledgedVersion": ack,
        "due": due,
    })))
}

async fn first_login(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let _user = require_user(&auth, &jar, &headers).await?;
    let current = current(&auth.db.pool).await?;
    let texts = privacy_texts(&auth.db.pool).await?;
    let brigade = brigade_name(&auth.db.pool).await?;
    let fill = |language: &str| {
        fill_placeholders(
            &block_text(&texts, "firstLogin", language),
            &[("brigade", &brigade)],
        )
    };
    Ok(Json(json!({
        "version": current.get::<i32, _>("version"),
        "text": { "de": fill("de"), "en": fill("en") },
    })))
}

#[derive(Deserialize)]
struct AcknowledgeBody {
    version: Option<i32>,
}

async fn acknowledge(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    if user.impersonator.is_some() {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "privacy.acknowledgeOwnOnly"));
    }
    let input: AcknowledgeBody = parse_body(body)?;
    let version = input
        .version
        .ok_or_else(|| forga_core::validate::invalid("version", "Invalid input: expected number"))?;
    if version < 1 {
        return Err(forga_core::validate::invalid("version", "Number out of range"));
    }
    let current = current(&auth.db.pool).await?;
    let current_version: i32 = current.get("version");
    if version != current_version {
        return Err(ForgaError::conflict("privacy.noticeOutdated")
            .with_params(json!({ "current": current_version })));
    }
    sqlx::query(
        r#"insert into privacy.notice_acknowledgement (user_id, version, acknowledged_at)
           values ($1, $2, now())
           on conflict (user_id) do update set version = excluded.version, acknowledged_at = excluded.acknowledged_at"#,
    )
    .bind(user.id.to_string())
    .bind(current_version)
    .execute(&auth.db.pool)
    .await?;
    audit(
        &auth.db.pool,
        Some(&user.id.to_string()),
        user.impersonator_id().as_deref(),
        "privacy.notice-acknowledged",
        json!({ "version": current_version }),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_known_and_unknown_placeholders() {
        assert_eq!(
            fill_placeholders("Hello {name}, {missing}", &[("name", "Ada")]),
            "Hello Ada, {missing}"
        );
    }
}
