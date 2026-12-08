//! Mail transport (Nest `MailService`, `tasks/mail.service.ts` and `tasks/mail-errors.ts`).
//!
//! The SMTP server comes from the settings section `smtp` (`host`, `port`, `starttls`, `username`, `password`,
//! `sender`), the same one the Nest administration writes. The password is stored encrypted (`enc:` + AES-GCM with
//! `FORGA_SECRET_KEY`); a value without the prefix is plain text (stored before a server key existed). Mail is optional:
//! without `host` and `sender` nothing is sent and the caller gets `400 mail.notConfigured`; a refusing or unreachable
//! server gives `502` with a `mail.*` code (`mail.authFailed`, `mail.tlsFailed`, `mail.rejected`,
//! `mail.connectionFailed`, `mail.sendFailed`), so the UI can say what to fix.
//!
//! Like Nest, `FORGA_MAIL_TRANSPORT=memory` (tests, demos) only collects the mails in [`memory_sent`]; the
//! `mail.notConfigured` check still applies.

use std::sync::Mutex;
use std::time::Duration;

use axum::http::StatusCode;
use lettre::message::header::ContentType;
use lettre::message::{Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde_json::Value;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::auth::{AuthState, SecuritySettings};
use crate::config::Config;
use crate::crypto::{decrypt_secret, server_key};
use crate::error::{ApiResult, ForgaError};

const ENCRYPTED_PREFIX: &str = "enc:";
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(15);

/// One message: plain text, optionally with an HTML alternative.
#[derive(Debug, Clone, PartialEq)]
pub struct Mail {
    pub to: String,
    pub subject: String,
    pub text: String,
    pub html: Option<String>,
}

impl Mail {
    pub fn text(to: impl Into<String>, subject: impl Into<String>, text: impl Into<String>) -> Self {
        Self { to: to.into(), subject: subject.into(), text: text.into(), html: None }
    }

    pub fn with_html(mut self, html: impl Into<String>) -> Self {
        self.html = Some(html.into());
        self
    }
}

/// The settings section `smtp` (Nest `SmtpSettings`) with the password decrypted.
#[derive(Debug, Clone, PartialEq)]
pub struct SmtpSettings {
    pub host: String,
    pub port: u16,
    pub starttls: bool,
    pub username: String,
    pub password: String,
    pub sender: String,
}

impl SmtpSettings {
    /// Nest: server and sender must be set (`mail.notConfigured` otherwise).
    pub fn is_configured(&self) -> bool {
        !self.host.trim().is_empty() && !self.sender.trim().is_empty()
    }

    /// Reads a stored settings value; defaults as in the Nest schema (port 587, STARTTLS on).
    pub fn from_value(value: &Value, secret_key: Option<&str>) -> Self {
        let text = |field: &str| value.get(field).and_then(Value::as_str).unwrap_or_default().trim().to_string();
        let port = value
            .get("port")
            .and_then(Value::as_u64)
            .filter(|p| (1..=65535).contains(p))
            .map_or(587, |p| p as u16);
        let stored = value.get("password").and_then(Value::as_str).unwrap_or_default();
        let password = match stored.strip_prefix(ENCRYPTED_PREFIX) {
            // Cannot be decrypted (other server key): empty, like Nest.
            Some(encrypted) => server_key(secret_key).and_then(|key| decrypt_secret(encrypted, &key)).unwrap_or_default(),
            None => stored.to_string(),
        };
        Self {
            host: text("host"),
            port,
            starttls: value.get("starttls").and_then(Value::as_bool).unwrap_or(true),
            // The user name is not trimmed by the Nest schema.
            username: value.get("username").and_then(Value::as_str).unwrap_or_default().to_string(),
            password,
            sender: text("sender"),
        }
    }
}

/// The SMTP settings, or `None` while the section is missing or incomplete.
pub async fn load_settings(pool: &PgPool, config: &Config) -> ApiResult<Option<SmtpSettings>> {
    let stored: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'smtp'")
        .fetch_optional(pool)
        .await?;
    Ok(stored
        .map(|v| SmtpSettings::from_value(&v, config.secret_key.as_deref()))
        .filter(SmtpSettings::is_configured))
}

fn not_configured() -> ForgaError {
    ForgaError::bad_request("mail.notConfigured")
}

fn send_failed(code: &str) -> ForgaError {
    ForgaError::new(StatusCode::BAD_GATEWAY, code)
}

/// Nest `assertConfigured`: `400 mail.notConfigured` unless server and sender are set (also with the memory transport).
pub async fn assert_configured(pool: &PgPool, config: &Config) -> ApiResult<()> {
    load_settings(pool, config).await?.map(|_| ()).ok_or_else(not_configured)
}

/// Whether mail can be sent at all (SMTP settings are complete).
pub async fn is_configured(pool: &PgPool, config: &Config) -> bool {
    matches!(load_settings(pool, config).await, Ok(Some(_)))
}

/// Nest `MailService.send`: `400 mail.notConfigured`, or `502` with a `mail.*` code if the server refuses the mail or
/// cannot be reached.
pub async fn send_mail(pool: &PgPool, config: &Config, mail: &Mail) -> ApiResult<()> {
    // Nest: the memory transport answers before the SMTP settings are looked at.
    if memory_transport() {
        return memory_send(mail);
    }
    let smtp = load_settings(pool, config).await?.ok_or_else(not_configured)?;
    let message = build_message(&smtp, mail)?;
    let transport = transport(&smtp).map_err(|error| {
        tracing::warn!(%error, "invalid SMTP settings");
        send_failed("mail.connectionFailed")
    })?;
    transport.send(message).await.map_err(|error| {
        let code = error_code(&error);
        tracing::warn!(code, %error, "sending e-mail failed");
        send_failed(code)
    })?;
    Ok(())
}

/// Convenience: plain text with an optional HTML alternative.
pub async fn send(
    pool: &PgPool,
    config: &Config,
    to: &str,
    subject: &str,
    text: &str,
    html: Option<&str>,
) -> ApiResult<()> {
    let mut mail = Mail::text(to, subject, text);
    mail.html = html.map(str::to_string);
    send_mail(pool, config, &mail).await
}

/// `send_mail(pool, to, subject, body)`: a body that starts with an HTML tag is sent as HTML (with a plain-text
/// alternative derived from it), anything else as plain text. Same error codes as [`send_mail`].
pub async fn send_html_or_text(pool: &PgPool, config: &Config, to: &str, subject: &str, body: &str) -> ApiResult<()> {
    let mail = if looks_like_html(body) {
        Mail::text(to, subject, html_to_text(body)).with_html(body)
    } else {
        Mail::text(to, subject, body)
    };
    send_mail(pool, config, &mail).await
}

fn looks_like_html(body: &str) -> bool {
    let trimmed = body.trim_start();
    trimmed.starts_with('<') && trimmed.contains('>')
}

/// Crude plain-text alternative: tags dropped, line breaks kept at block ends.
fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut tag = String::new();
    let mut in_tag = false;
    for c in html.chars() {
        match (in_tag, c) {
            (false, '<') => {
                in_tag = true;
                tag.clear();
            }
            (true, '>') => {
                in_tag = false;
                let name = tag.trim_start_matches('/').split_whitespace().next().unwrap_or("").to_lowercase();
                if matches!(name.as_str(), "br" | "p" | "div" | "li" | "tr" | "h1" | "h2" | "h3") && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            (true, c) => tag.push(c),
            (false, c) => out.push(c),
        }
    }
    out.replace("&nbsp;", " ").replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").trim().to_string()
}

fn build_message(smtp: &SmtpSettings, mail: &Mail) -> ApiResult<Message> {
    // An address the server could not use anyway: Nest (nodemailer) reports it as an envelope error.
    let from: Mailbox = smtp.sender.parse().map_err(|_| send_failed("mail.rejected"))?;
    let to: Mailbox = mail.to.trim().parse().map_err(|_| send_failed("mail.rejected"))?;
    let builder = Message::builder().from(from).to(to).subject(mail.subject.clone());
    let message = match &mail.html {
        Some(html) => builder.multipart(MultiPart::alternative_plain_html(mail.text.clone(), html.clone())),
        None => builder.singlepart(SinglePart::builder().header(ContentType::TEXT_PLAIN).body(mail.text.clone())),
    };
    message.map_err(|_| send_failed("mail.sendFailed"))
}

/// Nest `createTransport`: port 465 is implicit TLS, otherwise STARTTLS is required if `starttls` is set, else plain.
fn transport(smtp: &SmtpSettings) -> Result<AsyncSmtpTransport<Tokio1Executor>, lettre::transport::smtp::Error> {
    let builder = if smtp.port == 465 {
        AsyncSmtpTransport::<Tokio1Executor>::relay(&smtp.host)?
    } else if smtp.starttls {
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&smtp.host)?
    } else {
        AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&smtp.host)
    };
    let builder = builder.port(smtp.port).timeout(Some(CONNECTION_TIMEOUT));
    let builder = if smtp.username.is_empty() {
        builder
    } else {
        builder.credentials(Credentials::new(smtp.username.clone(), smtp.password.clone()))
    };
    Ok(builder.build())
}

