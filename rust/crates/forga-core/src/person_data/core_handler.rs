//! Core account describe + erasure (Nest `CoreDescription` / `CoreExport`).

use sqlx::{PgPool, Row};

use super::describe::DescribeContext;
use super::erasure_ctx::ErasureContext;
use super::types::{
    AnonymizeContext, ErasureArea, ErasureAreaInput, ErasureOutcome, LocalizedText, PersonDataBlock,
    PersonDataRecords, PersonDataSection, ANONYMIZED_NAME,
};
use super::{register, Language};
use crate::retention::anonymize_accounts;

/// Audit action labels used in the access report (Nest `AUDIT_LABELS`, subset).
fn audit_label(action: &str, language: Language) -> Option<&'static str> {
    let pair = match action {
        "auth.login" => ("Anmeldung", "Login"),
        "auth.login-failed" => ("Anmeldung fehlgeschlagen", "Login failed"),
        "auth.password-changed" => ("Passwort geändert", "Password changed"),
        "auth.email-changed" => ("E-Mail-Adresse geändert", "E-mail address changed"),
        "auth.password-reset" => ("Passwort über Link gesetzt", "Password set by link"),
        "auth.impersonation-started" => ("Anmelden als anderer Benutzer", "Logged in as another user"),
        "auth.impersonation-ended" => ("Anmelden als anderer Benutzer beendet", "Ended login as another user"),
        "auth.step-up" => ("Mit zweitem Faktor bestätigt", "Confirmed with the second factor"),
        "auth.mfa-enrolled" => ("Zweiten Faktor eingerichtet", "Second factor set up"),
        "auth.mfa-reset" => ("Zweiten Faktor zurückgesetzt", "Second factor reset"),
        "auth.session-idle-ended" => ("Abgemeldet nach Zeit ohne Bedienung", "Signed out after time without input"),
        "users.created" => ("Benutzer angelegt", "User created"),
        "users.updated" => ("Benutzer geändert", "User changed"),
        "users.invited" => ("Benutzer eingeladen", "User invited"),
        "users.person-linked" => ("Benutzer mit Person verknüpft", "User linked to person"),
        "tokens.created" => ("API-Token erzeugt", "API token created"),
        "tokens.revoked" => ("API-Token widerrufen", "API token revoked"),
        "data.exported" => ("Vollexport", "Full export"),
        "data.person-exported" => ("Auskunft zu einer Person", "Data access request"),
        _ => return None,
    };
    Some(match language {
        Language::De => pair.0,
        Language::En => pair.1,
    })
}

