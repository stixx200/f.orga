//! Weekly deadline digest (Nest `DigestService`, `DeadlineRegistry.forUser` and the e-mail text) for the job
//! `digest-weekly`.
//!
//! Deadlines are not stored: every module computes them from its data (`DeadlineProvider`). The Rust modules (and
//! core via [`crate::core_digest`]) register theirs with [`register_deadline_provider`]. With no providers the job
//! skips without writing `reminders.digest-sent` (so Nest can still own a full digest). Once at least one provider
//! is registered the pipeline is live — keep `FORGA_DIGEST_SCHEDULER=off` on Rust while Nest still sends (dual-run);
//! provider coverage matches Nest when core + every fach module that registers deadlines has been wired:
//!
//! 1. Settings section `reminders` (`enabled`, `weekday`, `hour`; defaults on / Monday / 07:00, Europe/Berlin) and the
//!    once-per-day guard (latest audit entry `reminders.digest-sent` with the same `asOf`).
//! 2. Users: active, not technical, `receive_digest`, with an e-mail address, and not yet mailed for this `asOf` in the
//!    last 7 days (audit `reminders.digest-mail`).
//! 3. Per user the deadlines of all permissions the roles grant (no step-up, like Nest's `load(..., true)`), within the
//!    lead time, dropping restricted persons and inactive modules; only those the user is responsible for.
//! 4. Text in the user's language, names replaced by counts per area according to `security.mailHealthWithoutNames` /
//!    `mailAllWithoutNames`, sent with [`crate::mail::send_mail`]; one audit entry per mail, and `digest-sent` only if no
//!    mail failed.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use chrono::{DateTime, Datelike, Duration, NaiveDate, Timelike, Utc};
use chrono_tz::Europe::Berlin;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::auth::AuthState;
use crate::config::Config;
use crate::db::Db;
use crate::mail::{self, Mail};

const SENT_ACTION: &str = "reminders.digest-sent";
const MAIL_ACTION: &str = "reminders.digest-mail";
const DUE_DAYS: i64 = 7;
/// Subjects whose ID is a person (Nest `PERSON_SUBJECTS`).
const PERSON_SUBJECTS: [&str; 2] = ["masterdata.person", "core.me"];

// ----- Deadlines -----

/// `LocalizedText`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    pub de: String,
    pub en: String,
}

impl Text {
    pub fn new(de: impl Into<String>, en: impl Into<String>) -> Self {
        Self { de: de.into(), en: en.into() }
    }

    fn get(&self, language: Language) -> &str {
        match language {
            Language::De => &self.de,
            Language::En => &self.en,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    De,
    En,
}

impl Language {
    pub fn parse(value: &str) -> Self {
        if value == "en" {
            Language::En
        } else {
            Language::De
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Upcoming,
    Due,
    Overdue,
}

/// A deadline as a module computes it from its current data (Nest `DeadlineInput`).
#[derive(Debug, Clone)]
pub struct DeadlineInput {
    /// Stable ID, unique per module, e.g. `probation-ends:<person-id>`.
    pub id: String,
    pub kind: String,
    pub title: Text,
    /// `{ type, id, label }`.
    pub subject_type: String,
    pub subject_id: String,
    pub subject_label: String,
    pub due_on: String,
    /// Days before `due_on` from which the deadline shows up.
    pub lead_days: i64,
    /// Departments of the subject; empty = only brigade-wide grants see it.
    pub department_ids: Vec<String>,
    /// Users with one of these permissions in one of the departments are responsible.
    pub permissions: Vec<String>,
    /// If set, only the users linked to one of these persons are responsible.
    pub person_ids: Option<Vec<String>>,
    /// Heading in the weekly e-mail.
    pub group: Option<Text>,
    /// Page of the app where the task is done (absolute route, e.g. `/equipment/items/<id>`).
    pub to: Option<String>,
    /// Says something about the health of the subject: the e-mail only counts it.
    pub health: bool,
    /// The person the deadline is about: dropped while the processing of the person is restricted (Art. 18).
    pub person_id: Option<String>,
    /// Holding the permission suffices, also while it waits for the step-up (Nest `held`).
    pub held: bool,
}

/// A deadline of a user (Nest `Deadline`, the parts the e-mail uses).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deadline {
    pub id: String,
    pub module: String,
    pub title: Text,
    pub subject_label: String,
    pub due_on: String,
    pub stage: Stage,
    pub group: Option<Text>,
    pub health: bool,
}

type ProviderFuture = Pin<Box<dyn Future<Output = anyhow::Result<Vec<DeadlineInput>>> + Send>>;
type Provider = Arc<dyn Fn(Db, String) -> ProviderFuture + Send + Sync>;

struct Registered {
    /// Unique key (Nest may register several providers per module, e.g. masterdata membership + driver licences).
    name: &'static str,
    /// Module id for inactive-module filtering and [`area_name`] (like Nest `DeadlineProvider.module`).
    module: &'static str,
    provider: Provider,
}

fn providers() -> &'static RwLock<Vec<Registered>> {
    static PROVIDERS: OnceLock<RwLock<Vec<Registered>>> = OnceLock::new();
    PROVIDERS.get_or_init(Default::default)
}

/// Registers a deadline provider (Nest `DeadlineRegistry.register`).
///
/// `module` is the area id (`area_name`, inactive-module filter). `name` must be unique across the process (like
/// [`crate::events::EventBus::subscribe`]); registering the same name again is ignored so `register_*` may run
/// repeatedly. Several providers may share one `module`.
pub fn register_deadline_provider<F, Fut>(module: &'static str, name: &'static str, deadlines: F)
where
    F: Fn(Db, String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<Vec<DeadlineInput>>> + Send + 'static,
{
    if let Ok(mut list) = providers().write() {
        if list.iter().any(|r| r.name == name) {
            return;
        }
        list.push(Registered {
            name,
            module,
            provider: Arc::new(move |db, as_of| Box::pin(deadlines(db, as_of))),
        });
    }
}

/// Module ids that registered at least one deadline provider (duplicates possible when several share a module).
pub fn provider_modules() -> Vec<&'static str> {
    providers().read().map(|l| l.iter().map(|r| r.module).collect()).unwrap_or_default()
}

fn add_days(date: &str, days: i64) -> String {
    NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.checked_add_signed(Duration::days(days)))
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| date.to_string())
}

