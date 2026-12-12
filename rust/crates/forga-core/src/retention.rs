//! Retention run (Nest `RetentionService.run`) and category execution for the daily job `retention-daily`.
//! HTTP for the list „Aussonderung“ lives in [`crate::retention_http`].
//!
//! Nest builds the plan from a registry the modules fill at startup (`RetentionRegistry`). Rust defines the Nest
//! categories here (including subtypes and cross-module `blockedBy` / dependents for incidents and training).
//!
//! Ported like Nest:
//! * Settings section `retention`, default rule, period `now - years`, `actions` check, `atLeastAs` for person-core.
//! * Subtype rules (`incidents.incidents:special`, `training.sessions:<type>`), `referencedBy` warnings.
//! * Direct rules with bulk vs cases in `core.retention_case` (with history; hidden labels stay out).
//! * Dependents: open cost notices / kept payouts block incident or session delete; offense rows go with the incident.
//! * Stale due cases removed; technical rules (`core.imports`, rate-limits, mp-feuer rows/messages).
//! * Audit `retention.retention-applied` when something changed.
//!
//! ZIP offer export (Nest `RetentionExport`): list PDF, CSV, JSON and per-record PDF + attachments.
//! Vehicle `blockedBy` uses organization references (`retention.referenced`).

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::history::{self, HistoryActor};
use crate::validate::berlin_today;

/// Nest categories the Rust run still skips (none left for the registry categories).
pub const UNPORTED_CATEGORIES: &[&str] = &[];

/// Records per call, so a large backlog does not load everything at once (Nest `CHUNK`).
const CHUNK: usize = 200;
/// Statuses of a case that is still being worked on (Nest `OPEN`).
const OPEN: [&str; 5] = ["due", "offered", "accepted", "destroyed", "deferred"];
const ACTIONS: [&str; 4] = ["offer-archive", "anonymize", "delete", "none"];
const ANONYMIZED_NAME: &str = "N. N.";
const RESTORE_PREFIX: &str = "restore:";
const HISTORY_ENTITY: &str = "core.retention_case";

// ----- Rules -----

/// Nest `RetentionRule` (after the zod defaults).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub years: Option<i64>,
    pub action: String,
    pub after_decision: Option<String>,
    pub special_case: bool,
}

impl Rule {
    pub fn none() -> Self {
        Self { years: None, action: "none".into(), after_decision: None, special_case: false }
    }

    /// A stored rule; fields that do not fit the schema fall back to their default, an `offer-archive` without
    /// `afterDecision` is invalid and counts as no rule.
    pub fn from_value(value: &Value) -> Self {
        let years = value.get("years").and_then(Value::as_i64).filter(|y| (1..=100).contains(y));
        let action = value
            .get("action")
            .and_then(Value::as_str)
            .filter(|a| ACTIONS.contains(a))
            .unwrap_or("none")
            .to_string();
        let after_decision = value
            .get("afterDecision")
            .and_then(Value::as_str)
            .filter(|a| matches!(*a, "anonymize" | "delete"))
            .map(str::to_string);
        if action == "offer-archive" && after_decision.is_none() {
            return Self::none();
        }
        let special_case = value.get("specialCase").and_then(Value::as_bool).unwrap_or(false);
        Self { years, action, after_decision, special_case }
    }

    /// Nest `active`: acts only with an action and a period.
    pub fn active(&self) -> bool {
        self.action != "none" && self.years.is_some()
    }

    /// What finally happens with the records (`offer-archive`: the decision after the archive).
    pub fn final_action(&self) -> String {
        if self.action == "offer-archive" {
            self.after_decision.clone().unwrap_or_else(|| "delete".into())
        } else {
            self.action.clone()
        }
    }

    /// Acts directly: no archive offer and no special case check.
    pub fn direct(&self) -> bool {
        self.action != "offer-archive" && !self.special_case
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Audit,
    History,
    LockedAccounts,
    BackupRunLog,
    AccessReports,
    AccessLog,
    Breaches,
    MpFeuerRunReports,
    VehiclesRetired,
    Incidents,
    InvolvedParties,
    TrainingSessions,
    EquipmentRetired,
    CompensationRuns,
    CostRecoveryNotices,
    PersonCore,
    PersonFile,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubtypeMode {
    None,
    Fixed,
    Optional,
}

#[derive(Clone, Copy)]
struct DefaultRule {
    years: i64,
    action: &'static str,
    after_decision: Option<&'static str>,
    special_case: bool,
}

/// A category the Rust run processes (Nest `RetentionCategoryDefinition`, reduced to what the run needs).
struct Category {
    key: &'static str,
    kind: Kind,
    actions: &'static [&'static str],
    default: Option<DefaultRule>,
    /// Nest `bulk`: many small records processed without single cases when the rule acts directly.
    bulk: bool,
    /// Nest `atLeastAs`: period at least as long as this category key.
    at_least_as: Option<&'static str>,
    subtype_mode: SubtypeMode,
    /// Nest fixed subtypes (e.g. `special` for incidents).
    fixed_subtypes: &'static [&'static str],
    /// Nest `referencedBy`: warn when this rule deletes before those categories.
    referenced_by: &'static [&'static str],
}

macro_rules! cat {
    ($key:expr, $kind:expr, $actions:expr, $default:expr, $bulk:expr) => {
        Category {
            key: $key,
            kind: $kind,
            actions: $actions,
            default: $default,
            bulk: $bulk,
            at_least_as: None,
            subtype_mode: SubtypeMode::None,
            fixed_subtypes: &[],
            referenced_by: &[],
        }
    };
    ($key:expr, $kind:expr, $actions:expr, $default:expr, $bulk:expr, $at:expr) => {
        Category {
            key: $key,
            kind: $kind,
            actions: $actions,
            default: $default,
            bulk: $bulk,
            at_least_as: Some($at),
            subtype_mode: SubtypeMode::None,
            fixed_subtypes: &[],
            referenced_by: &[],
        }
    };
}

static CATEGORIES: [Category; 17] = [
    cat!(
        "core.audit",
        Kind::Audit,
        &["delete"],
        Some(DefaultRule { years: 2, action: "delete", after_decision: None, special_case: false }),
        true
    ),
    cat!("core.history", Kind::History, &["delete", "none"], None, true),
    cat!(
        "core.locked-accounts",
        Kind::LockedAccounts,
        &["anonymize", "none"],
        Some(DefaultRule { years: 2, action: "anonymize", after_decision: None, special_case: false }),
        true
    ),
    cat!(
        "backup.run-log",
        Kind::BackupRunLog,
        &["delete"],
        Some(DefaultRule { years: 1, action: "delete", after_decision: None, special_case: false }),
        true
    ),
    cat!(
        "privacy.access-reports",
        Kind::AccessReports,
        &["delete", "none"],
        Some(DefaultRule { years: 3, action: "delete", after_decision: None, special_case: false }),
        true
    ),
    cat!(
        "privacy.access-log",
        Kind::AccessLog,
        &["delete"],
        Some(DefaultRule { years: 1, action: "delete", after_decision: None, special_case: false }),
        true
    ),
    cat!(
        "privacy.breaches",
        Kind::Breaches,
        &["offer-archive", "delete", "none"],
        Some(DefaultRule { years: 5, action: "delete", after_decision: None, special_case: true }),
        false
    ),
    cat!(
        "mp-feuer.run-reports",
        Kind::MpFeuerRunReports,
        &["delete", "none"],
        Some(DefaultRule { years: 1, action: "delete", after_decision: None, special_case: false }),
        true
    ),
    cat!(
        "masterdata.person-core",
        Kind::PersonCore,
        &["offer-archive", "anonymize", "none"],
        None,
        false,
        "masterdata.person-file"
    ),
    cat!("masterdata.person-file", Kind::PersonFile, &["offer-archive", "anonymize", "none"], None, false),
    cat!("masterdata.vehicles-retired", Kind::VehiclesRetired, &["offer-archive", "delete", "none"], None, false),
    Category {
        key: "incidents.incidents",
        kind: Kind::Incidents,
        actions: &["offer-archive", "anonymize", "delete", "none"],
        default: None,
        bulk: false,
        at_least_as: None,
        subtype_mode: SubtypeMode::Fixed,
        fixed_subtypes: &["special"],
        referenced_by: &["cost-recovery.notices", "compensation.runs"],
    },
    Category {
        key: "incidents.involved-parties",
        kind: Kind::InvolvedParties,
        actions: &["anonymize", "none"],
        default: None,
        bulk: false,
        at_least_as: None,
        subtype_mode: SubtypeMode::None,
        fixed_subtypes: &[],
        referenced_by: &["cost-recovery.notices"],
    },
    Category {
        key: "training.sessions",
        kind: Kind::TrainingSessions,
        actions: &["offer-archive", "delete", "none"],
        default: None,
        bulk: false,
        at_least_as: None,
        subtype_mode: SubtypeMode::Optional,
        fixed_subtypes: &[],
        referenced_by: &[],
    },
    cat!("equipment.retired", Kind::EquipmentRetired, &["offer-archive", "delete", "none"], None, false),
    cat!("compensation.runs", Kind::CompensationRuns, &["offer-archive", "delete", "none"], None, false),
    cat!("cost-recovery.notices", Kind::CostRecoveryNotices, &["offer-archive", "delete", "none"], None, false),
];

/// Stored rules of the settings section `retention`.
pub fn parse_rules(section: Option<&Value>) -> HashMap<String, Rule> {
    section
        .and_then(|v| v.get("retention"))
        .and_then(Value::as_object)
        .map(|map| map.iter().map(|(k, v)| (k.clone(), Rule::from_value(v))).collect())
        .unwrap_or_default()
}

/// Nest `retentionRuleKey`.
fn rule_key(category: &str, subtype: Option<&str>) -> String {
    match subtype {
        Some(s) => format!("{category}:{s}"),
        None => category.to_string(),
    }
}

/// Nest `ruleOf`: stored rule for `rule_key`, else the category default only when the key is the category itself.
fn rule_of(rules: &HashMap<String, Rule>, category: &Category, key: &str) -> Rule {
    if let Some(rule) = rules.get(key) {
        return rule.clone();
    }
    if key != category.key {
        return Rule::none();
    }
    match &category.default {
        Some(d) => Rule {
            years: Some(d.years),
            action: d.action.to_string(),
            after_decision: d.after_decision.map(str::to_string),
            special_case: d.special_case,
        },
        None => Rule::none(),
    }
}

fn rule_of_category(rules: &HashMap<String, Rule>, key: &str) -> Option<Rule> {
    CATEGORIES.iter().find(|c| c.key == key).map(|c| rule_of(rules, c, key))
}

