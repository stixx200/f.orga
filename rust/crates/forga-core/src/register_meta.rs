//! Register of processing activities helpers (Nest `RetentionTexts`, `ProcessorRegistry`,
//! `TechnicalMeasureRegistry`): localized retention periods, technical recipients/processors and measures.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use serde_json::{json, Value};
use sqlx::{PgPool, Row};

use crate::auth::{step_up_enrolment_counts, SecuritySettings};
use crate::crypto::server_key;
use crate::retention::{parse_rules, Rule};
use crate::settings_change::{self, SecretState};

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type ProcessorsFn = Arc<dyn Fn(PgPool) -> BoxFut<'static, Result<Vec<Value>, sqlx::Error>> + Send + Sync>;
type MeasuresFn = Arc<dyn Fn(PgPool, MeasureContext) -> BoxFut<'static, Result<Vec<Value>, sqlx::Error>> + Send + Sync>;

/// Request-scoped facts Nest builds from `CookiePolicy` / stage (Art. 32 measures).
#[derive(Debug, Clone)]
pub struct MeasureContext {
    pub stage: String,
    pub https: bool,
    pub public_url_https: bool,
    pub secure_cookies: bool,
}

struct ProcessorSource {
    module: &'static str,
    processors: ProcessorsFn,
}

struct MeasureProvider {
    module: &'static str,
    measures: MeasuresFn,
}

fn processor_sources() -> &'static RwLock<Vec<ProcessorSource>> {
    static S: OnceLock<RwLock<Vec<ProcessorSource>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

fn measure_providers() -> &'static RwLock<Vec<MeasureProvider>> {
    static S: OnceLock<RwLock<Vec<MeasureProvider>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