/// Nest `stageOf`.
pub fn stage_of(due_on: &str, as_of: &str) -> Stage {
    if due_on < as_of {
        Stage::Overdue
    } else if due_on <= add_days(as_of, DUE_DAYS).as_str() {
        Stage::Due
    } else {
        Stage::Upcoming
    }
}

/// What the roles of a user grant (`permission → "brigade" | [departmentId]`) and the linked person.
#[derive(Debug, Clone, Default)]
pub struct UserScope {
    /// Nest `can` / `grant`: effective grants after step-up.
    pub permissions: HashMap<String, Value>,
    /// Nest `holds` / `heldGrant`: effective + locked (waiting for step-up).
    pub held_permissions: HashMap<String, Value>,
    pub person_id: Option<String>,
}

impl UserScope {
    /// Digest path: no session step-up — held and effective are the same (Nest `load(..., true)`).
    pub fn from_held(permissions: HashMap<String, Value>, person_id: Option<String>) -> Self {
        Self {
            held_permissions: permissions.clone(),
            permissions,
            person_id,
        }
    }

    /// Session tasks: effective grants plus locked ones for Nest `held` deadlines.
    pub fn from_session(
        permissions: HashMap<String, Value>,
        locked: HashMap<String, Value>,
        person_id: Option<String>,
    ) -> Self {
        let mut held_permissions = permissions.clone();
        for (key, grant) in locked {
            held_permissions.entry(key).or_insert(grant);
        }
        Self {
            permissions,
            held_permissions,
            person_id,
        }
    }

    fn brigade(map: &HashMap<String, Value>, permission: &str) -> bool {
        matches!(map.get(permission), Some(Value::String(s)) if s == "brigade")
    }

    fn in_department(map: &HashMap<String, Value>, permission: &str, department_id: &str) -> bool {
        match map.get(permission) {
            Some(Value::String(s)) => s == "brigade",
            Some(Value::Array(items)) => items.iter().any(|d| d.as_str() == Some(department_id)),
            _ => false,
        }
    }

    /// Nest `can` / `holds` / `grant`: in one of the departments, or brigade-wide without departments.
    fn permits(&self, permission: &str, department_ids: &[String], held: bool) -> bool {
        let map = if held { &self.held_permissions } else { &self.permissions };
        if department_ids.is_empty() {
            Self::brigade(map, permission)
        } else {
            department_ids.iter().any(|d| Self::in_department(map, permission, d))
        }
    }
}