fn rule_deletes(rule: &Rule) -> bool {
    rule.action == "delete" || (rule.action == "offer-archive" && rule.after_decision.as_deref() == Some("delete"))
}

/// A row of the plan: a category or subtype with an acting rule (Nest `PlannedRule`).
struct Planned {
    category: &'static Category,
    rule_key: String,
    rule: Rule,
    years: i64,
    cutoff: DateTime<Utc>,
    subtype: Option<String>,
    own_subtypes: Vec<String>,
}

/// Rows that act and the warnings about the rules (Nest `plan`, with subtypes).
/// `optional_subtypes` holds DB keys for optional categories (training session types).
fn plan(
    rules: &HashMap<String, Rule>,
    now: DateTime<Utc>,
    optional_subtypes: &HashMap<&str, Vec<String>>,
) -> (Vec<Planned>, Vec<&'static str>, BTreeMap<String, i64>) {
    let mut planned = Vec::new();
    let mut warnings = Vec::new();
    let mut effective_years = BTreeMap::new();
    for category in CATEGORIES.iter() {
        let subtypes: Vec<String> = match category.subtype_mode {
            SubtypeMode::None => Vec::new(),
            SubtypeMode::Fixed => category.fixed_subtypes.iter().map(|s| (*s).to_string()).collect(),
            SubtypeMode::Optional => optional_subtypes.get(category.key).cloned().unwrap_or_default(),
        };
        let own: Vec<String> = match category.subtype_mode {
            SubtypeMode::Fixed => subtypes.clone(),
            SubtypeMode::Optional => subtypes
                .into_iter()
                .filter(|s| rules.contains_key(&rule_key(category.key, Some(s))))
                .collect(),
            SubtypeMode::None => Vec::new(),
        };
        let mut keys: Vec<Option<String>> = vec![None];
        keys.extend(own.iter().cloned().map(Some));
        for subtype in keys {
            let key = rule_key(category.key, subtype.as_deref());
            let rule = rule_of(rules, category, &key);
            if !rule.active() {
                continue;
            }
            let allowed = category.actions.contains(&rule.action.as_str())
                && (rule.action != "offer-archive"
                    || category.actions.contains(&rule.after_decision.as_deref().unwrap_or("none")));
            if !allowed {
                if !warnings.contains(&"retention.actionNotAllowed") {
                    warnings.push("retention.actionNotAllowed");
                }
                continue;
            }
            let mut years = rule.years.unwrap_or(1);
            if let Some(other_key) = category.at_least_as {
                if let Some(longer) = rule_of_category(rules, other_key) {
                    if longer.active() {
                        let other_years = longer.years.unwrap_or(0);
                        if other_years > years {
                            years = other_years;
                            effective_years.insert(key.clone(), years);
                            if !warnings.contains(&"retention.personCoreShorter") {
                                warnings.push("retention.personCoreShorter");
                            }
                        }
                    }
                }
            }
            if rule_deletes(&rule) {
                for referencing in category.referenced_by {
                    let other = rule_of_category(rules, referencing);
                    let warn = match other {
                        Some(other_rule) if other_rule.active() => other_rule.years.unwrap_or(0) > years,
                        _ => true,
                    };
                    if warn && !warnings.contains(&"retention.deletedBeforeReferences") {
                        warnings.push("retention.deletedBeforeReferences");
                    }
                }
            }
            planned.push(Planned {
                category,
                rule_key: key,
                cutoff: cutoff_for(now, years),
                rule,
                years,
                subtype,
                own_subtypes: own.clone(),
            });
        }
    }
    (planned, warnings, effective_years)
}

// ----- Dates -----

/// JavaScript `setFullYear(getFullYear() - years)`: 29 February becomes 1 March in a year without it.
pub fn cutoff_for(now: DateTime<Utc>, years: i64) -> DateTime<Utc> {
    let target = now.year() - years as i32;
    let naive = now.naive_utc();
    match naive.with_year(target) {
        Some(moved) => Utc.from_utc_datetime(&moved),
        None => {
            let day = NaiveDate::from_ymd_opt(target, 3, 1).expect("1 March exists");
            Utc.from_utc_datetime(&day.and_time(naive.time()))
        }
    }
}

/// Nest `addYears`: `date` (`YYYY-MM-DD`) plus whole years; 29 February becomes 28 February in other years.
pub fn add_years(date: &str, years: i64) -> Option<String> {
    let parsed = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let year = parsed.year() + years as i32;
    let moved = NaiveDate::from_ymd_opt(year, parsed.month(), parsed.day())
        .or_else(|| NaiveDate::from_ymd_opt(year, parsed.month(), 28))?;
    Some(moved.format("%Y-%m-%d").to_string())
}

fn day(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d").to_string()
}

/// Whole year `year` as far as it lies before `cutoff` (Nest `yearRange`).
fn year_range(year: i32, cutoff: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
    let start = Utc.with_ymd_and_hms(year, 1, 1, 0, 0, 0).single().unwrap_or(DateTime::UNIX_EPOCH);
    let end = Utc.with_ymd_and_hms(year + 1, 1, 1, 0, 0, 0).single().unwrap_or(DateTime::UNIX_EPOCH);
    (start, end.min(cutoff))
}

/// The current period of the stored rule (a case is executed later than it was created): its years, else the default,
/// else the epoch (nothing is due).
fn current_cutoff(rules: &HashMap<String, Rule>, category: &Category, now: DateTime<Utc>) -> DateTime<Utc> {
    let years = rule_of(rules, category, category.key).years.or(category.default.as_ref().map(|d| d.years));
    match years {
        Some(years) => cutoff_for(now, years),
        None => DateTime::UNIX_EPOCH,
    }
}

// ----- Candidates and execution per category -----

/// A record whose retention period has passed (Nest `RetentionCandidate`).
#[derive(Debug, Clone)]
struct Candidate {
    id: String,
    label: String,
    neutral_label: String,
    event_date: String,
    reason: Option<Value>,
    attachments: i32,
}

impl Candidate {
    fn new(id: String, label: String, neutral_label: String, event_date: String) -> Self {
        Self { id, label, neutral_label, event_date, reason: None, attachments: 0 }
    }
}

fn year_candidates(rows: Vec<sqlx::postgres::PgRow>, first: impl Fn(&sqlx::postgres::PgRow) -> String) -> Vec<Candidate> {
    rows.iter()
        .map(|r| {
            let year = r.get::<i32, _>("year").to_string();
            Candidate::new(year.clone(), year.clone(), year, first(r))
        })
        .collect()
}