/// Nest `ProcessorRegistry.register`.
pub fn register_processors<F, Fut>(module: &'static str, f: F)
where
    F: Fn(PgPool) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Vec<Value>, sqlx::Error>> + Send + 'static,
{
    processor_sources().write().expect("processors").push(ProcessorSource {
        module,
        processors: Arc::new(move |pool| Box::pin(f(pool))),
    });
}

/// Nest `TechnicalMeasureRegistry.register`.
pub fn register_measures<F, Fut>(module: &'static str, f: F)
where
    F: Fn(PgPool, MeasureContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Vec<Value>, sqlx::Error>> + Send + 'static,
{
    measure_providers().write().expect("measures").push(MeasureProvider {
        module,
        measures: Arc::new(move |pool, ctx| Box::pin(f(pool, ctx))),
    });
}

/// Nest `ProcessorRegistry.collect`.
pub async fn collect_processors(pool: &PgPool, inactive: &HashSet<String>) -> Result<Vec<Value>, sqlx::Error> {
    let sources: Vec<_> = processor_sources()
        .read()
        .expect("processors")
        .iter()
        .filter(|s| !inactive.contains(s.module))
        .map(|s| s.processors.clone())
        .collect();
    let mut out = Vec::new();
    for source in sources {
        out.extend(source(pool.clone()).await?);
    }
    Ok(out)
}

/// Nest `TechnicalMeasureRegistry.collect`.
pub async fn collect_measures(
    pool: &PgPool,
    context: MeasureContext,
    inactive: &HashSet<String>,
) -> Result<Vec<Value>, sqlx::Error> {
    let providers: Vec<_> = measure_providers()
        .read()
        .expect("measures")
        .iter()
        .filter(|p| !inactive.contains(p.module))
        .map(|p| p.measures.clone())
        .collect();
    let mut out = Vec::new();
    for provider in providers {
        out.extend(provider(pool.clone(), context.clone()).await?);
    }
    Ok(out)
}

#[derive(Clone, Copy)]
struct CategoryMeta {
    key: &'static str,
    name_de: &'static str,
    name_en: &'static str,
    event_de: &'static str,
    event_en: &'static str,
    default_years: Option<i64>,
    default_action: &'static str,
}

/// Names and events of retention categories used by processing activities (Nest `RetentionRegistry` metadata).
const CATEGORY_META: &[CategoryMeta] = &[
    CategoryMeta {
        key: "core.audit",
        name_de: "Audit-Log",
        name_en: "Audit log",
        event_de: "Eintrag",
        event_en: "Entry",
        default_years: Some(2),
        default_action: "delete",
    },
    CategoryMeta {
        key: "core.history",
        name_de: "Historie und Versionen",
        name_en: "History and versions",
        event_de: "Eintrag",
        event_en: "Entry",
        default_years: None,
        default_action: "none",
    },
    CategoryMeta {
        key: "core.locked-accounts",
        name_de: "Gesperrte Benutzer ohne Person",
        name_en: "Locked users without person",
        event_de: "Sperre",
        event_en: "Lock",
        default_years: Some(2),
        default_action: "anonymize",
    },
    CategoryMeta {
        key: "backup.run-log",
        name_de: "Protokoll der Datensicherung",
        name_en: "Protocol of the backup",
        event_de: "Löschung bzw. Ende",
        event_en: "Deletion or end",
        default_years: Some(1),
        default_action: "delete",
    },
    CategoryMeta {
        key: "privacy.access-reports",
        name_de: "Nachweise der Auskünfte",
        name_en: "Records of access reports",
        event_de: "Erstellung",
        event_en: "Creation",
        default_years: Some(3),
        default_action: "delete",
    },
    CategoryMeta {
        key: "privacy.access-log",
        name_de: "Leseprotokoll",
        name_en: "Read log",
        event_de: "Tag des Zugriffs",
        event_en: "Day of the access",
        default_years: Some(1),
        default_action: "delete",
    },
    CategoryMeta {
        key: "privacy.breaches",
        name_de: "Dokumentation der Datenpannen",
        name_en: "Documentation of data breaches",
        event_de: "Abschluss",
        event_en: "Closing",
        default_years: Some(5),
        default_action: "delete",
    },
    CategoryMeta {
        key: "masterdata.person-core",
        name_de: "Grunddaten Ausgeschiedener",
        name_en: "Basic data of former members",
        event_de: "Austritt",
        event_en: "Leaving",
        default_years: None,
        default_action: "none",
    },
    CategoryMeta {
        key: "masterdata.person-file",
        name_de: "Personalakte Ausgeschiedener",
        name_en: "Personnel file of former members",
        event_de: "Austritt",
        event_en: "Leaving",
        default_years: None,
        default_action: "none",
    },
    CategoryMeta {
        key: "incidents.incidents",
        name_de: "Übrige Einsätze",
        name_en: "Other incidents",
        event_de: "Alarm",
        event_en: "Alarm",
        default_years: None,
        default_action: "none",
    },
    CategoryMeta {
        key: "incidents.involved-parties",
        name_de: "Angaben zu Beteiligten von Einsätzen",
        name_en: "Data of persons involved in incidents",
        event_de: "Alarm",
        event_en: "Alarm",
        default_years: None,
        default_action: "none",
    },
    CategoryMeta {
        key: "training.sessions",
        name_de: "Übrige Dienste",
        name_en: "Other sessions",
        event_de: "Beginn",
        event_en: "Start",
        default_years: None,
        default_action: "none",
    },
    CategoryMeta {
        key: "equipment.retired",
        name_de: "Ausgesonderte Geräte",
        name_en: "Retired equipment",
        event_de: "Aussonderung",
        event_en: "Retirement",
        default_years: None,
        default_action: "none",
    },
    CategoryMeta {
        key: "cost-recovery.notices",
        name_de: "Kostenbescheide",
        name_en: "Cost notices",
        event_de: "Erledigung (Zahlung, Aufhebung)",
        event_en: "Settlement (payment, cancellation)",
        default_years: None,
        default_action: "none",
    },
    CategoryMeta {
        key: "compensation.runs",
        name_de: "Auszahlungsläufe der Entschädigung",
        name_en: "Compensation payout runs",
        event_de: "Auszahlung",
        event_en: "Payout",
        default_years: None,
        default_action: "none",
    },
    CategoryMeta {
        key: "mp-feuer.run-reports",
        name_de: "Laufberichte der Datenübernahme aus MP-Feuer",
        name_en: "Run reports of the data transfer from MP-Feuer",
        event_de: "Ende des Laufs",
        event_en: "End of the run",
        default_years: Some(1),
        default_action: "delete",
    },
];

const UNTIL_SET_DE: &str = "bis zur Festlegung einer Frist";
const UNTIL_SET_EN: &str = "until a period is set";

fn rule_of(stored: &HashMap<String, Rule>, meta: &CategoryMeta) -> Rule {
    if let Some(rule) = stored.get(meta.key) {
        return rule.clone();
    }
    match meta.default_years {
        Some(years) => Rule {
            years: Some(years),
            action: meta.default_action.into(),
            after_decision: None,
            special_case: false,
        },
        None => Rule::none(),
    }
}

fn period_text(rule: &Rule, event_de: &str, event_en: &str, language: &str) -> String {
    if let Some(years) = rule.years.filter(|_| rule.action != "none") {
        if language == "en" {
            let unit = if years == 1 { "year" } else { "years" };
            format!("{years} {unit} after {event_en}")
        } else {
            let unit = if years == 1 { "Jahr" } else { "Jahre" };
            format!("{years} {unit} nach {event_de}")
        }
    } else if language == "en" {
        UNTIL_SET_EN.into()
    } else {
        UNTIL_SET_DE.into()
    }
}

/// Nest `RetentionTexts.localized()`: categories → `{ de, en }`.
pub async fn retention_localized(pool: &PgPool) -> Result<impl Fn(&[String]) -> Value, sqlx::Error> {
    let section: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'retention'")
        .fetch_optional(pool)
        .await?;
    let rules = parse_rules(section.as_ref());
    let parts: HashMap<&'static str, (CategoryMeta, Rule)> = CATEGORY_META
        .iter()
        .map(|m| (m.key, (*m, rule_of(&rules, m))))
        .collect();
    Ok(move |categories: &[String]| {
        let texts_de: Vec<String> = categories
            .iter()
            .filter_map(|key| parts.get(key.as_str()))
            .map(|(meta, rule)| {
                format!(
                    "{}: {}",
                    meta.name_de,
                    period_text(rule, meta.event_de, meta.event_en, "de")
                )
            })
            .collect();
        let texts_en: Vec<String> = categories
            .iter()
            .filter_map(|key| parts.get(key.as_str()))
            .map(|(meta, rule)| {
                format!(
                    "{}: {}",
                    meta.name_en,
                    period_text(rule, meta.event_de, meta.event_en, "en")
                )
            })
            .collect();
        json!({
            "de": if texts_de.is_empty() { UNTIL_SET_DE.to_string() } else { texts_de.join("; ") },
            "en": if texts_en.is_empty() { UNTIL_SET_EN.to_string() } else { texts_en.join("; ") },
        })
    })
}

fn host_of(url: &str) -> String {
    let trimmed = url.trim();
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(without_scheme)
        .to_string()
}

fn yes_no(value: bool) -> (String, String) {
    if value {
        ("ja".into(), "yes".into())
    } else {
        ("nein".into(), "no".into())
    }
}

async fn setting(pool: &PgPool, section: &str) -> Result<Option<Value>, sqlx::Error> {
    sqlx::query_scalar("select value from core.setting where section = $1")
        .bind(section)
        .fetch_optional(pool)
        .await
}

/// Nest `ProcessorRegistry` core source: hosting, SMTP, OIDC.
pub async fn core_processors(pool: PgPool) -> Result<Vec<Value>, sqlx::Error> {
    let brigade = setting(&pool, "brigade").await?;
    let smtp = setting(&pool, "smtp").await?.unwrap_or(json!({}));
    let oidc = setting(&pool, "oidc").await?.unwrap_or(json!({}));
    let public_url = brigade
        .as_ref()
        .and_then(|b| b.get("publicUrl").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| std::env::var("FORGA_PUBLIC_URL").ok().filter(|s| !s.is_empty()))
        .unwrap_or_default();
    let mut result = Vec::new();
    result.push(if public_url.is_empty() {
        json!({
            "id": "processor:hosting",
            "name": {
                "de": "Server von f.orga (Hosting, Betrieb und Fernwartung)",
                "en": "Server of f.orga (hosting, operation and remote maintenance)"
            },
            "note": "",
            "source": "processor",
        })
    } else {
        let host = host_of(&public_url);
        json!({
            "id": "processor:hosting",
            "name": {
                "de": format!("Server von f.orga unter {host} (Hosting, Betrieb und Fernwartung)"),
                "en": format!("Server of f.orga at {host} (hosting, operation and remote maintenance)"),
            },
            "note": "",
            "source": "processor",
        })
    });
    if let Some(host) = smtp.get("host").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        result.push(json!({
            "id": "processor:smtp",
            "name": {
                "de": format!("E-Mail-Server {host} (Versand von Benachrichtigungen)"),
                "en": format!("E-mail server {host} (sending notifications)"),
            },
            "note": "",
            "source": "processor",
        }));
    }
    let oidc_enabled = oidc.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    if oidc_enabled {
        if let Some(issuer) = oidc.get("issuer").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let host = host_of(issuer);
            result.push(json!({
                "id": "processor:oidc",
                "name": {
                    "de": format!("Anmeldedienst {host} (Konto der Gemeinde)"),
                    "en": format!("Sign-in service {host} (municipal account)"),
                },
                "note": "",
                "source": "processor",
            }));
        }
    }
    Ok(result)
}

/// Nest `CoreMeasures`: counts, settings and step-up enrolment among users holding step-up permissions.
pub async fn core_measures(pool: PgPool, context: MeasureContext) -> Result<Vec<Value>, sqlx::Error> {
    let secret_key = std::env::var("FORGA_SECRET_KEY").ok();
    let key = server_key(secret_key.as_deref()).is_some();
    let roles: i64 = sqlx::query_scalar(r#"select count(*)::bigint from core.role"#)
        .fetch_one(&pool)
        .await?;
    let users: i64 = sqlx::query_scalar(
        r#"select count(*)::bigint from core."user" where active and not technical"#,
    )
    .fetch_one(&pool)
    .await?;
    // Nest walks each active user via AuthService grants + PermissionRegistry.stepUp.
    let (needing, missing) = step_up_enrolment_counts(&pool).await?;
    let enrolled_among = needing - missing;
    let smtp = setting(&pool, "smtp").await?.unwrap_or(json!({}));
    let oidc = setting(&pool, "oidc").await?.unwrap_or(json!({}));
    let security_raw = setting(&pool, "security").await?;
    let security = SecuritySettings::from_value(security_raw.as_ref());
    let mail_health_without_names = security_raw
        .as_ref()
        .and_then(|v| v.get("mailHealthWithoutNames"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let retention = retention_localized(&pool).await?;
    let retention_protocols = retention(&["core.audit".into(), "core.history".into()]);
    let https = context.https || context.public_url_https;
    let smtp_host = smtp.get("host").and_then(Value::as_str).unwrap_or("");
    let smtp_tls = smtp.get("starttls").and_then(Value::as_bool).unwrap_or(false)
        || smtp.get("port").and_then(Value::as_i64) == Some(465);
    let oidc_enabled = oidc.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let (yn_cookies_de, yn_cookies_en) = yes_no(context.secure_cookies);
    let (yn_tls_de, yn_tls_en) = yes_no(smtp_tls);
    let (yn_health_de, yn_health_en) = yes_no(mail_health_without_names);
    let smtp_secret = settings_change::secret_state(&pool, "smtp", "password", secret_key.as_deref()).await?;
    let oidc_secret = settings_change::secret_state(&pool, "oidc", "clientSecret", secret_key.as_deref()).await?;
    let unreadable_secrets = smtp_secret == SecretState::Unreadable || oidc_secret == SecretState::Unreadable;
    let stage = match context.stage.as_str() {
        "test" => json!({ "de": "Testsystem (nur Demodaten)", "en": "Test system (demo data only)" }),
        "development" => json!({ "de": "Entwicklung", "en": "Development" }),
        _ => json!({ "de": "Echtsystem", "en": "Production system" }),
    };
    let mfa_value = if !security.mfa_enabled {
        json!({
            "de": "ausgeschaltet (Einstellungen → Sicherheit → Anmeldung); eingerichtete Faktoren bleiben gespeichert",
            "en": "switched off (Settings → Security → Sign-in); enrolled factors stay stored"
        })
    } else if !key {
        json!({
            "de": "bei sensiblen Daten (Step-up) vorgesehen, aber FORGA_SECRET_KEY fehlt: diese Bereiche sind gesperrt",
            "en": "intended for sensitive data (step-up), but FORGA_SECRET_KEY is missing: these areas are locked"
        })
    } else {
        json!({
            "de": format!("bei sensiblen Daten und Verwaltung (Step-up, 30 Minuten); {enrolled_among} von {needing} Benutzern mit solchen Rechten haben ihn eingerichtet"),
            "en": format!("for sensitive data and administration (step-up, 30 minutes); {enrolled_among} of {needing} users with such permissions have set it up"),
        })
    };
    let mfa_tone = if !security.mfa_enabled {
        "warning"
    } else if key && missing == 0 {
        "ok"
    } else {
        "warning"
    };
    Ok(vec![
        json!({
            "key": "core.permissions",
            "title": { "de": "Rechte", "en": "Permissions" },
            "value": {
                "de": format!("Rollen mit Rechten je Abteilung ({roles} Rollen, {users} aktive Benutzer); sensible Felder und Gesundheitsdaten nur mit eigenen Rechten"),
                "en": format!("Roles with permissions per department ({roles} roles, {users} active users); sensitive fields and health data only with own permissions"),
            },
            "tone": "info",
        }),
        json!({
            "key": "core.step-up",
            "title": { "de": "Zweiter Faktor", "en": "Second factor" },
            "value": mfa_value,
            "tone": mfa_tone,
        }),
        json!({
            "key": "core.https",
            "title": { "de": "HTTPS", "en": "HTTPS" },
            "value": if https {
                json!({
                    "de": format!("ja; Cookies nur über HTTPS: {yn_cookies_de}; Sicherheitsheader (CSP, HSTS)"),
                    "en": format!("yes; cookies only over HTTPS: {yn_cookies_en}; security headers (CSP, HSTS)"),
                })
            } else {
                json!({ "de": "nein – Aufruf über http://", "en": "no – opened via http://" })
            },
            "tone": if https { "ok" } else { "warning" },
        }),
        json!({
            "key": "core.passwords",
            "title": { "de": "Anmeldung", "en": "Sign-in" },
            "value": {
                "de": format!("Passwörter als scrypt-Hash, mindestens 10 Zeichen, keine häufigen Passwörter; Sperre nach Fehlversuchen und Anfragebegrenzung in der Datenbank; Sitzung als HttpOnly-Cookie{}", if oidc_enabled { "; Anmeldung mit dem Konto der Gemeinde (OIDC)" } else { "" }),
                "en": format!("Passwords as scrypt hash, at least 10 characters, no frequent passwords; lock after failed attempts and rate limits in the database; session as HttpOnly cookie{}", if oidc_enabled { "; sign-in with the municipal account (OIDC)" } else { "" }),
            },
            "tone": "info",
        }),
        json!({
            "key": "core.sessions",
            "title": { "de": "Sitzungen", "en": "Sessions" },
            "value": {
                "de": format!("Abmeldung ohne Bedienung nach {} Minuten (Konten mit Verwaltungsrechten) bzw. {} Minuten; „Angemeldet bleiben“ (höchstens 14 Tage) {}; Übersicht „Angemeldete Geräte“ im Profil",
                    security.idle_minutes_privileged,
                    security.idle_minutes_other,
                    if security.allow_remember { "nur für Konten ohne Verwaltungsrechte" } else { "abgeschaltet" }
                ),
                "en": format!("Sign-out without input after {} minutes (accounts with administrative permissions) or {} minutes; \"stay signed in\" (at most 14 days) {}; overview \"signed-in devices\" in the profile",
                    security.idle_minutes_privileged,
                    security.idle_minutes_other,
                    if security.allow_remember { "only for accounts without administrative permissions" } else { "switched off" }
                ),
            },
            "tone": "ok",
        }),
        json!({
            "key": "core.protocols",
            "title": { "de": "Protokolle", "en": "Protocols" },
            "value": {
                "de": format!("Audit-Log (Anmeldungen, Rechte, Exporte, Importe, Anmelden als) und Historie aller Änderungen; {}", retention_protocols.get("de").and_then(Value::as_str).unwrap_or("")),
                "en": format!("Audit log (logins, permissions, exports, imports, impersonation) and history of all changes; {}", retention_protocols.get("en").and_then(Value::as_str).unwrap_or("")),
            },
            "tone": "info",
        }),
        json!({
            "key": "core.encryption",
            "title": { "de": "Verschlüsselung", "en": "Encryption" },
            "value": if !key {
                json!({
                    "de": "FORGA_SECRET_KEY fehlt: keine verschlüsselte Ablage möglich, Zugangsdaten für E-Mail und Anmeldedienst unverschlüsselt",
                    "en": "FORGA_SECRET_KEY missing: no encrypted storage possible, credentials for e-mail and sign-in service unencrypted",
                })
            } else if unreadable_secrets {
                json!({
                    "de": "Zugangsdaten für E-Mail oder Anmeldedienst mit einem anderen FORGA_SECRET_KEY verschlüsselt – neu eingeben",
                    "en": "Credentials for e-mail or sign-in service encrypted with another FORGA_SECRET_KEY – enter them again",
                })
            } else {
                json!({
                    "de": "Geheimnisse des zweiten Faktors, Schlüssel und Zugangsdaten für E-Mail und Anmeldedienst verschlüsselt (AES-256-GCM, FORGA_SECRET_KEY); Datenbank und Anhänge nur mit verschlüsseltem Datenträger des Servers",
                    "en": "Second-factor secrets, keys and credentials for e-mail and sign-in service encrypted (AES-256-GCM, FORGA_SECRET_KEY); database and attachments only with an encrypted disk of the server",
                })
            },
            "tone": if key && !unreadable_secrets { "ok" } else { "warning" },
        }),
        json!({
            "key": "core.mail",
            "title": { "de": "E-Mails", "en": "E-mails" },
            "value": {
                "de": format!(
                    "{}; Fristen mit Gesundheitsbezug ohne Namen: {yn_health_de}",
                    if smtp_host.is_empty() {
                        "kein E-Mail-Server eingerichtet".into()
                    } else {
                        format!("Versand über {smtp_host}, TLS: {yn_tls_de}")
                    }
                ),
                "en": format!(
                    "{}; deadlines about health without names: {yn_health_en}",
                    if smtp_host.is_empty() {
                        "no e-mail server set up".into()
                    } else {
                        format!("sent via {smtp_host}, TLS: {yn_tls_en}")
                    }
                ),
            },
            "tone": if !smtp_host.is_empty() && !smtp_tls { "warning" } else { "info" },
        }),
        json!({
            "key": "core.stage",
            "title": { "de": "System", "en": "System" },
            "value": stage,
            "tone": "info",
        }),
    ])
}

/// Nest privacy module measures (read log + encrypted access reports).
pub async fn privacy_measures(pool: PgPool, _context: MeasureContext) -> Result<Vec<Value>, sqlx::Error> {
    let retention = retention_localized(&pool).await?;
    let access_log = retention(&["privacy.access-log".into()]);
    Ok(vec![
        json!({
            "key": "privacy.access-log",
            "title": { "de": "Leseprotokoll", "en": "Read log" },
            "value": {
                "de": format!("Lesezugriffe auf Gesundheits- und andere besonders geschützte Daten je Benutzer, Person und Tag, ohne Inhalt; {}; betroffene Benutzer sehen „Anmeldungen als Sie“", access_log.get("de").and_then(Value::as_str).unwrap_or("")),
                "en": format!("Read accesses to health and other especially protected data per user, person and day, without content; {}; users see \"logins as you\"", access_log.get("en").and_then(Value::as_str).unwrap_or("")),
            },
            "tone": "ok",
        }),
        json!({
            "key": "privacy.access-reports",
            "title": { "de": "Auskünfte", "en": "Access reports" },
            "value": {
                "de": "verschlüsselt abgelegt (AES-256-GCM, FORGA_SECRET_KEY), nach 30 Tagen gelöscht",
                "en": "stored encrypted (AES-256-GCM, FORGA_SECRET_KEY), deleted after 30 days",
            },
            "tone": "info",
        }),
    ])
}

/// Registers core + privacy processor/measure providers (Nest `onModuleInit`).
pub fn register_core_and_privacy() {
    register_processors("core", core_processors);
    register_measures("core", core_measures);
    register_measures("privacy", privacy_measures);
}

/// Active API tokens as Nest `tokenRecipients` for the register.
pub async fn token_recipients(pool: &PgPool) -> Result<Vec<(String, Value)>, sqlx::Error> {
    let rows = sqlx::query(
        r#"select id, name, recipient, purpose, scopes from core.api_token
           where revoked_at is null and kind = 'service' and (expires_at is null or expires_at > now())
           order by name asc"#,
    )
    .fetch_all(pool)
    .await?;
    let mut out = Vec::new();
    for row in rows {
        let id: uuid::Uuid = row.get("id");
        let name: String = row.get("name");
        let purpose: Option<String> = row.get("purpose");
        let token_recipient: Option<String> = row.get("recipient");
        let suffix = token_recipient.filter(|r| !r.is_empty()).map(|r| format!(" – {r}")).unwrap_or_default();
        let scopes: Value = row.get("scopes");
        let modules: HashSet<String> = scopes
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|scope| scope.split('.').next().unwrap_or(scope).to_string())
            .collect();
        let recipient = json!({
            "id": format!("token:{id}"),
            "name": { "de": format!("Schnittstelle „{name}“{suffix}"), "en": format!("Interface \"{name}\"{suffix}") },
            "note": purpose.unwrap_or_default(),
            "source": "token",
        });
        for module in modules {
            out.push((module, recipient.clone()));
        }
    }
    Ok(out)
}