/// Nest `DeadlineRegistry.forUser`: the deadlines the user is responsible for, already within their lead time,
/// earliest first. `batches`: inputs per module; inactive modules are left out by the caller's `inactive`.
pub fn deadlines_for_user(
    batches: &[(String, Vec<DeadlineInput>)],
    user: &UserScope,
    as_of: &str,
    restricted: &HashSet<String>,
    inactive: &HashSet<String>,
) -> Vec<Deadline> {
    let mut result = Vec::new();
    for (module, inputs) in batches {
        // Inactive modules have no tasks.
        if inactive.contains(module) {
            continue;
        }
        for input in inputs {
            let person_id = input
                .person_id
                .clone()
                .or_else(|| PERSON_SUBJECTS.contains(&input.subject_type.as_str()).then(|| input.subject_id.clone()));
            if person_id.is_some_and(|p| restricted.contains(&p)) {
                continue;
            }
            if add_days(&input.due_on, -input.lead_days).as_str() > as_of {
                continue;
            }
            let permitted = input
                .permissions
                .iter()
                .any(|p| user.permits(p, &input.department_ids, input.held));
            let responsible = permitted
                && input
                    .person_ids
                    .as_ref()
                    .map_or(true, |ids| user.person_id.as_ref().is_some_and(|me| ids.contains(me)));
            if !responsible {
                continue;
            }
            result.push(Deadline {
                id: format!("{module}.{}", input.id),
                module: module.clone(),
                title: input.title.clone(),
                subject_label: input.subject_label.clone(),
                due_on: input.due_on.clone(),
                stage: stage_of(&input.due_on, as_of),
                group: input.group.clone(),
                health: input.health,
            });
        }
    }
    result.sort_by(|a, b| a.due_on.cmp(&b.due_on).then_with(|| a.id.cmp(&b.id)));
    result
}

// ----- E-mail text -----

/// `security.mailHealthWithoutNames` / `mailAllWithoutNames`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailPrivacy {
    pub health_without_names: bool,
    pub all_without_names: bool,
}

impl Default for MailPrivacy {
    fn default() -> Self {
        Self { health_without_names: true, all_without_names: false }
    }
}

impl MailPrivacy {
    pub fn from_value(value: Option<&Value>) -> Self {
        let flag = |name: &str, default: bool| value.and_then(|v| v.get(name)).and_then(Value::as_bool).unwrap_or(default);
        Self { health_without_names: flag("mailHealthWithoutNames", true), all_without_names: flag("mailAllWithoutNames", false) }
    }
}

/// Name of the area of a deadline in the e-mail: the module's name (Nest manifests; `core` = administration).
pub fn area_name(module: &str, language: Language) -> String {
    let (de, en) = match module {
        "core" => ("Verwaltung", "Administration"),
        "masterdata" => ("Stammdaten", "Master data"),
        "incidents" => ("Einsatzberichte", "Incident reports"),
        "training" => ("Dienste", "Services"),
        "respiratory-protection" => ("Atemschutz", "Respiratory protection"),
        "compensation" => ("Entschädigungen", "Compensation"),
        "equipment" => ("Geräte", "Equipment"),
        "cost-recovery" => ("Kostenersatz", "Cost recovery"),
        "promotions" => ("Beförderungen", "Promotions"),
        "clothing" => ("Kleiderkammer", "Clothing store"),
        "duty-officer" => ("Einsatzleiter vom Dienst", "Duty officer"),
        "info-terminal" => ("Infoterminal", "Info terminal"),
        "mp-feuer" => ("MP-Feuer", "MP-Feuer"),
        "backup" => ("Datensicherung", "Backup"),
        "mcp" => ("MCP-Server", "MCP server"),
        "privacy" => ("Datenschutz", "Data protection"),
        "personal" => ("Persönlicher Zugang", "Personal access"),
        other => return other.to_string(),
    };
    match language {
        Language::De => de.to_string(),
        Language::En => en.to_string(),
    }
}

fn format_date(date: &str, language: Language) -> String {
    let parts: Vec<&str> = date.split('-').collect();
    match (language, parts.as_slice()) {
        (Language::De, [y, m, d]) => format!("{d}.{m}.{y}"),
        _ => date.to_string(),
    }
}

fn stage_text(stage: Stage, language: Language) -> &'static str {
    match (language, stage) {
        (Language::De, Stage::Overdue) => "überfällig",
        (Language::De, Stage::Due) => "fällig",
        (Language::De, Stage::Upcoming) => "bald fällig",
        (Language::En, Stage::Overdue) => "overdue",
        (Language::En, Stage::Due) => "due",
        (Language::En, Stage::Upcoming) => "upcoming",
    }
}

/// "3 Fristen im Bereich Atemschutz, davon 1 überfällig – in f.orga ansehen".
fn counted(n: usize, area: &str, overdue: usize, language: Language) -> String {
    match language {
        Language::De => format!(
            "{n} {} im Bereich {area}{} – in f.orga ansehen",
            if n == 1 { "Frist" } else { "Fristen" },
            if overdue > 0 { format!(", davon {overdue} überfällig") } else { String::new() }
        ),
        Language::En => format!(
            "{n} {} in {area}{} – see f.orga",
            if n == 1 { "deadline" } else { "deadlines" },
            if overdue > 0 { format!(", {overdue} of them overdue") } else { String::new() }
        ),
    }
}