async fn candidates(pool: &PgPool, planned: &Planned) -> Result<Vec<Candidate>, sqlx::Error> {
    let category = planned.category;
    let cutoff = planned.cutoff;
    Ok(match category.kind {
        Kind::Audit | Kind::History => {
            let table = if category.kind == Kind::Audit { "core.audit" } else { "core.history" };
            let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
                r#"select extract(year from "timestamp")::int as year, min("timestamp") as first
                   from {table} where "timestamp" < $1 group by 1 order by 1"#
            )))
            .bind(cutoff)
            .fetch_all(pool)
            .await?;
            year_candidates(rows, |r| day(r.get::<DateTime<Utc>, _>("first")))
        }
        Kind::AccessLog => {
            let rows = sqlx::query(
                r#"select extract(year from last_at)::int as year, min(day) as first
                   from privacy.access_log where last_at < $1 group by 1 order by 1"#,
            )
            .bind(cutoff)
            .fetch_all(pool)
            .await?;
            year_candidates(rows, |r| r.get::<String, _>("first"))
        }
        Kind::LockedAccounts => locked_accounts(pool, cutoff)
            .await?
            .into_iter()
            .map(|(id, label, locked)| {
                Candidate::new(id, label, format!("Benutzerkonto, gesperrt {}", day(locked)), day(locked))
            })
            .collect(),
        Kind::BackupRunLog => {
            let runs = sqlx::query(
                r#"select id::text as id, file_name, started_at, deleted_at from backup.run
                   where (status = 'deleted' and deleted_at < $1) or (status = 'failed' and started_at < $1)
                   order by started_at"#,
            )
            .bind(cutoff)
            .fetch_all(pool)
            .await?;
            let restores = sqlx::query(
                r#"select id::text as id, file_name, started_at, finished_at from backup.restore
                   where finished_at is not null and finished_at < $1 order by started_at"#,
            )
            .bind(cutoff)
            .fetch_all(pool)
            .await?;
            let mut all: Vec<Candidate> = runs
                .iter()
                .map(|r| {
                    let started: DateTime<Utc> = r.get("started_at");
                    let deleted: Option<DateTime<Utc>> = r.get("deleted_at");
                    Candidate {
                        id: r.get("id"),
                        label: r.get::<Option<String>, _>("file_name").unwrap_or_else(|| day(started)),
                        neutral_label: day(started),
                        event_date: day(deleted.unwrap_or(started)),
                        reason: None,
                        attachments: 0,
                    }
                })
                .collect();
            all.extend(restores.iter().map(|r| {
                let started: DateTime<Utc> = r.get("started_at");
                let finished: Option<DateTime<Utc>> = r.get("finished_at");
                Candidate {
                    id: format!("{RESTORE_PREFIX}{}", r.get::<String, _>("id")),
                    label: r.get("file_name"),
                    neutral_label: day(started),
                    event_date: day(finished.unwrap_or(started)),
                    reason: None,
                    attachments: 0,
                }
            }));
            all
        }
        Kind::AccessReports => sqlx::query(
            "select id::text as id, created_at from privacy.document where created_at < $1 and status <> 'pending' order by created_at",
        )
        .bind(cutoff)
        .fetch_all(pool)
        .await?
        .iter()
        .map(|r| {
            let created = day(r.get::<DateTime<Utc>, _>("created_at"));
            Candidate::new(r.get("id"), created.clone(), created.clone(), created)
        })
        .collect(),
        Kind::Breaches => sqlx::query(
            r#"select id::text as id, title, discovered_at, closed_on from privacy.breach
               where status = 'closed' and closed_on < $1 order by closed_on"#,
        )
        .bind(day(cutoff))
        .fetch_all(pool)
        .await?
        .iter()
        .map(|r| Candidate {
            id: r.get("id"),
            label: r.get("title"),
            // The title may describe the incident with names; the case keeps only the date.
            neutral_label: day(r.get::<DateTime<Utc>, _>("discovered_at")),
            event_date: r.get::<Option<String>, _>("closed_on").unwrap_or_default(),
                        reason: None,
                        attachments: 0,
                    })
        .collect(),
        Kind::MpFeuerRunReports => {
            let rows = sqlx::query(
                r#"select id::text as id, created_at, finished_at, files
                   from mp_feuer.run
                   where status not in ('dry-running', 'applying')
                     and coalesce(finished_at, created_at) < $1
                   order by created_at"#,
            )
            .bind(cutoff)
            .fetch_all(pool)
            .await?;
            rows.iter()
                .map(|r| {
                    let created: DateTime<Utc> = r.get("created_at");
                    let finished: Option<DateTime<Utc>> = r.get("finished_at");
                    let files: Value = r.get("files");
                    let n = files.as_array().map(|a| a.len()).unwrap_or(0);
                    Candidate {
                        id: r.get("id"),
                        label: format!("{} · {n}", day(created)),
                        neutral_label: day(created),
                        event_date: day(finished.unwrap_or(created)),
                        reason: None,
                        attachments: 0,
                    }
                })
                .collect()
        }
        Kind::VehiclesRetired => sqlx::query(
            r#"select id::text as id, designation, radio_call_sign, license_plate, decommissioned_on::text as decommissioned_on
               from masterdata.vehicle
               where status = 'retired' and decommissioned_on is not null and decommissioned_on < $1::date
               order by decommissioned_on"#,
        )
        .bind(day(cutoff))
        .fetch_all(pool)
        .await?
        .iter()
        .map(|r| {
            let designation: String = r.get("designation");
            let radio: String = r.get("radio_call_sign");
            let plate: String = r.get("license_plate");
            let parts: Vec<&str> = [&designation, &radio, &plate].into_iter().filter(|s| !s.is_empty()).map(|s| s.as_str()).collect();
            let label = parts.join(" · ");
            let neutral = [&designation, &radio].into_iter().filter(|s| !s.is_empty()).map(|s| s.as_str()).collect::<Vec<_>>().join(" · ");
            Candidate {
                id: r.get("id"),
                label,
                neutral_label: neutral,
                event_date: r.get("decommissioned_on"),
                        reason: None,
                        attachments: 0,
                    }
        })
        .collect(),
        Kind::EquipmentRetired => {
            // Nest `EquipmentRetention.candidates` + `owners`: attachment counts include group photos/
            // documents and per-item inspection/defect files.
            let rows = sqlx::query(
                r#"select id::text as id, inventory_number, name, retirement, category_key, type_key
                   from equipment.item where status = 'retired' order by inventory_number"#,
            )
            .fetch_all(pool)
            .await?;
            let cutoff_day = day(cutoff);
            let mut pending: Vec<(String, String, String, String)> = Vec::new();
            for r in &rows {
                let retirement: Option<Value> = r.get("retirement");
                let Some(date) = retirement.as_ref().and_then(|v| v.get("date")).and_then(Value::as_str) else {
                    continue;
                };
                if date >= cutoff_day.as_str() {
                    continue;
                }
                let inv: String = r.get("inventory_number");
                let name: String = r.get("name");
                let label = format!("{inv} · {name}");
                let category_key: String = r.get("category_key");
                let type_key: Option<String> = r.get("type_key");
                let group = equipment_group_key(&category_key, type_key.as_deref(), &name);
                pending.push((r.get("id"), label, date.to_string(), group));
            }
            let ids: Vec<String> = pending.iter().map(|(id, _, _, _)| id.clone()).collect();
            let counts = equipment_attachment_counts(pool, &ids, &pending).await?;
            pending
                .into_iter()
                .map(|(id, label, date, _)| {
                    let n = counts.get(&id).copied().unwrap_or(0);
                    let mut cand = Candidate::new(id, label.clone(), label, date);
                    cand.attachments = n;
                    cand
                })
                .collect()
        }
        Kind::CompensationRuns => sqlx::query(
            r#"select id::text as id, number, "from", "to", paid_at from compensation.run
               where paid_at is not null and paid_at < $1 order by number"#,
        )
        .bind(cutoff)
        .fetch_all(pool)
        .await?
        .iter()
        .map(|r| {
            let number: String = r.get("number");
            let from: String = r.get("from");
            let to: String = r.get("to");
            let paid: DateTime<Utc> = r.get("paid_at");
            Candidate::new(r.get("id"), format!("{number} · {from} – {to}"), number, day(paid),)
        })
        .collect(),
        Kind::CostRecoveryNotices => {
            let rows = sqlx::query(
                r#"select id::text as id, number, dispatch_number, status, paid_on, cancellation, payments,
                          issued_at, created_at
                   from cost_recovery.notice
                   where status in ('paid', 'cancelled', 'amended', 'discarded')
                   order by number"#,
            )
            .fetch_all(pool)
            .await?;
            let cutoff_day = day(cutoff);
            rows.iter()
                .filter_map(|r| {
                    let settled = settled_on(r);
                    if settled.as_str() >= cutoff_day.as_str() {
                        return None;
                    }
                    let number: String = r.get("number");
                    let dispatch: String = r.get("dispatch_number");
                    Some(Candidate::new(r.get("id"), format!("{number} · {dispatch}"), number, settled,))
                })
                .collect()
        }
        Kind::PersonCore | Kind::PersonFile => {
            let extra = if category.kind == Kind::PersonFile {
                "and file_anonymized_at is null"
            } else {
                "and anonymized_at is null"
            };
            let sql = format!(
                r#"select id::text as id, last_name, first_name, personnel_number, left_on::text as left_on
                   from masterdata.person
                   where status = 'left' and left_on is not null and left_on < $1::date {extra}
                   order by left_on"#
            );
            sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                .bind(day(cutoff))
                .fetch_all(pool)
                .await?
                .iter()
                .map(|r| {
                    let last: String = r.get("last_name");
                    let first: String = r.get("first_name");
                    let number: Option<String> = r.get("personnel_number");
                    let id: String = r.get("id");
                    let mut label = format!("{last}, {first}");
                    if let Some(n) = &number {
                        label.push_str(" · ");
                        label.push_str(n);
                    }
                    Candidate {
                        id: id.clone(),
                        label,
                        neutral_label: number.unwrap_or_else(|| id.chars().take(8).collect()),
                        event_date: r.get("left_on"),
                        reason: None,
                        attachments: 0,
                    }
                })
                .collect()
        }
        Kind::Incidents => {
            let rows = crate::retention_module_cats::incident_candidates(
                pool,
                cutoff,
                planned.subtype.as_deref(),
                &planned.rule.final_action(),
            )
            .await?;
            rows.into_iter()
                .map(|c| {
                    let mut cand = Candidate::new(c.id, c.label, c.neutral_label, c.event_date);
                    cand.reason = c.reason;
                    cand.attachments = c.attachments;
                    cand
                })
                .collect()
        }
        Kind::InvolvedParties => {
            let rows = crate::retention_module_cats::involved_party_candidates(pool, cutoff).await?;
            rows.into_iter()
                .map(|c| {
                    let mut cand = Candidate::new(c.id, c.label, c.neutral_label, c.event_date);
                    cand.attachments = c.attachments;
                    cand
                })
                .collect()
        }
        Kind::TrainingSessions => {
            let rows = crate::retention_module_cats::training_session_candidates(
                pool,
                cutoff,
                planned.subtype.as_deref(),
                &planned.own_subtypes,
            )
            .await?;
            rows.into_iter()
                .map(|c| {
                    let mut cand = Candidate::new(c.id, c.label, c.neutral_label, c.event_date);
                    cand.attachments = c.attachments;
                    cand
                })
                .collect()
        }
    })
}

/// Nest `settledOn` for cost notices.
fn settled_on(r: &sqlx::postgres::PgRow) -> String {
    if let Some(paid) = r.get::<Option<String>, _>("paid_on") {
        return paid;
    }
    if let Some(cancellation) = r.get::<Option<Value>, _>("cancellation") {
        if let Some(date) = cancellation.get("date").and_then(Value::as_str) {
            return date.to_string();
        }
    }
    if let Some(payments) = r.get::<Option<Value>, _>("payments") {
        if let Some(arr) = payments.as_array() {
            let mut dates: Vec<&str> = arr
                .iter()
                .filter(|p| p.get("reversal").and_then(Value::as_bool) != Some(true))
                .filter_map(|p| p.get("date").and_then(Value::as_str))
                .collect();
            dates.sort_unstable();
            if let Some(last) = dates.last() {
                return (*last).to_string();
            }
        }
    }
    if let Some(issued) = r.get::<Option<DateTime<Utc>>, _>("issued_at") {
        return day(issued);
    }
    day(r.get::<DateTime<Utc>, _>("created_at"))
}

/// Locked accounts without person, not technical and not yet anonymised, locked before the cutoff
/// (id, label, locked at).
async fn locked_accounts(pool: &PgPool, cutoff: DateTime<Utc>) -> Result<Vec<(String, String, DateTime<Utc>)>, sqlx::Error> {
    let rows = sqlx::query(
        r#"select id::text as id, display_name, username, locked_at from core."user"
           where active = false and technical = false and person_id is null and locked_at < $1
           order by locked_at"#,
    )
    .bind(cutoff)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .filter(|r| !r.get::<String, _>("username").starts_with("anonymized-"))
        .map(|r| {
            (
                r.get::<String, _>("id"),
                format!("{} ({})", r.get::<String, _>("display_name"), r.get::<String, _>("username")),
                r.get::<DateTime<Utc>, _>("locked_at"),
            )
        })
        .collect())
}

/// Nest `anonymizeAccounts`: names, address and login data are removed, sessions, resets and second factors deleted,
/// tokens revoked, and the history of the accounts (it holds the former names) dropped.
pub async fn anonymize_accounts(pool: &PgPool, user_ids: &[String]) -> Result<u64, sqlx::Error> {
    let ids: Vec<Uuid> = user_ids.iter().filter_map(|id| Uuid::parse_str(id).ok()).collect();
    if ids.is_empty() {
        return Ok(0);
    }
    let mut tx = pool.begin().await?;
    // The username must stay unique; the ID does not reveal anything about the person.
    let updated = sqlx::query(
        r#"update core."user" set username = 'anonymized-' || id::text, display_name = $2, email = null,
               password_hash = null, oidc_subject = null, active = false, locked_at = coalesce(locked_at, now()),
               hidden_tasks = '[]'::jsonb, version = version + 1
           where id = any($1)"#,
    )
    .bind(&ids)
    .bind(ANONYMIZED_NAME)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query("delete from core.session where user_id = any($1)").bind(&ids).execute(&mut *tx).await?;
    sqlx::query("delete from core.password_reset where user_id = any($1)").bind(&ids).execute(&mut *tx).await?;
    sqlx::query("delete from core.user_mfa where user_id = any($1)").bind(&ids).execute(&mut *tx).await?;
    // Revoked tokens lose their names, too (a name may carry a person's name).
    sqlx::query("update core.api_token set revoked_at = coalesce(revoked_at, now()), name = 'anonymized' where user_id = any($1)")
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
    // The history of the accounts holds the former names and addresses.
    let texts: Vec<String> = ids.iter().map(Uuid::to_string).collect();
    sqlx::query(
        "delete from core.history where (entity = 'core.user' and entity_id = any($1)) or (parent_entity = 'core.user' and parent_id = any($1))",
    )
    .bind(&texts)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(updated)
}