/// Error code of a failed delivery (Nest `mailErrorCode`).
pub fn error_code(error: &lettre::transport::smtp::Error) -> &'static str {
    let status = error.status().and_then(|code| code.to_string().parse::<u16>().ok());
    classify(status, error.is_tls(), error.is_timeout(), &error.to_string())
}

/// The decision of [`error_code`] on plain values: SMTP status, TLS flag, timeout flag and message.
pub fn classify(status: Option<u16>, tls: bool, timeout: bool, message: &str) -> &'static str {
    let lower = message.to_lowercase();
    if matches!(status, Some(535 | 534)) || lower.contains("authentication") {
        return "mail.authFailed";
    }
    if tls || lower.contains("certificate") || lower.contains("tls") || lower.contains("ssl") {
        return "mail.tlsFailed";
    }
    if status.is_some_and(|s| (550..=554).contains(&s)) {
        return "mail.rejected";
    }
    if timeout
        || ["connection", "connect", "timed out", "refused", "dns", "resolve", "lookup", "network"]
            .iter()
            .any(|needle| lower.contains(needle))
    {
        return "mail.connectionFailed";
    }
    "mail.sendFailed"
}

// ----- mails of the core -----

/// Nest `Impersonations.notify`: tells the user that an administrator logged in as them (setting
/// `security.notifyImpersonation`, default on). Failures (no SMTP settings, no address, server down) never stop the
/// impersonation; they are only logged.
pub async fn notify_impersonation(auth: &AuthState, target_id: Uuid, administrator: &str, reason: &str) {
    if let Err(error) = try_notify_impersonation(auth, target_id, administrator, reason).await {
        tracing::warn!(code = %error.body.code, "notifying about an impersonation failed");
    }
}