/// Sort key approximating `localeCompare` for headings: case-insensitive, umlauts next to their base letter.
fn heading_key(text: &str) -> String {
    text.chars()
        .flat_map(|c| match c {
            'ä' | 'Ä' => vec!['a'],
            'ö' | 'Ö' => vec!['o'],
            'ü' | 'Ü' => vec!['u'],
            'ß' => vec!['s', 's'],
            c => c.to_lowercase().collect(),
        })
        .collect()
}

/// Nest `DigestService.compose`: subject and text. Deadlines with a health reference (`mailHealthWithoutNames`) or all of
/// them (`mailAllWithoutNames`) appear only as counts per area, the rest one per line; deadlines with a group follow
/// under their heading. `link`: public address of the installation (only used if it is an http(s) URL).
pub fn compose(name: &str, language: Language, deadlines: &[Deadline], privacy: MailPrivacy, link: &str) -> (String, String) {
    let anonymous = |d: &Deadline| privacy.all_without_names || (privacy.health_without_names && d.health);
    let named: Vec<&Deadline> = deadlines.iter().filter(|d| !anonymous(d)).collect();
    // Counts per module in the order the modules first appear.
    let mut counted_modules: Vec<(&str, Vec<&Deadline>)> = Vec::new();
    for d in deadlines.iter().filter(|d| anonymous(d)) {
        match counted_modules.iter_mut().find(|(m, _)| *m == d.module) {
            Some((_, list)) => list.push(d),
            None => counted_modules.push((d.module.as_str(), vec![d])),
        }
    }
    let counts: Vec<String> = counted_modules
        .iter()
        .map(|(module, list)| {
            let overdue = list.iter().filter(|d| d.stage == Stage::Overdue).count();
            format!("- {}", counted(list.len(), &area_name(module, language), overdue, language))
        })
        .collect();
    let line = |d: &Deadline, indent: &str| {
        format!(
            "{indent}- {} ({}): {} – {}",
            format_date(&d.due_on, language),
            stage_text(d.stage, language),
            d.title.get(language),
            d.subject_label
        )
    };
    let mut groups: Vec<(String, Vec<&Deadline>)> = Vec::new();
    for d in named.iter().filter(|d| d.group.is_some()) {
        let heading = d.group.as_ref().map(|g| g.get(language).to_string()).unwrap_or_default();
        match groups.iter_mut().find(|(h, _)| *h == heading) {
            Some((_, list)) => list.push(d),
            None => groups.push((heading, vec![d])),
        }
    }
    groups.sort_by(|(a, _), (b, _)| heading_key(a).cmp(&heading_key(b)).then_with(|| a.cmp(b)));

    let (greeting, intro, footer) = match language {
        Language::De => ("Hallo", "folgende Fristen betreffen Sie:", "Diese E-Mail kommt wöchentlich. Abbestellen im Benutzerprofil."),
        Language::En => ("Hello", "the following deadlines concern you:", "This e-mail is sent weekly. Unsubscribe in your user profile."),
    };
    let subject = match language {
        Language::De => format!("f.orga: {} Frist(en)", deadlines.len()),
        Language::En => format!("f.orga: {} deadline(s)", deadlines.len()),
    };
    let mut lines: Vec<String> = vec![format!("{greeting} {name},"), String::new(), intro.to_string(), String::new()];
    lines.extend(named.iter().filter(|d| d.group.is_none()).map(|d| line(d, "")));
    let has_counts = !counts.is_empty();
    lines.extend(counts);
    if has_counts && (link.starts_with("http://") || link.starts_with("https://")) {
        // Nest strips a trailing slash from the public URL before compose, then appends `/` here.
        lines.push(format!("  {}/", link.trim_end_matches('/')));
    }
    for (heading, list) in groups {
        lines.push(String::new());
        lines.push(format!("{heading}:"));
        lines.extend(list.iter().map(|d| line(d, "  ")));
    }
    lines.push(String::new());
    lines.push(footer.to_string());
    (subject, lines.join("\n"))
}

// ----- Schedule -----

/// Local date, ISO weekday (1 = Monday) and hour in Europe/Berlin.
pub fn berlin_now(now: DateTime<Utc>) -> (String, u32, u32) {
    let local = now.with_timezone(&Berlin);
    (local.format("%Y-%m-%d").to_string(), local.weekday().number_from_monday(), local.hour())
}

/// Settings section `reminders` with the defaults of `ReminderSettings` (on, Monday, 07:00).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReminderSettings {
    pub enabled: bool,
    pub weekday: u32,
    pub hour: u32,
}