/// Bulk count of a direct rule (Nest `bulk.count`); `None` without a bulk implementation.
async fn bulk_count(pool: &PgPool, category: &Category, cutoff: DateTime<Utc>) -> Result<Option<i64>, sqlx::Error> {
    if !category.bulk {
        return Ok(None);
    }
    let count = |sql: &'static str| async move { sqlx::query_scalar::<_, i64>(sql).bind(cutoff).fetch_one(pool).await };
    Ok(Some(match category.kind {
        Kind::Audit => count(r#"select count(*) from core.audit where "timestamp" < $1"#).await?,
        Kind::History => count(r#"select count(*) from core.history where "timestamp" < $1"#).await?,
        Kind::AccessLog => count("select count(*) from privacy.access_log where last_at < $1").await?,
        Kind::AccessReports => {
            count("select count(*) from privacy.document where created_at < $1 and status <> 'pending'").await?
        }
        Kind::LockedAccounts => locked_accounts(pool, cutoff).await?.len() as i64,
        Kind::BackupRunLog => {
            count("select count(*) from backup.run where (status = 'deleted' and deleted_at < $1) or (status = 'failed' and started_at < $1)")
                .await?
                + count("select count(*) from backup.restore where finished_at is not null and finished_at < $1").await?
        }
        Kind::MpFeuerRunReports => {
            count(
                r#"select count(*) from mp_feuer.run
                   where status not in ('dry-running', 'applying') and coalesce(finished_at, created_at) < $1"#,
            )
            .await?
        }
        Kind::Breaches
        | Kind::VehiclesRetired
        | Kind::EquipmentRetired
        | Kind::CompensationRuns
        | Kind::CostRecoveryNotices
        | Kind::PersonCore
        | Kind::PersonFile
        | Kind::Incidents
        | Kind::InvolvedParties
        | Kind::TrainingSessions => return Ok(None),
    }))
}

/// Bulk run of a direct rule (Nest `bulk.run`).
async fn bulk_run(pool: &PgPool, category: &Category, cutoff: DateTime<Utc>) -> Result<Option<u64>, sqlx::Error> {
    if !category.bulk {
        return Ok(None);
    }
    let delete = |sql: &'static str| async move { Ok::<u64, sqlx::Error>(sqlx::query(sql).bind(cutoff).execute(pool).await?.rows_affected()) };
    Ok(Some(match category.kind {
        Kind::Audit => delete(r#"delete from core.audit where "timestamp" < $1"#).await?,
        Kind::History => delete(r#"delete from core.history where "timestamp" < $1"#).await?,
        Kind::AccessLog => delete("delete from privacy.access_log where last_at < $1").await?,
        Kind::AccessReports => delete("delete from privacy.document where created_at < $1 and status <> 'pending'").await?,
        Kind::LockedAccounts => {
            let ids: Vec<String> = locked_accounts(pool, cutoff).await?.into_iter().map(|(id, _, _)| id).collect();
            anonymize_accounts(pool, &ids).await?
        }
        Kind::BackupRunLog => {
            delete("delete from backup.run where (status = 'deleted' and deleted_at < $1) or (status = 'failed' and started_at < $1)").await?
                + delete("delete from backup.restore where finished_at is not null and finished_at < $1").await?
        }
        Kind::MpFeuerRunReports => {
            let ids: Vec<String> = sqlx::query_scalar(
                r#"select id::text from mp_feuer.run
                   where status not in ('dry-running', 'applying') and coalesce(finished_at, created_at) < $1"#,
            )
            .bind(cutoff)
            .fetch_all(pool)
            .await?;
            delete_mp_feuer_runs(pool, &ids).await?
        }
        Kind::Breaches
        | Kind::VehiclesRetired
        | Kind::EquipmentRetired
        | Kind::CompensationRuns
        | Kind::CostRecoveryNotices
        | Kind::PersonCore
        | Kind::PersonFile
        | Kind::Incidents
        | Kind::InvolvedParties
        | Kind::TrainingSessions => return Ok(None),
    }))
}

/// Anonymises or deletes the records with everything that belongs to them; returns the number of records
/// (Nest `definition.execute`).
async fn execute_records(
    pool: &PgPool,
    category: &Category,
    ids: &[String],
    action: &str,
    rules: &HashMap<String, Rule>,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    if ids.is_empty() {
        return Ok(0);
    }
    match category.kind {
        // The entries of a year as far as they are due now.
        Kind::Audit | Kind::History | Kind::AccessLog => {
            let cutoff = current_cutoff(rules, category, now);
            let sql = match category.kind {
                Kind::Audit => r#"delete from core.audit where "timestamp" >= $1 and "timestamp" < $2"#,
                Kind::History => r#"delete from core.history where "timestamp" >= $1 and "timestamp" < $2"#,
                _ => "delete from privacy.access_log where last_at >= $1 and last_at < $2",
            };
            let mut count = 0;
            for year in ids.iter().filter_map(|id| id.parse::<i32>().ok()) {
                let (from, to) = year_range(year, cutoff);
                count += sqlx::query(sql).bind(from).bind(to).execute(pool).await?.rows_affected();
            }
            Ok(count)
        }
        Kind::LockedAccounts => anonymize_accounts(pool, ids).await,
        Kind::BackupRunLog => {
            let runs: Vec<String> = ids.iter().filter(|id| !id.starts_with(RESTORE_PREFIX)).cloned().collect();
            let restores: Vec<String> =
                ids.iter().filter_map(|id| id.strip_prefix(RESTORE_PREFIX)).map(str::to_string).collect();
            let mut count = 0;
            // Only records that are still due: a backup restored meanwhile is no longer "deleted".
            if !runs.is_empty() {
                count += sqlx::query("delete from backup.run where id::text = any($1) and status in ('deleted', 'failed')")
                    .bind(&runs)
                    .execute(pool)
                    .await?
                    .rows_affected();
            }
            if !restores.is_empty() {
                count += sqlx::query("delete from backup.restore where id::text = any($1) and finished_at is not null")
                    .bind(&restores)
                    .execute(pool)
                    .await?
                    .rows_affected();
            }
            Ok(count)
        }
        Kind::AccessReports => Ok(sqlx::query("delete from privacy.document where id::text = any($1) and status <> 'pending'")
            .bind(ids)
            .execute(pool)
            .await?
            .rows_affected()),
        Kind::Breaches => {
            let mut tx = pool.begin().await?;
            sqlx::query("delete from core.history where entity = 'privacy.breach' and entity_id = any($1)")
                .bind(ids)
                .execute(&mut *tx)
                .await?;
            let count = sqlx::query("delete from privacy.breach where id::text = any($1) and status = 'closed'")
                .bind(ids)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            tx.commit().await?;
            Ok(count)
        }
        Kind::MpFeuerRunReports => delete_mp_feuer_runs(pool, ids).await,
        Kind::VehiclesRetired => {
            let mut tx = pool.begin().await?;
            sqlx::query("delete from core.history where entity = 'masterdata.vehicle' and entity_id = any($1)")
                .bind(ids)
                .execute(&mut *tx)
                .await?;
            let count = sqlx::query("delete from masterdata.vehicle where id::text = any($1) and status = 'retired'")
                .bind(ids)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            tx.commit().await?;
            Ok(count)
        }
        Kind::EquipmentRetired => delete_equipment_retired(pool, ids).await,
        Kind::CompensationRuns => {
            let mut tx = pool.begin().await?;
            let item_ids: Vec<String> =
                sqlx::query_scalar("select id::text from compensation.item where run_id::text = any($1)")
                    .bind(ids)
                    .fetch_all(&mut *tx)
                    .await?;
            if !item_ids.is_empty() {
                sqlx::query("delete from core.history where entity = 'compensation.item' and entity_id = any($1)")
                    .bind(&item_ids)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("delete from compensation.item where run_id::text = any($1)")
                    .bind(ids)
                    .execute(&mut *tx)
                    .await?;
            }
            sqlx::query("delete from core.history where entity = 'compensation.run' and entity_id = any($1)")
                .bind(ids)
                .execute(&mut *tx)
                .await?;
            let count = sqlx::query("delete from compensation.run where id::text = any($1)")
                .bind(ids)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            tx.commit().await?;
            Ok(count)
        }
        Kind::CostRecoveryNotices => {
            let mut tx = pool.begin().await?;
            sqlx::query("delete from core.history where entity = 'cost_recovery.notice' and entity_id = any($1)")
                .bind(ids)
                .execute(&mut *tx)
                .await?;
            let count = sqlx::query(
                r#"delete from cost_recovery.notice
                   where id::text = any($1) and status in ('paid', 'cancelled', 'amended', 'discarded')"#,
            )
            .bind(ids)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            tx.commit().await?;
            Ok(count)
        }
        Kind::PersonFile => anonymize_person_files(pool, ids).await,
        Kind::PersonCore => {
            // Nest `anonymizePersons`: file + names + cascade to other modules.
            crate::person_data::anonymize(pool, ids, None).await?;
            Ok(ids.len() as u64)
        }
        Kind::Incidents => {
            if action == "delete" {
                crate::retention_module_cats::delete_incidents(pool, ids).await
            } else {
                crate::retention_module_cats::anonymize_incidents(pool, ids).await
            }
        }
        Kind::InvolvedParties => crate::retention_module_cats::anonymize_involved_parties(pool, ids).await,
        Kind::TrainingSessions => crate::retention_module_cats::delete_training_sessions(pool, ids).await,
    }
}

async fn delete_mp_feuer_runs(pool: &PgPool, ids: &[String]) -> Result<u64, sqlx::Error> {
    if ids.is_empty() {
        return Ok(0);
    }
    let mut tx = pool.begin().await?;
    sqlx::query("delete from core.history where entity = 'mp_feuer.run' and entity_id = any($1)")
        .bind(ids)
        .execute(&mut *tx)
        .await?;
    let count = sqlx::query(
        r#"delete from mp_feuer.run
           where id::text = any($1) and status not in ('dry-running', 'applying')"#,
    )
    .bind(ids)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(count)
}

/// Nest `equipmentGroupKey`: shared photos/documents for items with the same category, type and name.
fn equipment_group_key(category_key: &str, type_key: Option<&str>, name: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(category_key.as_bytes());
    hasher.update([0]);
    hasher.update(type_key.unwrap_or("").as_bytes());
    hasher.update([0]);
    hasher.update(name.trim().as_bytes());
    format!("group:{}", hex::encode(hasher.finalize()))
}

/// Nest `EquipmentRetention.owners`: group photos/documents + inspection/defect attachment counts per item.
async fn equipment_attachment_counts(
    pool: &PgPool,
    item_ids: &[String],
    items_with_group: &[(String, String, String, String)],
) -> Result<HashMap<String, i32>, sqlx::Error> {
    let mut counts: HashMap<String, i32> = HashMap::new();
    if item_ids.is_empty() {
        return Ok(counts);
    }
    let group_of: HashMap<&str, &str> = items_with_group
        .iter()
        .map(|(id, _, _, group)| (id.as_str(), group.as_str()))
        .collect();
    let group_keys: Vec<String> = {
        let mut seen = HashSet::new();
        items_with_group
            .iter()
            .filter_map(|(_, _, _, g)| seen.insert(g.clone()).then(|| g.clone()))
            .collect()
    };
    let inspections: Vec<(String, String)> = sqlx::query(
        r#"select id::text as id, item_id::text as item_id
           from equipment.inspection where item_id::text = any($1)"#,
    )
    .bind(item_ids)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| (r.get("id"), r.get("item_id")))
    .collect();
    let defects: Vec<(String, String)> = sqlx::query(
        r#"select id::text as id, item_id::text as item_id
           from equipment.defect where item_id::text = any($1)"#,
    )
    .bind(item_ids)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| (r.get("id"), r.get("item_id")))
    .collect();
    let insp_ids: Vec<String> = inspections.iter().map(|(id, _)| id.clone()).collect();
    let defect_ids: Vec<String> = defects.iter().map(|(id, _)| id.clone()).collect();
    let photos = crate::retention_module_cats::attachment_counts(pool, "equipment.item", &group_keys).await?;
    let documents =
        crate::retention_module_cats::attachment_counts(pool, "equipment.item-document", &group_keys).await?;
    let vehicle_documents =
        crate::retention_module_cats::attachment_counts(pool, "equipment.vehicle-document", item_ids).await?;
    let insp_atts =
        crate::retention_module_cats::attachment_counts(pool, "equipment.inspection", &insp_ids).await?;
    let defect_atts =
        crate::retention_module_cats::attachment_counts(pool, "equipment.defect", &defect_ids).await?;
    for id in item_ids {
        let key = group_of.get(id.as_str()).copied().unwrap_or("");
        let n = photos.get(key).copied().unwrap_or(0)
            + documents.get(key).copied().unwrap_or(0)
            + vehicle_documents.get(id.as_str()).copied().unwrap_or(0);
        counts.insert(id.clone(), n);
    }
    for (insp_id, item_id) in &inspections {
        *counts.entry(item_id.clone()).or_default() += insp_atts.get(insp_id).copied().unwrap_or(0);
    }
    for (defect_id, item_id) in &defects {
        *counts.entry(item_id.clone()).or_default() += defect_atts.get(defect_id).copied().unwrap_or(0);
    }
    Ok(counts)
}

async fn delete_equipment_retired(pool: &PgPool, ids: &[String]) -> Result<u64, sqlx::Error> {
    if ids.is_empty() {
        return Ok(0);
    }
    let mut tx = pool.begin().await?;
    // Nest `EquipmentRetention.delete`: purge shared group photos/docs only when no other item still
    // uses that `equipmentGroupKey` (owner_id is the group key, not the item id).
    let going = sqlx::query(
        r#"select category_key, type_key, name from equipment.item where id::text = any($1)"#,
    )
    .bind(ids)
    .fetch_all(&mut *tx)
    .await?;
    let going_keys: HashSet<String> = going
        .iter()
        .map(|r| {
            equipment_group_key(
                &r.get::<String, _>("category_key"),
                r.get::<Option<String>, _>("type_key").as_deref(),
                &r.get::<String, _>("name"),
            )
        })
        .collect();
    let staying = sqlx::query(
        r#"select category_key, type_key, name from equipment.item where not (id::text = any($1))"#,
    )
    .bind(ids)
    .fetch_all(&mut *tx)
    .await?;
    let kept: HashSet<String> = staying
        .iter()
        .map(|r| {
            equipment_group_key(
                &r.get::<String, _>("category_key"),
                r.get::<Option<String>, _>("type_key").as_deref(),
                &r.get::<String, _>("name"),
            )
        })
        .collect();
    let orphaned: Vec<String> = going_keys.into_iter().filter(|k| !kept.contains(k)).collect();
    if !orphaned.is_empty() {
        sqlx::query(
            "delete from core.attachment where owner_type = 'equipment.item' and owner_id = any($1)",
        )
        .bind(&orphaned)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "delete from core.attachment where owner_type = 'equipment.item-document' and owner_id = any($1)",
        )
        .bind(&orphaned)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("delete from core.attachment where owner_type = 'equipment.vehicle-document' and owner_id = any($1)")
        .bind(ids)
        .execute(&mut *tx)
        .await?;
    let inspections: Vec<String> =
        sqlx::query_scalar("select id::text from equipment.inspection where item_id::text = any($1)")
            .bind(ids)
            .fetch_all(&mut *tx)
            .await?;
    let defects: Vec<String> = sqlx::query_scalar("select id::text from equipment.defect where item_id::text = any($1)")
        .bind(ids)
        .fetch_all(&mut *tx)
        .await?;
    if !inspections.is_empty() {
        sqlx::query("delete from core.attachment where owner_type = 'equipment.inspection' and owner_id = any($1)")
            .bind(&inspections)
            .execute(&mut *tx)
            .await?;
    }
    if !defects.is_empty() {
        sqlx::query("delete from core.attachment where owner_type = 'equipment.defect' and owner_id = any($1)")
            .bind(&defects)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query(
        r#"delete from core.history
           where (entity = 'equipment.item' and entity_id = any($1))
              or (parent_entity = 'equipment.item' and parent_id = any($1))"#,
    )
    .bind(ids)
    .execute(&mut *tx)
    .await?;
    let count = sqlx::query("delete from equipment.item where id::text = any($1) and status = 'retired'")
        .bind(ids)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(count)
}

/// Nest `MasterdataData.anonymizeFile` (cascade to other modules, names stay).
async fn anonymize_person_files(pool: &PgPool, ids: &[String]) -> Result<u64, sqlx::Error> {
    if ids.is_empty() {
        return Ok(0);
    }
    let pending: Vec<String> = sqlx::query_scalar(
        "select id::text from masterdata.person where id::text = any($1) and file_anonymized_at is null",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    if pending.is_empty() {
        return Ok(0);
    }
    for id in &pending {
        // Contact + file fields (Nest clearContact + clearFile).
        sqlx::query(
            r#"update masterdata.person set
                 salutation = '', title = '', nickname = '', street = '', postal_code = '', city = '',
                 phone_private = '', phone_mobile = '', phone_work = '', email = '', birth_date = null,
                 birth_place = '', employer = null, bank = null, notes = '',
                 driver_license = '{"classes":[],"restrictions":"","notes":""}'::jsonb,
                 file_anonymized_at = now()
               where id::text = $1"#,
        )
        .bind(id)
        .execute(pool)
        .await?;
        for table in [
            "masterdata.person_qualification",
            "masterdata.honor_award",
            "masterdata.office_assignment",
            "masterdata.rest_period",
            "masterdata.course_attendance",
            "masterdata.course_nomination",
            "masterdata.driver_license_check",
            "masterdata.driver_license_request",
            "masterdata.driver_license_token",
            "masterdata.person_device_token",
        ] {
            let sql = format!("delete from {table} where person_id::text = $1");
            sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(id).execute(pool).await?;
        }
        sqlx::query(
            r#"delete from core.history
               where (entity = 'masterdata.person' and entity_id = $1)
                  or (parent_entity = 'masterdata.person' and parent_id = $1)"#,
        )
        .bind(id)
        .execute(pool)
        .await?;
    }
    crate::person_data::anonymize(pool, &pending, Some("masterdata")).await?;
    Ok(pending.len() as u64)
}

/// Whether the category is processed by the Rust run / execute API.
/// Localized display name of a retention category (for audit references).
pub fn category_display_name(key: &str) -> Option<serde_json::Value> {
    CATEGORY_API.iter().find(|c| c.key == key).map(|c| {
        serde_json::json!({ "de": c.name_de, "en": c.name_en })
    })
}

/// Single-language category label for ZIP export / UI.
pub fn category_label(key: &str, language: &str) -> String {
    CATEGORY_API
        .iter()
        .find(|c| c.key == key)
        .map(|c| if language == "en" { c.name_en } else { c.name_de }.to_string())
        .unwrap_or_else(|| key.to_string())
}

pub fn is_ported_category(key: &str) -> bool {
    CATEGORIES.iter().any(|c| c.key == key)
}

/// Executes the final action for records of a ported category (Nest `definition.execute` via cases).
pub async fn execute_category_records(
    pool: &PgPool,
    category_key: &str,
    ids: &[String],
    action: &str,
    rules: &HashMap<String, Rule>,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    let Some(category) = CATEGORIES.iter().find(|c| c.key == category_key) else {
        return Ok(0);
    };
    execute_records(pool, category, ids, action, rules, now).await
}

/// Nest `blocked` for a category (own + dependents). Public for the HTTP execute path.
pub async fn blocked_codes(
    pool: &PgPool,
    category_key: &str,
    ids: &[String],
    action: &str,
) -> Result<HashMap<String, String>, sqlx::Error> {
    crate::retention_module_cats::blocked_by(pool, category_key, ids, action).await
}

// ----- Cases -----

/// An open case of a record.
struct OpenCase {
    id: Uuid,
    status: String,
    deferred_until: Option<String>,
    /// Loaded for Nest parity; apply refreshes `blocked_by` from dependents each run.
    #[allow(dead_code)]
    blocked_by: Option<String>,
}

/// Fields of a case for the history: never the hidden names.
const HIDDEN: [&str; 2] = ["label", "neutralLabel"];
/// Fields Nest does not set when it creates a case (`undefined`, left out of the first history entry).
const UNSET_ON_CREATE: [&str; 10] = [
    "offerId",
    "offeredAt",
    "archive",
    "offerNote",
    "decidedOn",
    "decisionNote",
    "deferredUntil",
    "deferReason",
    "executedAt",
    "executedAction",
];

/// Runs `update` on a case and writes the history entry of the change (nothing if no historized field changed).
async fn update_case(
    tx: &mut sqlx::PgConnection,
    id: Uuid,
    update: sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>,
) -> Result<(), anyhow::Error> {
    let before = history::load_fields(tx, "core.retention_case", id, &[], &HIDDEN).await?;
    update.execute(&mut *tx).await?;
    let Some(before) = before else { return Ok(()) };
    let Some(after) = history::load_fields(tx, "core.retention_case", id, &[], &HIDDEN).await? else {
        return Ok(());
    };
    if let Some(changes) = history::updated_changes(&before, &after) {
        history::record_history(
            tx,
            &HistoryActor::system(),
            history::HistoryEntry { entity: HISTORY_ENTITY, entity_id: id.to_string(), parent: None, action: history::UPDATED, changes },
        )
        .await?;
        history::bump_version(tx, "core.retention_case", id).await?;
    }
    Ok(())
}

/// Creates the cases of due records, or processes them right away when the rule acts directly (Nest `apply`).
/// Returns (records processed, cases created).
async fn apply(
    pool: &PgPool,
    planned: &Planned,
    candidates: &[Candidate],
    rules: &HashMap<String, Rule>,
    now: DateTime<Utc>,
) -> Result<(u64, u64), anyhow::Error> {
    let category = planned.category.key;
    let rule = &planned.rule;
    let direct = rule.direct();
    let action = rule.action.clone();
    let today = berlin_today();
    let (mut executed, mut created) = (0u64, 0u64);
    for part in candidates.chunks(CHUNK) {
        let ids: Vec<String> = part.iter().map(|c| c.id.clone()).collect();
        let rows = sqlx::query(
            r#"select id, record_id, status, deferred_until, blocked_by from core.retention_case
               where category = $1 and record_id = any($2) and status = any($3)"#,
        )
        .bind(category)
        .bind(&ids)
        .bind(OPEN.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        .fetch_all(pool)
        .await?;
        let mut open: HashMap<String, OpenCase> = rows
            .iter()
            .map(|r| {
                (
                    r.get::<String, _>("record_id"),
                    OpenCase {
                        id: r.get("id"),
                        status: r.get("status"),
                        deferred_until: r.get("deferred_until"),
                        blocked_by: r.get("blocked_by"),
                    },
                )
            })
            .collect();
        let block_action = if direct {
            action.clone()
        } else {
            rule.after_decision.clone().unwrap_or_else(|| action.clone())
        };
        let need_block = direct || rule.after_decision.as_deref() == Some("delete") || rule.action == "delete";
        let blocking = if need_block {
            crate::retention_module_cats::blocked_by(pool, category, &ids, &block_action).await?
        } else {
            HashMap::new()
        };
        let mut tx = pool.begin().await?;
        // A deferred case comes back on its day.
        for case in open.values_mut() {
            if case.status == "deferred" && case.deferred_until.as_deref().is_some_and(|d| d <= today.as_str()) {
                update_case(&mut tx, case.id, sqlx::query("update core.retention_case set status = 'due' where id = $1").bind(case.id)).await?;
                case.status = "due".into();
            }
        }
        if direct {
            // Without an open case (or with a due one, e.g. blocked before): processed now unless still blocked.
            let ready: Vec<&Candidate> = part
                .iter()
                .filter(|c| !blocking.contains_key(&c.id) && open.get(&c.id).map_or(true, |case| case.status == "due"))
                .collect();
            if !ready.is_empty() {
                let ready_ids: Vec<String> = ready.iter().map(|c| c.id.clone()).collect();
                // The records are removed outside of the case transaction, like Nest (cases are flushed afterwards).
                executed += execute_records(pool, planned.category, &ready_ids, &action, rules, now).await?;
                for c in ready {
                    let Some(case) = open.get_mut(&c.id) else { continue };
                    update_case(
                        &mut tx,
                        case.id,
                        sqlx::query(
                            r#"update core.retention_case set status = 'done', label = $2, neutral_label = $2, blocked_by = null,
                                   executed_at = now(), executed_action = $3 where id = $1"#,
                        )
                        .bind(case.id)
                        .bind(&c.neutral_label)
                        .bind(&action),
                    )
                    .await?;
                    case.status = "done".into();
                }
            }
        }
        for candidate in part {
            let blocked_by = blocking.get(&candidate.id).cloned();
            if let Some(case) = open.get(&candidate.id) {
                if case.status == "due" {
                    update_case(
                        &mut tx,
                        case.id,
                        sqlx::query("update core.retention_case set blocked_by = $2 where id = $1")
                            .bind(case.id)
                            .bind(&blocked_by),
                    )
                    .await?;
                }
                continue;
            }
            // Processed right away and not blocked: no case, the audit log counts it.
            if direct && blocked_by.is_none() {
                continue;
            }
            let id = Uuid::now_v7();
            let due_since = add_years(&candidate.event_date, planned.years).unwrap_or_else(|| candidate.event_date.clone());
            sqlx::query(
                r#"insert into core.retention_case
                   (id, category, rule_key, record_id, label, neutral_label, reason, event_date, due_since, attachments,
                    status, action, after_decision, special_case, blocked_by, created_at, version)
                   values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'due', $11, $12, $13, $14, now(), 1)"#,
            )
            .bind(id)
            .bind(category)
            .bind(&planned.rule_key)
            .bind(&candidate.id)
            .bind(&candidate.label)
            .bind(&candidate.neutral_label)
            .bind(&candidate.reason)
            .bind(&candidate.event_date)
            .bind(due_since)
            .bind(candidate.attachments)
            .bind(&rule.action)
            .bind(&rule.after_decision)
            .bind(rule.special_case)
            .bind(&blocked_by)
            .execute(&mut *tx)
            .await?;
            let mut fields = history::load_fields(&mut tx, "core.retention_case", id, &[], &HIDDEN).await?.unwrap_or_default();
            for name in UNSET_ON_CREATE {
                fields.remove(name);
            }
            history::record_history(
                &mut tx,
                &HistoryActor::system(),
                history::HistoryEntry {
                    entity: HISTORY_ENTITY,
                    entity_id: id.to_string(),
                    parent: None,
                    action: history::CREATED,
                    changes: history::created_changes(&fields),
                },
            )
            .await?;
            created += 1;
        }
        tx.commit().await?;
    }
    Ok((executed, created))
}

// ----- Technical rules and the run -----

/// Technical clean-up rules without settings (Nest `registry.register`): `core.imports`, `core.rate-limits`,
/// `mp-feuer.rows`, `mp-feuer.messages`. Returns key and number of rows.
async fn technical_rules(pool: &PgPool, dry_run: bool) -> Result<Vec<(&'static str, i64)>, sqlx::Error> {
    let mut counts = Vec::new();
    // Uploaded import files hold personal data; nobody needs them after a day (`IMPORT_EXPIRY_MS`).
    counts.push((
        "core.imports",
        if dry_run {
            sqlx::query_scalar("select count(*) from core.import_upload where created_at < now() - interval '24 hours'")
                .fetch_one(pool)
                .await?
        } else {
            sqlx::query("delete from core.import_upload where created_at < now() - interval '24 hours'")
                .execute(pool)
                .await?
                .rows_affected() as i64
        },
    ));
    // Counters hold usernames and addresses (hashed); they are not needed after a day.
    let rate_where = "updated_at < now() - interval '24 hours' and (blocked_until is null or blocked_until < now())";
    counts.push((
        "core.rate-limits",
        if dry_run {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from core.rate_limit where {rate_where}"))).fetch_one(pool).await?
        } else {
            sqlx::query(sqlx::AssertSqlSafe(format!("delete from core.rate_limit where {rate_where}"))).execute(pool).await?.rows_affected() as i64
        },
    ));
    // Rows of MP-Feuer runs older than 7 days (`ROWS_EXPIRY_MS`); running runs stay.
    let rows_where = "run_id in (select id from mp_feuer.run where created_at < now() - interval '7 days' \
                      and status not in ('dry-running', 'applying')) and rows is not null";
    counts.push((
        "mp-feuer.rows",
        if dry_run {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from mp_feuer.run_dataset where {rows_where}"))).fetch_one(pool).await?
        } else {
            sqlx::query(sqlx::AssertSqlSafe(format!("update mp_feuer.run_dataset set rows = null where {rows_where}")))
                .execute(pool)
                .await?
                .rows_affected() as i64
        },
    ));
    // Result messages of runs after `MESSAGES_KEEP_DAYS` (90), not yet removed.
    let messages_where = "messages_removed_at is null and status not in ('dry-running', 'applying') \
                          and (finished_at < now() - interval '90 days' or (finished_at is null and created_at < now() - interval '90 days'))";
    let removed: i64 = if dry_run {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from mp_feuer.run where {messages_where}"))).fetch_one(pool).await?
    } else {
        let ids: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select id from mp_feuer.run where {messages_where}"))).fetch_all(pool).await?;
        if !ids.is_empty() {
            let mut tx = pool.begin().await?;
            sqlx::query("update mp_feuer.run_dataset set results = '[]'::jsonb, rows = null where run_id = any($1)")
                .bind(&ids)
                .execute(&mut *tx)
                .await?;
            sqlx::query("update mp_feuer.run set messages_removed_at = now() where id = any($1)")
                .bind(&ids)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        ids.len() as i64
    };
    counts.push(("mp-feuer.messages", removed));
    Ok(counts)
}

/// Result of a run (Nest `RetentionResult`).
#[derive(Debug, Default, Clone)]
pub struct RunResult {
    pub dry_run: bool,
    pub counts: BTreeMap<String, i64>,
    pub cases: BTreeMap<String, i64>,
    pub effective_years: BTreeMap<String, i64>,
    pub warnings: Vec<&'static str>,
}

impl RunResult {
    /// One line for the job state.
    pub fn summary(&self) -> String {
        let processed: i64 = self.counts.values().sum();
        let cases: i64 = self.cases.values().sum();
        if UNPORTED_CATEGORIES.is_empty() {
            format!(
                "retention: {processed} records processed, {cases} cases created, {} warning(s)",
                self.warnings.len()
            )
        } else {
            format!(
                "retention: {processed} records processed, {cases} cases created, {} warning(s); {} Nest categories not ported ({})",
                self.warnings.len(),
                UNPORTED_CATEGORIES.len(),
                UNPORTED_CATEGORIES.join(", ")
            )
        }
    }
}

/// Nest `RetentionService.run`: technical rules, then the ported categories by their rules, then the stale cases and
/// the audit entry. `overrides` (dry-run only) replaces the stored section for the plan.
pub async fn run(pool: &PgPool, dry_run: bool, overrides: Option<&Value>) -> anyhow::Result<RunResult> {
    let now = Utc::now();
    let stored: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'retention'")
        .fetch_optional(pool)
        .await?;
    let section = if dry_run { overrides.or(stored.as_ref()) } else { stored.as_ref() };
    let rules = parse_rules(section);
    let training_types = crate::retention_module_cats::training_session_type_keys(pool).await.unwrap_or_default();
    let mut optional_subtypes: HashMap<&str, Vec<String>> = HashMap::new();
    optional_subtypes.insert("training.sessions", training_types);
    let (planned, warnings, effective_years) = plan(&rules, now, &optional_subtypes);
    let mut result = RunResult { dry_run, warnings, effective_years, ..Default::default() };
    for (key, count) in technical_rules(pool, dry_run).await? {
        result.counts.insert(key.to_string(), count);
    }

    let mut seen: HashSet<(String, String)> = HashSet::new();
    for row in &planned {
        let key = row.rule_key.clone();
        if row.rule.direct() && row.category.bulk {
            let count = if dry_run {
                bulk_count(pool, row.category, row.cutoff).await?.unwrap_or(0)
            } else {
                bulk_run(pool, row.category, row.cutoff).await?.unwrap_or(0) as i64
            };
            result.counts.insert(key, count);
            continue;
        }
        let found = candidates(pool, row).await?;
        if dry_run {
            result.counts.insert(key, found.len() as i64);
            continue;
        }
        for c in &found {
            seen.insert((row.category.key.to_string(), c.id.clone()));
        }
        let (executed, created) = apply(pool, row, &found, &rules, now).await?;
        result.counts.insert(key.clone(), executed as i64);
        result.cases.insert(key, created as i64);
    }
    if !dry_run {
        // Due cases whose record is no longer due (rule changed, record deleted elsewhere) leave the list; cases with
        // steps stay. Only cases of the ported categories: Nest owns the others.
        let ported: Vec<String> = CATEGORIES.iter().map(|c| c.key.to_string()).collect();
        let due = sqlx::query("select id, category, record_id from core.retention_case where status = 'due' and category = any($1)")
            .bind(&ported)
            .fetch_all(pool)
            .await?;
        let stale: Vec<Uuid> = due
            .iter()
            .filter(|r| !seen.contains(&(r.get::<String, _>("category"), r.get::<String, _>("record_id"))))
            .map(|r| r.get("id"))
            .collect();
        if !stale.is_empty() {
            sqlx::query("delete from core.retention_case where id = any($1)").bind(&stale).execute(pool).await?;
        }
        let changed = result.counts.values().chain(result.cases.values()).any(|c| *c > 0);
        if changed {
            sqlx::query(
                r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
                   values ($1, now(), null, null, 'retention.retention-applied', $2)"#,
            )
            .bind(Uuid::now_v7())
            .bind(json!({ "counts": result.counts, "cases": result.cases }))
            .execute(pool)
            .await?;
        }
    }
    Ok(result)
}

/// Nest `GET /retention/categories`: metadata for settings and the list „Aussonderung“.
pub async fn categories_dto(pool: &PgPool) -> Result<Vec<Value>, sqlx::Error> {
    let mut out = Vec::new();
    for meta in CATEGORY_API {
        let subtypes = if meta.key == "incidents.incidents" {
            vec![json!({
                "key": "special",
                "name": { "de": "Einsätze mit Besonderheiten", "en": "Incidents with special features" },
                "description": {
                    "de": "Wachbuch: Verletzte oder Tote, Kostenersatz, Kat-Einsatz oder „30 Jahre aufbewahren (Sonderfall)“",
                    "en": "Station log: injured or dead, cost recovery, disaster operation or „keep for 30 years (special case)“"
                }
            })]
        } else if meta.key == "training.sessions" {
            let rows = sqlx::query("select key, name from training.session_type order by sort_order asc, key asc")
                .fetch_all(pool)
                .await
                .unwrap_or_else(crate::error::log_default);
            rows.iter()
                .map(|r| {
                    let name: Value = r.get("name");
                    json!({ "key": r.get::<String, _>("key"), "name": name, "description": Value::Null })
                })
                .collect()
        } else {
            Vec::new()
        };
        let default_rule = match &meta.default {
            Some(d) => json!({
                "years": d.years,
                "action": d.action,
                "afterDecision": d.after_decision,
                "specialCase": d.special_case,
                "note": ""
            }),
            None => json!({
                "years": Value::Null,
                "action": "none",
                "afterDecision": Value::Null,
                "specialCase": false,
                "note": ""
            }),
        };
        out.push(json!({
            "key": meta.key,
            "module": meta.module,
            "name": { "de": meta.name_de, "en": meta.name_en },
            "description": meta.description_de.map(|de| json!({ "de": de, "en": meta.description_en.unwrap_or("") })),
            "event": { "de": meta.event_de, "en": meta.event_en },
            "actions": meta.actions,
            "subtypeMode": meta.subtype_mode,
            "subtypes": subtypes,
            "otherName": meta.other_name_de.map(|de| json!({ "de": de, "en": meta.other_name_en.unwrap_or("") })),
            "financial": meta.financial,
            "defaultRule": default_rule,
            "atLeastAs": meta.at_least_as,
        }));
    }
    Ok(out)
}

struct CategoryApi {
    key: &'static str,
    module: &'static str,
    name_de: &'static str,
    name_en: &'static str,
    description_de: Option<&'static str>,
    description_en: Option<&'static str>,
    event_de: &'static str,
    event_en: &'static str,
    actions: &'static [&'static str],
    subtype_mode: &'static str,
    other_name_de: Option<&'static str>,
    other_name_en: Option<&'static str>,
    financial: bool,
    default: Option<DefaultRule>,
    at_least_as: Option<&'static str>,
}

/// All Nest retention categories for the settings API (ported + still-open).
static CATEGORY_API: &[CategoryApi] = &[
    CategoryApi {
        key: "core.audit",
        module: "core",
        name_de: "Audit-Log",
        name_en: "Audit log",
        description_de: Some("Datenerfassungsprotokolle: Anmeldungen, Rechte, Exporte, Importe"),
        description_en: Some("Data recording logs: logins, permissions, exports, imports"),
        event_de: "Eintrag",
        event_en: "Entry",
        actions: &["delete"],
        subtype_mode: "fixed",
        other_name_de: None,
        other_name_en: None,
        financial: false,
        default: Some(DefaultRule { years: 2, action: "delete", after_decision: None, special_case: false }),
        at_least_as: None,
    },
    CategoryApi {
        key: "core.history",
        module: "core",
        name_de: "Historie und Versionen",
        name_en: "History and versions",
        description_de: Some("Änderungen aller Datensätze"),
        description_en: Some("Changes of all records"),
        event_de: "Eintrag",
        event_en: "Entry",
        actions: &["delete", "none"],
        subtype_mode: "fixed",
        other_name_de: None,
        other_name_en: None,
        financial: false,
        default: None,
        at_least_as: None,
    },
    CategoryApi {
        key: "core.locked-accounts",
        module: "core",
        name_de: "Gesperrte Benutzer ohne Person",
        name_en: "Locked users without person",
        description_de: None,
        description_en: None,
        event_de: "Sperre",
        event_en: "Lock",
        actions: &["anonymize", "none"],
        subtype_mode: "fixed",
        other_name_de: None,
        other_name_en: None,
        financial: false,
        default: Some(DefaultRule { years: 2, action: "anonymize", after_decision: None, special_case: false }),
        at_least_as: None,
    },
    CategoryApi {
        key: "backup.run-log",
        module: "backup",
        name_de: "Protokoll der Datensicherung",
        name_en: "Protocol of the backup",
        description_de: None,
        description_en: None,
        event_de: "Löschung bzw. Ende",
        event_en: "Deletion or end",
        actions: &["delete"],
        subtype_mode: "fixed",
        other_name_de: None,
        other_name_en: None,
        financial: false,
        default: Some(DefaultRule { years: 1, action: "delete", after_decision: None, special_case: false }),
        at_least_as: None,
    },
    CategoryApi {
        key: "privacy.access-reports",
        module: "privacy",
        name_de: "Nachweise der Auskünfte",
        name_en: "Records of access reports",
        description_de: None,
        description_en: None,
        event_de: "Erstellung",
        event_en: "Creation",
        actions: &["delete", "none"],
        subtype_mode: "fixed",
        other_name_de: None,
        other_name_en: None,
        financial: false,
        default: Some(DefaultRule { years: 3, action: "delete", after_decision: None, special_case: false }),
        at_least_as: None,
    },
    CategoryApi {
        key: "privacy.access-log",
        module: "privacy",
        name_de: "Leseprotokoll",
        name_en: "Read log",
        description_de: None,
        description_en: None,
        event_de: "Tag des Zugriffs",
        event_en: "Day of the access",
        actions: &["delete"],
        subtype_mode: "fixed",
        other_name_de: None,
        other_name_en: None,
        financial: false,
        default: Some(DefaultRule { years: 1, action: "delete", after_decision: None, special_case: false }),
        at_least_as: None,
    },
    CategoryApi {
        key: "privacy.breaches",
        module: "privacy",
        name_de: "Dokumentation der Datenpannen",
        name_en: "Documentation of data breaches",
        description_de: None,
        description_en: None,
        event_de: "Abschluss",
        event_en: "Closing",
        actions: &["offer-archive", "delete", "none"],
        subtype_mode: "fixed",
        other_name_de: None,
        other_name_en: None,
        financial: false,
        default: Some(DefaultRule { years: 5, action: "delete", after_decision: None, special_case: true }),
        at_least_as: None,
    },
    CategoryApi {
        key: "masterdata.person-core",
        module: "masterdata",
        name_de: "Grunddaten Ausgeschiedener",
        name_en: "Basic data of former members",
        description_de: Some("Personalstammrolle"),
        description_en: Some("Personnel register"),
        event_de: "Austritt",
        event_en: "Leaving",
        actions: &["offer-archive", "anonymize", "none"],
        subtype_mode: "fixed",
        other_name_de: None,
        other_name_en: None,
        financial: false,
        default: None,
        at_least_as: Some("masterdata.person-file"),
    },
    CategoryApi {
        key: "masterdata.person-file",
        module: "masterdata",
        name_de: "Personalakte Ausgeschiedener",
        name_en: "Personnel file of former members",
        description_de: None,
        description_en: None,
        event_de: "Austritt",
        event_en: "Leaving",
        actions: &["offer-archive", "anonymize", "none"],
        subtype_mode: "fixed",
        other_name_de: None,
        other_name_en: None,
        financial: false,
        default: None,
        at_least_as: None,
    },
    CategoryApi {
        key: "masterdata.vehicles-retired",
        module: "masterdata",
        name_de: "Ausgesonderte Fahrzeuge",
        name_en: "Retired vehicles",
        description_de: None,
        description_en: None,
        event_de: "Außerdienststellung",
        event_en: "Decommissioning",
        actions: &["offer-archive", "delete", "none"],
        subtype_mode: "fixed",
        other_name_de: None,
        other_name_en: None,
        financial: false,
        default: None,
        at_least_as: None,
    },
    CategoryApi {
        key: "incidents.incidents",
        module: "incidents",
        name_de: "Einsätze",
        name_en: "Incidents",
        description_de: None,
        description_en: None,
        event_de: "Alarm",
        event_en: "Alarm",
        actions: &["offer-archive", "anonymize", "delete", "none"],
        subtype_mode: "fixed",
        other_name_de: Some("Übrige Einsätze"),
        other_name_en: Some("Other incidents"),
        financial: false,
        default: None,
        at_least_as: None,
    },
    CategoryApi {
        key: "incidents.involved-parties",
        module: "incidents",
        name_de: "Angaben zu Beteiligten von Einsätzen",
        name_en: "Data of persons involved in incidents",
        description_de: None,
        description_en: None,
        event_de: "Alarm",
        event_en: "Alarm",
        actions: &["anonymize", "none"],
        subtype_mode: "fixed",
        other_name_de: None,
        other_name_en: None,
        financial: false,
        default: None,
        at_least_as: None,
    },
    CategoryApi {
        key: "training.sessions",
        module: "training",
        name_de: "Dienste",
        name_en: "Sessions",
        description_de: None,
        description_en: None,
        event_de: "Beginn",
        event_en: "Start",
        actions: &["offer-archive", "delete", "none"],
        subtype_mode: "optional",
        other_name_de: Some("Übrige Dienste"),
        other_name_en: Some("Other sessions"),
        financial: false,
        default: None,
        at_least_as: None,
    },
    CategoryApi {
        key: "equipment.retired",
        module: "equipment",
        name_de: "Ausgesonderte Geräte",
        name_en: "Retired equipment",
        description_de: None,
        description_en: None,
        event_de: "Aussonderung",
        event_en: "Retirement",
        actions: &["offer-archive", "delete", "none"],
        subtype_mode: "fixed",
        other_name_de: None,
        other_name_en: None,
        financial: false,
        default: None,
        at_least_as: None,
    },
    CategoryApi {
        key: "cost-recovery.notices",
        module: "cost-recovery",
        name_de: "Kostenbescheide",
        name_en: "Cost notices",
        description_de: None,
        description_en: None,
        event_de: "Erledigung (Zahlung, Aufhebung)",
        event_en: "Settlement (payment, cancellation)",
        actions: &["offer-archive", "delete", "none"],
        subtype_mode: "fixed",
        other_name_de: None,
        other_name_en: None,
        financial: true,
        default: None,
        at_least_as: None,
    },
    CategoryApi {
        key: "compensation.runs",
        module: "compensation",
        name_de: "Auszahlungsläufe der Entschädigung",
        name_en: "Compensation payout runs",
        description_de: None,
        description_en: None,
        event_de: "Auszahlung",
        event_en: "Payout",
        actions: &["offer-archive", "delete", "none"],
        subtype_mode: "fixed",
        other_name_de: None,
        other_name_en: None,
        financial: true,
        default: None,
        at_least_as: None,
    },
    CategoryApi {
        key: "mp-feuer.run-reports",
        module: "mp-feuer",
        name_de: "Laufberichte der Datenübernahme aus MP-Feuer",
        name_en: "Run reports of the data transfer from MP-Feuer",
        description_de: None,
        description_en: None,
        event_de: "Ende des Laufs",
        event_en: "End of the run",
        actions: &["delete", "none"],
        subtype_mode: "fixed",
        other_name_de: None,
        other_name_en: None,
        financial: false,
        default: Some(DefaultRule { years: 1, action: "delete", after_decision: None, special_case: false }),
        at_least_as: None,
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    fn at(y: i32, m: u32, d: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, 12, 0, 0).unwrap()
    }

    #[test]
    fn rule_defaults_and_validation() {
        assert_eq!(Rule::from_value(&json!({})), Rule::none());
        let rule = Rule::from_value(&json!({ "years": 3, "action": "delete" }));
        assert!(rule.active() && rule.direct());
        // years out of range -> no period
        assert!(!Rule::from_value(&json!({ "years": 0, "action": "delete" })).active());
        // offer-archive needs the decision after the archive
        assert_eq!(Rule::from_value(&json!({ "years": 3, "action": "offer-archive" })), Rule::none());
        let offer = Rule::from_value(&json!({ "years": 3, "action": "offer-archive", "afterDecision": "anonymize" }));
        assert!(!offer.direct());
        assert_eq!(offer.final_action(), "anonymize");
        assert!(!Rule::from_value(&json!({ "years": 1, "action": "delete", "specialCase": true })).direct());
    }

    #[test]
    fn default_rules_apply_without_stored_rules() {
        let optional = HashMap::new();
        let (planned, warnings, _) = plan(&HashMap::new(), at(2026, 11, 25), &optional);
        let keys: Vec<&str> = planned.iter().map(|p| p.rule_key.as_str()).collect();
        // history and categories without defaults stay inactive; mp-feuer has a default.
        assert_eq!(
            keys,
            [
                "core.audit",
                "core.locked-accounts",
                "backup.run-log",
                "privacy.access-reports",
                "privacy.access-log",
                "privacy.breaches",
                "mp-feuer.run-reports"
            ]
        );
        assert!(warnings.is_empty());
        let audit = &planned[0];
        assert_eq!(audit.years, 2);
        assert_eq!(audit.cutoff, at(2024, 11, 25));
        // breaches: special case by default, so they become cases
        assert!(!planned.iter().find(|p| p.category.key == "privacy.breaches").unwrap().rule.direct());
    }

    #[test]
    fn stored_rule_overrides_default_and_checks_the_actions() {
        let stored = json!({ "retention": {
            "core.audit": { "years": 5, "action": "delete" },
            "core.history": { "years": 1, "action": "anonymize" },
            "backup.run-log": { "action": "none" },
        }});
        let rules = parse_rules(Some(&stored));
        let optional = HashMap::new();
        let (planned, warnings, _) = plan(&rules, at(2026, 11, 25), &optional);
        let audit = planned.iter().find(|p| p.category.key == "core.audit").unwrap();
        assert_eq!(audit.years, 5);
        // history does not allow `anonymize`
        assert!(planned.iter().all(|p| p.category.key != "core.history"));
        assert_eq!(warnings, ["retention.actionNotAllowed"]);
        // switched off
        assert!(planned.iter().all(|p| p.category.key != "backup.run-log"));
    }

    #[test]
    fn incident_and_training_subtypes_plan_like_nest() {
        let stored = json!({ "retention": {
            "incidents.incidents": { "years": 3, "action": "anonymize" },
            "incidents.incidents:special": { "years": 30, "action": "anonymize", "specialCase": true },
            "training.sessions": { "years": 5, "action": "delete" },
            "training.sessions:meeting": { "years": 30, "action": "delete" },
            "cost-recovery.notices": { "years": 10, "action": "delete" },
            "compensation.runs": { "years": 10, "action": "delete" },
        }});
        let rules = parse_rules(Some(&stored));
        let mut optional = HashMap::new();
        optional.insert("training.sessions", vec!["meeting".into(), "drill".into()]);
        let (planned, warnings, _) = plan(&rules, at(2026, 11, 25), &optional);
        let keys: Vec<&str> = planned.iter().map(|p| p.rule_key.as_str()).collect();
        assert!(keys.contains(&"incidents.incidents"));
        assert!(keys.contains(&"incidents.incidents:special"));
        assert!(keys.contains(&"training.sessions"));
        assert!(keys.contains(&"training.sessions:meeting"));
        assert!(!keys.iter().any(|k| *k == "training.sessions:drill"));
        let other = planned.iter().find(|p| p.rule_key == "training.sessions").unwrap();
        assert_eq!(other.own_subtypes, ["meeting"]);
        let special = planned.iter().find(|p| p.rule_key == "incidents.incidents:special").unwrap();
        assert!(!special.rule.direct());
        assert_eq!(special.years, 30);
        assert!(!warnings.contains(&"retention.deletedBeforeReferences"));
    }

    #[test]
    fn cutoff_and_due_dates_follow_the_nest_calendar_rules() {
        assert_eq!(cutoff_for(at(2024, 2, 29), 1), Utc.with_ymd_and_hms(2023, 3, 1, 12, 0, 0).unwrap());
        assert_eq!(cutoff_for(at(2026, 11, 25), 3), at(2023, 11, 25));
        assert_eq!(add_years("2024-02-29", 1).as_deref(), Some("2025-02-28"));
        assert_eq!(add_years("2024-02-29", 4).as_deref(), Some("2028-02-29"));
        assert_eq!(add_years("2020-06-01", 10).as_deref(), Some("2030-06-01"));
        assert_eq!(add_years("garbage", 1), None);
    }

    #[test]
    fn year_range_stops_at_the_cutoff() {
        let cutoff = at(2024, 6, 1);
        let (from, to) = year_range(2023, cutoff);
        assert_eq!(from, Utc.with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap());
        assert_eq!(to, Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap());
        assert_eq!(year_range(2024, cutoff).1, cutoff);
    }

    #[test]
    fn current_cutoff_uses_the_stored_period_then_the_default() {
        let rules = parse_rules(Some(&json!({ "retention": { "core.history": { "years": 4, "action": "delete" } } })));
        let now = at(2026, 11, 25);
        let history = CATEGORIES.iter().find(|c| c.key == "core.history").unwrap();
        let audit = CATEGORIES.iter().find(|c| c.key == "core.audit").unwrap();
        assert_eq!(current_cutoff(&rules, history, now), at(2022, 11, 25));
        assert_eq!(current_cutoff(&rules, audit, now), at(2024, 11, 25));
        // no period at all: nothing is due
        assert_eq!(current_cutoff(&HashMap::new(), history, now), DateTime::UNIX_EPOCH);
    }
}