async fn describe_person(pool: PgPool, person_id: String, ctx: DescribeContext) -> Result<Vec<PersonDataSection>, sqlx::Error> {
    let users = sqlx::query(
        r#"select id, username, display_name, email, language, receive_digest, active, last_login, oidc_subject
           from core."user" where person_id = $1"#,
    )
    .bind(&person_id)
    .fetch_all(&pool)
    .await?;
    if users.is_empty() {
        return Ok(vec![]);
    }
    let ids: Vec<String> = users.iter().map(|u| u.get::<uuid::Uuid, _>("id").to_string()).collect();
    let departments: HashMap<String, String> = sqlx::query("select id::text as id, name from masterdata.department")
        .fetch_all(&pool)
        .await?
        .into_iter()
        .map(|r| (r.get("id"), r.get("name")))
        .collect();

    let mfa = sqlx::query(
        r#"select user_id::text as user_id, confirmed_at from core.user_mfa
           where user_id::text = any($1) and confirmed_at is not null"#,
    )
    .bind(&ids)
    .fetch_all(&pool)
    .await?;
    let sessions = sqlx::query(
        r#"select user_id::text as user_id, created_at, expires_at, impersonator_id::text as impersonator_id, impersonation_reason
           from core.session where user_id::text = any($1) order by created_at desc"#,
    )
    .bind(&ids)
    .fetch_all(&pool)
    .await?;
    let tokens = sqlx::query(
        r#"select user_id::text as user_id, name, created_at, expires_at, revoked_at
           from core.api_token where user_id::text = any($1) order by created_at asc"#,
    )
    .bind(&ids)
    .fetch_all(&pool)
    .await?;
    let audit = sqlx::query(
        r#"select timestamp, action, user_id, impersonator_id, details
           from core.audit
           where user_id = any($1) or impersonator_id = any($1)
              or details->>'userId' = any($1) or details->>'targetId' = any($1)
           order by timestamp desc"#,
    )
    .bind(&ids)
    .fetch_all(&pool)
    .await?;

    let mut blocks = Vec::new();
    for user in &users {
        let user_id = user.get::<uuid::Uuid, _>("id").to_string();
        let confirmed = mfa.iter().find(|m| m.get::<String, _>("user_id") == user_id).map(|m| m.get::<chrono::DateTime<chrono::Utc>, _>("confirmed_at"));
        let roles = sqlx::query(
            r#"select r.name, a.department_id::text as department_id
               from core.role_assignment a join core.role r on r.id = a.role_id
               where a.user_id = $1"#,
        )
        .bind(user.get::<uuid::Uuid, _>("id"))
        .fetch_all(&pool)
        .await?;
        let mut role_labels: Vec<String> = roles
            .iter()
            .map(|a| {
                let name: serde_json::Value = a.get("name");
                let label = name.get(ctx.language.as_str()).or_else(|| name.get("de")).and_then(|v| v.as_str()).unwrap_or("?");
                match a.get::<Option<String>, _>("department_id") {
                    Some(dept) => format!(
                        "{label} ({})",
                        departments.get(&dept).map(String::as_str).unwrap_or(&ctx.t("eine Abteilung", "one department"))
                    ),
                    None => label.to_string(),
                }
            })
            .collect();
        role_labels.sort();
        let language: String = user.get("language");
        blocks.push(PersonDataBlock::Fields {
            title: Some(ctx.t("Benutzerkonto", "User account")),
            rows: vec![
                (ctx.t("Benutzername", "Username"), user.get("username")),
                (ctx.t("Angezeigter Name", "Display name"), user.get("display_name")),
                (ctx.t("E-Mail-Adresse", "E-mail address"), ctx.value(user.get::<Option<String>, _>("email").as_deref())),
                (
                    ctx.t("Sprache", "Language"),
                    if language == "en" {
                        ctx.t("Englisch", "English")
                    } else {
                        ctx.t("Deutsch", "German")
                    },
                ),
                (ctx.t("Wöchentliche E-Mail mit Fristen", "Weekly e-mail with deadlines"), ctx.yes_no(Some(user.get("receive_digest")))),
                (ctx.t("Konto aktiv", "Account active"), ctx.yes_no(Some(user.get("active")))),
                (
                    ctx.t("Letzte Anmeldung", "Last login"),
                    ctx.date_time(user.get::<Option<chrono::DateTime<chrono::Utc>>, _>("last_login").map(|t| t.to_rfc3339()).as_deref()),
                ),
                (
                    ctx.t("Mit Konto der Gemeinde verknüpft", "Linked to the municipal account"),
                    ctx.yes_no(Some(user.get::<Option<String>, _>("oidc_subject").is_some())),
                ),
                (
                    ctx.t("Zweiter Faktor", "Second factor"),
                    match confirmed {
                        Some(at) => ctx.t(&format!("eingerichtet am {}", ctx.date_of(at)), &format!("set up on {}", ctx.date_of(at))),
                        None => ctx.t("nicht eingerichtet", "not set up"),
                    },
                ),
                (ctx.t("Rollen", "Roles"), if role_labels.is_empty() { "–".into() } else { role_labels.join(", ") }),
            ],
        });
        let own_sessions: Vec<_> = sessions.iter().filter(|s| s.get::<String, _>("user_id") == user_id).collect();
        if !own_sessions.is_empty() {
            let mut rows = Vec::new();
            for s in own_sessions {
                let kind = if let Some(imp) = s.get::<Option<String>, _>("impersonator_id") {
                    let actor = ctx.actor(Some(&imp)).await;
                    let mut text = ctx.t(&format!("Anmeldung als Sie durch {actor}"), &format!("Logged in as you by {actor}"));
                    if let Some(reason) = s.get::<Option<String>, _>("impersonation_reason").filter(|r| !r.is_empty()) {
                        text.push_str(&ctx.t(&format!(", Grund: {reason}"), &format!(", reason: {reason}")));
                    }
                    text
                } else {
                    ctx.t("Anmeldung", "Login")
                };
                rows.push(vec![
                    ctx.date_time_of(s.get("created_at")),
                    ctx.date_time_of(s.get("expires_at")),
                    kind,
                ]);
            }
            blocks.push(PersonDataBlock::Table {
                title: Some(ctx.t("Aktuelle Sitzungen", "Current sessions")),
                columns: vec![ctx.t("Beginn", "Start"), ctx.t("Gültig bis", "Valid until"), ctx.t("Art", "Kind")],
                rows,
                summary: vec![],
            });
        }
        let own_tokens: Vec<_> = tokens.iter().filter(|t| t.get::<String, _>("user_id") == user_id).collect();
        if !own_tokens.is_empty() {
            blocks.push(PersonDataBlock::Table {
                title: Some(ctx.t("API-Tokens", "API tokens")),
                columns: vec![
                    ctx.t("Bezeichnung", "Name"),
                    ctx.t("Erzeugt", "Created"),
                    ctx.t("Gültig bis", "Valid until"),
                    ctx.t("Widerrufen", "Revoked"),
                ],
                rows: own_tokens
                    .iter()
                    .map(|t| {
                        vec![
                            t.get("name"),
                            ctx.date_time_of(t.get("created_at")),
                            ctx.date(t.get::<Option<chrono::DateTime<chrono::Utc>>, _>("expires_at").map(|d| d.to_rfc3339()).as_deref()),
                            ctx.date(t.get::<Option<chrono::DateTime<chrono::Utc>>, _>("revoked_at").map(|d| d.to_rfc3339()).as_deref()),
                        ]
                    })
                    .collect(),
                summary: vec![],
            });
        }
    }
    if !audit.is_empty() {
        let mut rows = Vec::new();
        for entry in &audit {
            let action: String = entry.get("action");
            let label = audit_label(&action, ctx.language);
            let action_text = match label {
                Some(l) => l.to_string(),
                None => {
                    let module = action.split('.').next().unwrap_or("");
                    if !module.is_empty() && module != "auth" && module != "users" && module != "core" {
                        ctx.t(&format!("Vorgang: {module}"), &format!("Action: {module}"))
                    } else {
                        ctx.t("Vorgang in der Verwaltung", "Administrative action")
                    }
                }
            };
            let impersonator: Option<String> = entry.get("impersonator_id");
            let by = if impersonator.as_ref().is_some_and(|id| !ids.contains(id)) {
                let actor = ctx.actor(impersonator.as_deref()).await;
                ctx.t(&format!("{actor} (angemeldet als Sie)"), &format!("{actor} (logged in as you)"))
            } else {
                ctx.actor(entry.get::<Option<String>, _>("user_id").as_deref()).await
            };
            rows.push(vec![ctx.date_time_of(entry.get("timestamp")), action_text, by]);
        }
        blocks.push(PersonDataBlock::Table {
            title: Some(ctx.t("Protokoll des Kontos (Audit-Log)", "Protocol of the account (audit log)")),
            columns: vec![ctx.t("Zeitpunkt", "Time"), ctx.t("Vorgang", "Action"), ctx.t("Durch", "By")],
            rows,
            summary: vec![],
        });
    }
    Ok(vec![PersonDataSection {
        key: "core.account".into(),
        title: ctx.t("Benutzerkonto", "User account"),
        activity: "core.accounts".into(),
        categories: vec![
            ctx.t("Benutzerkonto", "User account"),
            ctx.t("Anmeldungen", "Logins"),
            ctx.t("Protokolle", "Protocols"),
        ],
        health: false,
        blocks,
        records: vec![PersonDataRecords {
            entity: "core.user".into(),
            ids,
            label: Some(ctx.t("Benutzerkonto", "User account")),
        }],
        labels: vec![("core.role_assignment".into(), ctx.t("Rollenzuweisung", "Role assignment"))],
    }])
}