impl ReminderSettings {
    pub fn from_value(value: Option<&Value>) -> Self {
        let number = |name: &str, default: u32, min: u64, max: u64| {
            value
                .and_then(|v| v.get(name))
                .and_then(Value::as_u64)
                .filter(|n| (min..=max).contains(n))
                .map_or(default, |n| n as u32)
        };
        Self {
            enabled: value.and_then(|v| v.get("enabled")).and_then(Value::as_bool).unwrap_or(true),
            weekday: number("weekday", 1, 1, 7),
            hour: number("hour", 7, 0, 23),
        }
    }

    /// The digest goes out on the configured weekday from the configured hour.
    pub fn is_due(&self, weekday: u32, hour: u32) -> bool {
        self.enabled && weekday == self.weekday && hour >= self.hour
    }
}

// ----- Sending -----

/// What a run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// No module registered deadlines (see the module comment): nothing was sent and nothing recorded.
    NoProviders,
    Disabled,
    NotYet,
    AlreadySent,
    Sent { sent: usize, failed: usize },
}

impl Outcome {
    pub fn summary(&self) -> String {
        match self {
            Outcome::NoProviders => "digest skipped: no deadline providers registered in the Rust server (Nest owns the digest)".into(),
            Outcome::Disabled => "digest disabled in the settings".into(),
            Outcome::NotYet => "digest not due (weekday / hour)".into(),
            Outcome::AlreadySent => "digest already sent today".into(),
            Outcome::Sent { sent, failed } => format!("digest: {sent} e-mail(s) sent, {failed} failed"),
        }
    }
}

async fn section(db: &Db, name: &str) -> Result<Option<Value>, sqlx::Error> {
    sqlx::query_scalar("select value from core.setting where section = $1").bind(name).fetch_optional(&db.pool).await
}

async fn audit(db: &Db, action: &str, details: Value) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
           values ($1, now(), null, null, $2, $3)"#,
    )
    .bind(Uuid::now_v7())
    .bind(action)
    .bind(details)
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Body of the job `digest-weekly` (hourly check): the summary line for the job state.
pub async fn run(ctx: crate::jobs::JobContext) -> anyhow::Result<String> {
    Ok(send_if_scheduled(&ctx.db, &ctx.config, Utc::now()).await?.summary())
}

/// Nest `sendIfScheduled`: once per day, on the configured weekday from the configured hour.
pub async fn send_if_scheduled(db: &Db, config: &Arc<Config>, now: DateTime<Utc>) -> anyhow::Result<Outcome> {
    if provider_modules().is_empty() {
        return Ok(Outcome::NoProviders);
    }
    let settings = ReminderSettings::from_value(section(db, "reminders").await?.as_ref());
    if !settings.enabled {
        return Ok(Outcome::Disabled);
    }
    let (date, weekday, hour) = berlin_now(now);
    if !settings.is_due(weekday, hour) {
        return Ok(Outcome::NotYet);
    }
    let last: Option<String> = sqlx::query_scalar::<_, Option<String>>(
        r#"select details->>'asOf' from core.audit where action = $1 order by "timestamp" desc limit 1"#,
    )
    .bind(SENT_ACTION)
    .fetch_optional(&db.pool)
    .await?
    .flatten();
    if last.as_deref() == Some(date.as_str()) {
        return Ok(Outcome::AlreadySent);
    }
    send(db, config, &date, false).await
}