async fn try_notify_impersonation(auth: &AuthState, target_id: Uuid, administrator: &str, reason: &str) -> ApiResult<()> {
    let pool = &auth.db.pool;
    let security: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'security'")
        .fetch_optional(pool)
        .await?;
    if !SecuritySettings::from_value(security.as_ref()).notify_impersonation {
        return Ok(());
    }
    let target = sqlx::query(r#"select email, display_name, language from core."user" where id = $1"#)
        .bind(target_id)
        .fetch_optional(pool)
        .await?;
    let Some(target) = target else { return Ok(()) };
    let email: Option<String> = target.get("email");
    let Some(email) = email.filter(|e| !e.is_empty()) else { return Ok(()) };
    let brigade: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'brigade'")
        .fetch_optional(pool)
        .await?;
    let url = brigade
        .as_ref()
        .and_then(|b| b.get("publicUrl").and_then(Value::as_str))
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .or_else(|| auth.config.public_url.clone());
    let language: Option<String> = target.get("language");
    let mail = impersonation_mail(
        &email,
        &target.get::<String, _>("display_name"),
        language.as_deref() != Some("en"),
        administrator,
        reason,
        url.as_deref(),
    );
    send_mail(pool, &auth.config, &mail).await
}

fn impersonation_mail(to: &str, name: &str, german: bool, administrator: &str, reason: &str, url: Option<&str>) -> Mail {
    let profile = url.map(|u| format!("{}/profile", u.trim_end_matches('/')));
    let link = |text: &str| match &profile {
        Some(p) => format!("{text}: {p}"),
        None => format!("{text}."),
    };
    if german {
        Mail::text(
            to,
            "f.orga: Ein Administrator hat sich als Sie angemeldet",
            format!(
                "Hallo {name},\n\n{administrator} hat sich soeben in f.orga als Sie angemeldet („Anmelden als“), um Ihre Sicht zu prüfen.\nGrund: {reason}\n\n{}\nWenn Ihnen das unbekannt vorkommt, wenden Sie sich an den Kommandanten oder den Datenschutzbeauftragten.",
                link("Alle Anmeldungen als Sie sehen Sie in f.orga unter „Mein Profil“")
            ),
        )
    } else {
        Mail::text(
            to,
            "f.orga: An administrator logged in as you",
            format!(
                "Hello {name},\n\n{administrator} has just logged in to f.orga as you (“log in as”) to check your view.\nReason: {reason}\n\n{}\nIf this seems unfamiliar, contact the commander or the data protection officer.",
                link("You see all logins as you in f.orga under “My profile”")
            ),
        )
    }
}

// ----- memory transport (tests, demos) -----

static MEMORY: Mutex<Vec<Mail>> = Mutex::new(Vec::new());
static MEMORY_FAIL_WITH: Mutex<Option<String>> = Mutex::new(None);

/// Memory mail transport selected (`FORGA_MAIL_TRANSPORT=memory`): the mode of the integration tests.
pub fn memory_transport() -> bool {
    std::env::var("FORGA_MAIL_TRANSPORT").is_ok_and(|v| v == "memory")
}

fn memory_send(mail: &Mail) -> ApiResult<()> {
    if let Some(code) = MEMORY_FAIL_WITH.lock().ok().and_then(|c| c.clone()) {
        return Err(ForgaError::new(StatusCode::BAD_GATEWAY, code));
    }
    if let Ok(mut sent) = MEMORY.lock() {
        sent.push(mail.clone());
    }
    Ok(())
}

/// Mails collected by the memory transport.
pub fn memory_sent() -> Vec<Mail> {
    MEMORY.lock().map(|m| m.clone()).unwrap_or_default()
}

/// Memory transport: sending fails with this `mail.*` code while set (tests of the error handling).
pub fn memory_fail_with(code: Option<&str>) {
    if let Ok(mut fail) = MEMORY_FAIL_WITH.lock() {
        *fail = code.map(str::to_string);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn settings_need_host_and_sender() {
        let empty = SmtpSettings::from_value(&json!({}), None);
        assert!(!empty.is_configured());
        assert_eq!((empty.port, empty.starttls), (587, true));
        let host_only = SmtpSettings::from_value(&json!({ "host": "smtp.example" }), None);
        assert!(!host_only.is_configured());
        let full = SmtpSettings::from_value(
            &json!({ "host": " smtp.example ", "port": 465, "starttls": false, "username": "u", "password": "p", "sender": "f.orga <no-reply@example.org>" }),
            None,
        );
        assert!(full.is_configured());
        assert_eq!((full.host.as_str(), full.port, full.starttls, full.password.as_str()), ("smtp.example", 465, false, "p"));
    }

    #[test]
    fn encrypted_password_is_decrypted_or_empty() {
        let key = base64_key();
        let secret = server_key(Some(&key)).unwrap();
        let stored = format!("enc:{}", crate::crypto::encrypt_secret("geheim", &secret).unwrap());
        let value = json!({ "host": "h", "sender": "a@b.de", "password": stored });
        assert_eq!(SmtpSettings::from_value(&value, Some(&key)).password, "geheim");
        // Without the server key (or another one) the password is empty.
        assert_eq!(SmtpSettings::from_value(&value, None).password, "");
    }

    fn base64_key() -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode([7u8; 32])
    }

    #[test]
    fn error_codes_follow_nest() {
        assert_eq!(classify(Some(535), false, false, "Authentication failed"), "mail.authFailed");
        assert_eq!(classify(Some(534), false, false, "x"), "mail.authFailed");
        assert_eq!(classify(None, true, false, "invalid certificate"), "mail.tlsFailed");
        assert_eq!(classify(Some(550), false, false, "mailbox unavailable"), "mail.rejected");
        assert_eq!(classify(Some(554), false, false, "rejected"), "mail.rejected");
        assert_eq!(classify(None, false, true, "timed out"), "mail.connectionFailed");
        assert_eq!(classify(None, false, false, "Connection refused"), "mail.connectionFailed");
        assert_eq!(classify(Some(451), false, false, "try again"), "mail.sendFailed");
    }

    #[test]
    fn error_codes_name_what_to_fix_in_the_smtp_settings() {
        // The cases of the Nest spec as lettre reports them: SMTP status, TLS flag, timeout flag, message.
        assert_eq!(classify(Some(535), false, false, "Invalid login"), "mail.authFailed");
        assert_eq!(classify(None, false, false, "connect ECONNREFUSED"), "mail.connectionFailed");
        assert_eq!(classify(None, false, true, "Greeting never received"), "mail.connectionFailed");
        assert_eq!(classify(None, false, false, "self-signed certificate"), "mail.tlsFailed");
        assert_eq!(classify(Some(550), false, false, "Recipient rejected"), "mail.rejected");
        assert_eq!(classify(None, false, false, "something else"), "mail.sendFailed");
    }

    #[test]
    fn impersonation_mail_links_the_profile_when_the_url_is_known() {
        let de = impersonation_mail("a@b.de", "Erika", true, "Admin", "Support", Some("https://f.example/"));
        assert_eq!(de.subject, "f.orga: Ein Administrator hat sich als Sie angemeldet");
        assert!(de.text.contains("Mein Profil“: https://f.example/profile\n"));
        let en = impersonation_mail("a@b.de", "Erika", false, "Admin", "Support", None);
        assert!(en.text.contains("under “My profile”.\n"));
        assert!(en.text.starts_with("Hello Erika,"));
    }

    #[test]
    fn html_bodies_get_a_text_alternative() {
        assert!(looks_like_html("<p>Hallo</p>"));
        assert!(!looks_like_html("Hallo <Welt"));
        assert_eq!(html_to_text("<p>Hallo&nbsp;Welt</p><p>Zeile 2<br>3</p>"), "Hallo Welt\nZeile 2\n3");
    }

    #[test]
    fn message_needs_valid_addresses() {
        let smtp = SmtpSettings::from_value(&json!({ "host": "h", "sender": "f.orga <no-reply@example.org>" }), None);
        assert!(build_message(&smtp, &Mail::text("a@example.org", "Hi", "Text")).is_ok());
        assert!(build_message(&smtp, &Mail::text("a@example.org", "Hi", "Text").with_html("<p>Text</p>")).is_ok());
        let err = build_message(&smtp, &Mail::text("not an address", "Hi", "Text")).unwrap_err();
        assert_eq!((err.status, err.body.code.as_str()), (StatusCode::BAD_GATEWAY, "mail.rejected"));
    }
}

// ----- test outbox (only with the memory transport) -----

/// `GET /api/core/test-outbox`, `PUT /api/core/test-outbox/fail`: lets integration tests that run against this server
/// read the mails of the memory transport and make sending fail. Only added when `FORGA_MAIL_TRANSPORT=memory`.
pub fn test_outbox_routes<S: Clone + Send + Sync + 'static>() -> axum::Router<S> {
    use axum::routing::{get, put};
    use axum::Json;
    use serde_json::{json, Value};
    if !memory_transport() {
        return axum::Router::new();
    }
    axum::Router::new()
        .route(
            "/api/core/test-outbox",
            get(|| async {
                Json(Value::Array(
                    memory_sent()
                        .into_iter()
                        .map(|m| json!({ "to": m.to, "subject": m.subject, "text": m.text, "html": m.html }))
                        .collect(),
                ))
            }),
        )
        .route(
            "/api/core/test-events",
            get(|| async {
                Json(Value::Array(
                    crate::events::test_events().into_iter().map(|(name, payload)| json!({ "name": name, "payload": payload })).collect(),
                ))
            }),
        )
        .route(
            "/api/core/test-outbox/fail",
            put(|Json(body): Json<Value>| async move {
                memory_fail_with(body.get("code").and_then(Value::as_str));
                Json(json!({ "ok": true }))
            }),
        )
}

/// `POST /api/core/test-events` `{ name, payload }`: publishes a domain event on the bus of this server, so integration
/// tests can trigger the receivers of an event without going through the HTTP request that publishes it. Only added
/// when `FORGA_MAIL_TRANSPORT=memory`, like the test outbox.
pub fn test_event_routes(ctx: crate::events::EventContext) -> axum::Router {
    use axum::routing::post;
    use axum::Json;
    use serde_json::{json, Value};
    if !memory_transport() {
        return axum::Router::new();
    }
    axum::Router::new().route(
        "/api/core/test-events",
        post(move |Json(body): Json<Value>| {
            let ctx = ctx.clone();
            async move {
                let name = body.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
                let payload = body.get("payload").cloned().unwrap_or(Value::Null);
                let outcome = crate::events::publish(&ctx, &name, payload).await;
                Json(json!({ "handled": outcome.handled, "failed": outcome.failed }))
            }
        }),
    )
}