async fn erasure(pool: PgPool, person_id: String, ctx: ErasureContext) -> Result<Vec<ErasureAreaInput>, sqlx::Error> {
    let mut areas = Vec::new();
    let users = sqlx::query(r#"select id::text as id, active from core."user" where person_id = $1"#)
        .bind(&person_id)
        .fetch_all(&pool)
        .await?;
    if !users.is_empty() {
        let any_active = users.iter().any(|u| u.get::<bool, _>("active"));
        areas.push(ErasureAreaInput {
            key: "core.account".into(),
            title: LocalizedText::new("Benutzerkonto", "User account"),
            data: if any_active {
                LocalizedText::new(
                    "Benutzername, Name, E-Mail, Anmeldung, Rollen, zweiter Faktor",
                    "Username, name, e-mail, login, roles, second factor",
                )
            } else {
                LocalizedText::new("gesperrtes Konto mit Name und E-Mail", "locked account with name and e-mail")
            },
            count: users.len() as i64,
            outcome: ErasureOutcome::Anonymize,
            keep_until: None,
            reason: Some(LocalizedText::new(
                "Konto gesperrt, ohne Namen und E-Mail; frühere Einträge zeigen „N. N.“",
                "Account locked, without name and e-mail; earlier entries show \"N. N.\"",
            )),
            identity: false,
        });
    }
    let user_ids: Vec<String> = users.iter().map(|u| u.get("id")).collect();
    if !user_ids.is_empty() {
        let audit = sqlx::query(
            r#"select id, timestamp from core.audit
               where user_id = any($1) or impersonator_id = any($1)
               order by timestamp desc"#,
        )
        .bind(&user_ids)
        .fetch_all(&pool)
        .await?;
        if !audit.is_empty() {
            let latest = berlin_day(audit[0].get("timestamp"));
            let hold = ctx.retain("core.audit", Some(&latest));
            areas.push(ErasureAreaInput {
                key: "core.protocols".into(),
                title: LocalizedText::new("Protokolle", "Protocols"),
                data: LocalizedText::new(
                    format!("{} Einträge im Audit-Log", audit.len()),
                    format!("{} audit log entries", audit.len()),
                ),
                count: audit.len() as i64,
                outcome: if hold.is_some() { ErasureOutcome::Keep } else { ErasureOutcome::Delete },
                keep_until: hold.as_ref().and_then(|h| h.until.clone()),
                reason: hold.map(|h| h.reason),
                identity: false,
            });
        }
    }
    Ok(areas)
}

fn berlin_day(at: chrono::DateTime<chrono::Utc>) -> String {
    use chrono::TimeZone;
    chrono_tz::Europe::Berlin
        .from_utc_datetime(&at.naive_utc())
        .format("%Y-%m-%d")
        .to_string()
}

async fn erase(pool: PgPool, person_id: String, areas: Vec<ErasureArea>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    let keys: std::collections::HashSet<_> = areas.iter().map(|a| a.key.as_str()).collect();
    let user_ids: Vec<String> = sqlx::query_scalar(r#"select id::text from core."user" where person_id = $1"#)
        .bind(&person_id)
        .fetch_all(&pool)
        .await?;
    if keys.contains("core.protocols") && !user_ids.is_empty() {
        sqlx::query("delete from core.audit where user_id = any($1) or impersonator_id = any($1)")
            .bind(&user_ids)
            .execute(&pool)
            .await?;
    }
    if keys.contains("core.account") {
        anonymize_accounts(&pool, &user_ids).await?;
    }
    Ok(())
}

async fn anonymize(pool: PgPool, person_ids: Vec<String>, _ctx: AnonymizeContext) -> Result<(), sqlx::Error> {
    let user_ids: Vec<String> = sqlx::query_scalar(r#"select id::text from core."user" where person_id = any($1)"#)
        .bind(&person_ids)
        .fetch_all(&pool)
        .await?;
    anonymize_accounts(&pool, &user_ids).await?;
    // Import mappings that lead to the persons.
    let mappings: Vec<uuid::Uuid> = sqlx::query_scalar(
        r#"select id from core.import_mapping where key = any($1)"#,
    )
    .bind(&person_ids)
    .fetch_all(&pool)
    .await
    .unwrap_or_else(crate::error::log_default);
    if !mappings.is_empty() {
        let texts: Vec<String> = mappings.iter().map(|id| id.to_string()).collect();
        sqlx::query("delete from core.history where entity = 'core.import_mapping' and entity_id = any($1)")
            .bind(&texts)
            .execute(&pool)
            .await?;
        sqlx::query("delete from core.import_mapping where id = any($1)")
            .bind(&mappings)
            .execute(&pool)
            .await?;
    }
    let _ = ANONYMIZED_NAME;
    Ok(())
}

use std::collections::HashMap;

/// Registers the core person-data handler.
pub fn register_core() {
    register("core")
        .describe(describe_person)
        .erasure(erasure)
        .erase(erase)
        .anonymize(anonymize)
        .finish();
}