/// Deadline inputs of all registered providers for `as_of` (inactive modules skipped by the caller).
pub async fn deadline_batches(
    db: &Db,
    as_of: &str,
    inactive: &HashSet<String>,
) -> anyhow::Result<Vec<(String, Vec<DeadlineInput>)>> {
    let mut batches: Vec<(String, Vec<DeadlineInput>)> = Vec::new();
    let registered: Vec<(String, &'static str, Provider)> = providers()
        .read()
        .map(|l| l.iter().map(|r| (r.name.to_string(), r.module, r.provider.clone())).collect())
        .unwrap_or_default();
    for (_name, module, provider) in registered {
        if inactive.contains(module) {
            continue;
        }
        batches.push((module.to_string(), provider(db.clone(), as_of.to_string()).await?));
    }
    Ok(batches)
}

/// Nest `send`: every e-mail is recorded, so a retry after a failure (e.g. the mail server rejecting one address) does
/// not send it twice; the digest counts as sent only when no e-mail failed.
pub async fn send(db: &Db, config: &Arc<Config>, as_of: &str, resend: bool) -> anyhow::Result<Outcome> {
    let users = sqlx::query(
        r#"select id, display_name, email, language, person_id from core."user"
           where active = true and technical = false and receive_digest = true and email is not null"#,
    )
    .fetch_all(&db.pool)
    .await?;
    let already: HashSet<String> = sqlx::query_scalar::<_, Option<String>>(
        r#"select details->>'userId' from core.audit
           where action = $1 and "timestamp" >= now() - interval '7 days' and details->>'asOf' = $2"#,
    )
    .bind(MAIL_ACTION)
    .bind(as_of)
    .fetch_all(&db.pool)
    .await?
    .into_iter()
    .flatten()
    .collect();
    let privacy = MailPrivacy::from_value(section(db, "security").await?.as_ref());
    let brigade = section(db, "brigade").await?;
    let link = brigade
        .as_ref()
        .and_then(|b| b.get("publicUrl"))
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .or_else(|| config.public_url.clone())
        .unwrap_or_default()
        .trim_end_matches('/')
        .to_string();
    let restricted = crate::privacy::restricted_ids(&db.pool, None).await?;
    let inactive: HashSet<String> =
        sqlx::query_scalar::<_, String>("select id from core.module where active = false").fetch_all(&db.pool).await?.into_iter().collect();
    // The providers compute the same deadlines for every user; only the filter differs.
    let batches = deadline_batches(db, as_of, &inactive).await?;
    let auth = AuthState { db: db.clone(), config: config.clone() };
    let (mut sent, mut failed) = (0usize, 0usize);
    for row in users {
        let user_id: Uuid = row.get("id");
        if already.contains(&user_id.to_string()) && !resend {
            continue;
        }
        // The weekly e-mail lists all deadlines of the user's permissions, as before the step-up existed (no session).
        let scope = UserScope::from_held(
            auth.held_permissions(user_id).await.map_err(|e| anyhow::anyhow!("{}", e.body.code))?,
            row.get("person_id"),
        );
        let deadlines = deadlines_for_user(&batches, &scope, as_of, &restricted, &inactive);
        let Some(email) = row.get::<Option<String>, _>("email") else { continue };
        if deadlines.is_empty() {
            continue;
        }
        let language = Language::parse(&row.get::<String, _>("language"));
        let (subject, text) = compose(&row.get::<String, _>("display_name"), language, &deadlines, privacy, &link);
        match mail::send_mail(&db.pool, config, &Mail::text(email, subject, text)).await {
            Ok(()) => {
                audit(db, MAIL_ACTION, json!({ "asOf": as_of, "userId": user_id.to_string() })).await?;
                sent += 1;
            }
            Err(error) => {
                failed += 1;
                tracing::error!(job = "digest-weekly", %user_id, "digest to user failed: {error:?}");
            }
        }
    }
    if failed == 0 {
        audit(db, SENT_ACTION, json!({ "asOf": as_of, "sent": sent })).await?;
    }
    Ok(Outcome::Sent { sent, failed })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn input(id: &str, due_on: &str) -> DeadlineInput {
        DeadlineInput {
            id: id.into(),
            kind: "k".into(),
            title: Text::new("Titel", "Title"),
            subject_type: "masterdata.person".into(),
            subject_id: "p1".into(),
            subject_label: "Muster, Max".into(),
            due_on: due_on.into(),
            lead_days: 14,
            department_ids: vec!["d1".into()],
            permissions: vec!["respiratory-protection.evidence".into()],
            person_ids: None,
            group: None,
            to: None,
            health: false,
            person_id: None,
            held: false,
        }
    }

    fn user(permission: &str, grant: Value) -> UserScope {
        UserScope::from_held(HashMap::from([(permission.to_string(), grant)]), Some("me".into()))
    }

    fn batch(inputs: Vec<DeadlineInput>) -> Vec<(String, Vec<DeadlineInput>)> {
        vec![("respiratory-protection".to_string(), inputs)]
    }

    #[test]
    fn stages_of_a_deadline() {
        assert_eq!(stage_of("2026-11-24", "2026-11-25"), Stage::Overdue);
        assert_eq!(stage_of("2026-11-25", "2026-11-25"), Stage::Due);
        assert_eq!(stage_of("2026-12-02", "2026-11-25"), Stage::Due);
        assert_eq!(stage_of("2026-12-03", "2026-11-25"), Stage::Upcoming);
    }

    #[test]
    fn user_sees_only_deadlines_within_lead_time_and_permission() {
        let inputs = vec![input("a", "2026-12-01"), input("b", "2027-03-01")];
        let none = HashSet::new();
        let by_department = user("respiratory-protection.evidence", json!(["d1"]));
        let found = deadlines_for_user(&batch(inputs.clone()), &by_department, "2026-11-25", &none, &none);
        assert_eq!(found.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(), ["respiratory-protection.a"]);
        // other department, other permission
        assert!(deadlines_for_user(&batch(inputs.clone()), &user("respiratory-protection.evidence", json!(["d2"])), "2026-11-25", &none, &none).is_empty());
        assert!(deadlines_for_user(&batch(inputs.clone()), &user("respiratory-protection.read", json!("brigade")), "2026-11-25", &none, &none).is_empty());
        // brigade grant covers every department
        assert_eq!(deadlines_for_user(&batch(inputs), &user("respiratory-protection.evidence", json!("brigade")), "2026-11-25", &none, &none).len(), 1);
    }

    #[test]
    fn held_deadlines_count_locked_permissions() {
        let mut open = input("a", "2026-12-01");
        open.department_ids.clear();
        open.permissions = vec!["privacy.manage".into()];
        open.held = true;
        let none = HashSet::new();
        let batches = batch(vec![open.clone()]);
        let waiting = UserScope {
            permissions: HashMap::new(),
            held_permissions: HashMap::from([("privacy.manage".into(), json!("brigade"))]),
            person_id: Some("me".into()),
        };
        assert_eq!(deadlines_for_user(&batches, &waiting, "2026-11-25", &none, &none).len(), 1);
        open.held = false;
        let batches = batch(vec![open]);
        assert!(deadlines_for_user(&batches, &waiting, "2026-11-25", &none, &none).is_empty());
    }

    #[test]
    fn deadlines_without_department_need_a_brigade_grant() {
        let mut open = input("a", "2026-12-01");
        open.department_ids.clear();
        let none = HashSet::new();
        let batches = batch(vec![open]);
        assert!(deadlines_for_user(&batches, &user("respiratory-protection.evidence", json!(["d1"])), "2026-11-25", &none, &none).is_empty());
        assert_eq!(deadlines_for_user(&batches, &user("respiratory-protection.evidence", json!("brigade")), "2026-11-25", &none, &none).len(), 1);
    }

    #[test]
    fn deadlines_about_restricted_persons_are_dropped_by_subject_type_and_person_id() {
        let admin = user("masterdata.persons.write", json!("brigade"));
        let restricted = HashSet::from(["p1".to_string()]);
        let none = HashSet::new();
        let about = |subject_type: &str, subject_id: &str, person_id: Option<&str>| {
            let mut deadline = input("review:1", "2026-12-01");
            deadline.permissions = vec!["masterdata.persons.write".into()];
            deadline.department_ids.clear();
            deadline.subject_type = subject_type.into();
            deadline.subject_id = subject_id.into();
            deadline.person_id = person_id.map(str::to_string);
            batch(vec![deadline])
        };
        let found = |batches: &Vec<(String, Vec<DeadlineInput>)>, restricted: &HashSet<String>| deadlines_for_user(batches, &admin, "2026-11-25", restricted, &none).len();
        assert_eq!(found(&about("masterdata.person", "p1", None), &restricted), 0);
        assert_eq!(found(&about("core.me", "p1", None), &restricted), 0);
        assert_eq!(found(&about("compensation.item", "i1", Some("p1")), &restricted), 0);
        assert_eq!(found(&about("masterdata.person", "p2", None), &restricted), 1);
        // Nobody is restricted while the restrictions do not apply (module `privacy` inactive): the caller passes none.
        assert_eq!(found(&about("masterdata.person", "p1", None), &none), 1);
    }

    #[test]
    fn users_with_any_of_several_permissions_are_responsible_each_deadline_once() {
        let mut shared = input("review:1", "2026-12-01");
        shared.permissions = vec!["incidents.reports.release".into(), "incidents.reports.review".into()];
        shared.department_ids = vec!["a".into()];
        let batches = batch(vec![shared]);
        let none = HashSet::new();
        let scope = |grants: &[(&str, Value)]| UserScope::from_held(grants.iter().map(|(p, g)| (p.to_string(), g.clone())).collect(), None);
        let count = |user: &UserScope| deadlines_for_user(&batches, user, "2026-11-25", &none, &none).len();
        assert_eq!(count(&scope(&[("incidents.reports.release", json!("brigade"))])), 1);
        assert_eq!(count(&scope(&[("incidents.reports.review", json!(["a"]))])), 1);
        assert_eq!(count(&scope(&[("incidents.reports.release", json!("brigade")), ("incidents.reports.review", json!("brigade"))])), 1);
        assert_eq!(count(&scope(&[("incidents.reports.review", json!(["b"]))])), 0);
    }

    #[test]
    fn restricted_persons_inactive_modules_and_personal_deadlines_are_filtered() {
        let granted = user("respiratory-protection.evidence", json!("brigade"));
        let none = HashSet::new();
        let restricted = HashSet::from(["p1".to_string()]);
        let batches = batch(vec![input("a", "2026-12-01")]);
        assert!(deadlines_for_user(&batches, &granted, "2026-11-25", &restricted, &none).is_empty());
        let inactive = HashSet::from(["respiratory-protection".to_string()]);
        assert!(deadlines_for_user(&batches, &granted, "2026-11-25", &none, &inactive).is_empty());
        // only the linked person is responsible
        let mut own = input("a", "2026-12-01");
        own.person_ids = Some(vec!["someone-else".into()]);
        assert!(deadlines_for_user(&batch(vec![own.clone()]), &granted, "2026-11-25", &none, &none).is_empty());
        own.person_ids = Some(vec!["me".into()]);
        assert_eq!(deadlines_for_user(&batch(vec![own]), &granted, "2026-11-25", &none, &none).len(), 1);
    }

    fn deadline(module: &str, due_on: &str, stage: Stage, health: bool, group: Option<Text>) -> Deadline {
        Deadline {
            id: format!("{module}.x"),
            module: module.into(),
            title: Text::new("Untersuchung", "Examination"),
            subject_label: "Muster, Max".into(),
            due_on: due_on.into(),
            stage,
            group,
            health,
        }
    }

    #[test]
    fn health_deadlines_are_only_counted() {
        let list = vec![
            deadline("respiratory-protection", "2026-11-20", Stage::Overdue, true, None),
            deadline("respiratory-protection", "2026-11-28", Stage::Due, true, None),
            deadline("masterdata", "2026-12-01", Stage::Due, false, None),
        ];
        let (subject, text) = compose("Anna", Language::De, &list, MailPrivacy::default(), "https://forga.example/");
        assert_eq!(subject, "f.orga: 3 Frist(en)");
        assert!(text.starts_with("Hallo Anna,\n\nfolgende Fristen betreffen Sie:\n\n"));
        assert!(text.contains("- 01.12.2026 (fällig): Untersuchung – Muster, Max"));
        assert!(text.contains("- 2 Fristen im Bereich Atemschutz, davon 1 überfällig – in f.orga ansehen\n  https://forga.example/\n"));
        assert!(!text.contains("20.11.2026"));
        assert!(text.ends_with("Diese E-Mail kommt wöchentlich. Abbestellen im Benutzerprofil."));
    }

    #[test]
    fn english_text_and_everything_without_names() {
        let list = vec![deadline("masterdata", "2026-12-01", Stage::Due, false, None)];
        let privacy = MailPrivacy { health_without_names: true, all_without_names: true };
        let (subject, text) = compose("Anna", Language::En, &list, privacy, "");
        assert_eq!(subject, "f.orga: 1 deadline(s)");
        assert!(text.contains("- 1 deadline in Master data – see f.orga"));
        // no usable link: no extra line
        assert!(!text.contains("http"));
        assert!(!text.contains("Muster"));
    }

    #[test]
    fn grouped_deadlines_follow_under_their_heading() {
        let list = vec![
            deadline("equipment", "2026-12-01", Stage::Due, false, Some(Text::new("Zelte", "Tents"))),
            deadline("equipment", "2026-12-02", Stage::Due, false, Some(Text::new("Äxte", "Axes"))),
            deadline("equipment", "2026-12-03", Stage::Due, false, None),
        ];
        let (_, text) = compose("A", Language::De, &list, MailPrivacy::default(), "");
        let axes = text.find("Äxte:").unwrap();
        let tents = text.find("Zelte:").unwrap();
        assert!(axes < tents);
        assert!(text.contains("\n\nÄxte:\n  - 02.12.2026 (fällig)"));
        // the ungrouped line comes before the groups
        assert!(text.find("03.12.2026").unwrap() < axes);
    }

    #[test]
    fn reminder_settings_defaults_and_due_time() {
        let defaults = ReminderSettings::from_value(None);
        assert_eq!(defaults, ReminderSettings { enabled: true, weekday: 1, hour: 7 });
        let set = ReminderSettings::from_value(Some(&json!({ "weekday": 3, "hour": 6 })));
        assert!(set.is_due(3, 6) && set.is_due(3, 20));
        assert!(!set.is_due(3, 5) && !set.is_due(2, 8));
        // invalid fields fall back to their default
        assert_eq!(ReminderSettings::from_value(Some(&json!({ "weekday": 9, "hour": 30 }))), defaults);
        assert!(!ReminderSettings::from_value(Some(&json!({ "enabled": false }))).is_due(1, 8));
    }

    #[test]
    fn berlin_time_is_used_for_the_schedule() {
        // 2026-11-23 is a Monday; 06:30 UTC = 07:30 CET
        let (date, weekday, hour) = berlin_now(Utc.with_ymd_and_hms(2026, 11, 23, 6, 30, 0).unwrap());
        assert_eq!((date.as_str(), weekday, hour), ("2026-11-23", 1, 7));
        // 23:30 UTC on Sunday is already Monday in Berlin
        let (date, weekday, _) = berlin_now(Utc.with_ymd_and_hms(2026, 11, 22, 23, 30, 0).unwrap());
        assert_eq!((date.as_str(), weekday), ("2026-11-23", 1));
    }
}
