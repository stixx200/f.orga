//! Respiratory-protection write routes (Nest `EvidenceController` / `EvidenceService`): manual evidence (create,
//! quick entry for several persons, update, delete).
//!
//! Every change runs in one transaction and writes a `core.history` entry for the historized evidence entity with
//! `forga_core::history`; afterwards the traffic lights of the affected persons are checked
//! ([`refresh_and_notify`]: publish `status.changed` + pending red mail, like Nest `EvidenceService.refresh`).
//! Evidence from other modules stays read-only (`respiratory-protection.fromOtherModule`).

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use forga_core::access::{forbidden, grant, Grant};
use forga_core::access_log;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::digest::Language;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::events::{self, names, EventContext};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{self, HistoryActor};
use forga_core::notifications::{self, Notification};
use forga_core::validate::{berlin_today, check_date, invalid, parse_body, text};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::fitness::{
    add_months, evaluate_fitness, examination_months, minimum_kilojoules, FitnessEvidence, FitnessRule,
    QUALIFICATION_BREATHING_APPARATUS,
};

const READ: &str = "respiratory-protection.read";
const SELF: &str = "respiratory-protection.self";
const EVIDENCE: &str = "respiratory-protection.evidence";
const EXAMINATIONS: &str = "respiratory-protection.examinations";
const EXAMINATIONS_ACCESS_AREA: &str = "respiratory-protection.examinations";
const EVIDENCE_ENTITY: &str = "respiratory_protection.evidence";
const WEARER_STATUSES: [&str; 2] = ["active", "probation"];

const KINDS: &[&str] = &[
    "examination",
    "stress-exercise",
    "training-track",
    "briefing",
    "exercise",
    "incident",
    "chemical-suit",
];
const RESULTS: &[&str] = &["no-concerns", "no-concerns-limited", "no-concerns-conditional", "concerns"];
const GROUPS: &[&str] = &["up-to-5kg", "over-5kg"];
const DEVICES: &[&str] = &["compressed-air", "rebreather", "filter"];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/respiratory-protection/me", get(own_view))
        .route("/api/respiratory-protection/persons/{person_id}", get(person_view))
        .route("/api/respiratory-protection/evidence", post(create))
        .route("/api/respiratory-protection/evidence/quick", post(quick))
        .route(
            "/api/respiratory-protection/evidence/{id}",
            put(update).delete(remove),
        )
        .with_state(auth)
}

// ----- helpers -----

type Reply = ApiResult<(StatusCode, Json<Value>)>;

fn bad(code: &str, params: Value) -> ForgaError {
    ForgaError::bad_request(code).with_params(params)
}

/// CSRF and session (Nest: the evidence routes carry no `@RequirePermissions`, the service checks per person).
async fn session(auth: &AuthState, jar: &CookieJar, headers: &HeaderMap) -> ApiResult<AuthedUser> {
    let user = require_user(auth, jar, headers).await?;
    require_csrf_for(&user, headers)?;
    Ok(user)
}

fn check_uuid(path: &str, value: &str) -> ApiResult<()> {
    if value.len() == 36 && Uuid::parse_str(value).is_ok() {
        Ok(())
    } else {
        Err(invalid(path, "Invalid UUID"))
    }
}

fn one_of(path: &str, value: &str, options: &[&str]) -> ApiResult<()> {
    if options.contains(&value) {
        Ok(())
    } else {
        let list = options.iter().map(|o| format!("\"{o}\"")).collect::<Vec<_>>().join("|");
        Err(invalid(path, &format!("Invalid option: expected one of {list}")))
    }
}

fn range(path: &str, value: Option<i64>, max: Option<i64>) -> ApiResult<Option<i32>> {
    let Some(value) = value else { return Ok(None) };
    if value < 0 {
        return Err(invalid(path, "Too small: expected number to be >=0"));
    }
    if let Some(max) = max {
        if value > max {
            return Err(invalid(path, &format!("Too big: expected number to be <={max}")));
        }
    }
    Ok(Some(value as i32))
}

/// Setting `respiratory-protection.rule` over the defaults.
pub async fn load_rule(pool: &PgPool) -> ApiResult<FitnessRule> {
    let stored: Option<Value> =
        sqlx::query_scalar("select value from core.setting where section = 'respiratory-protection.rule'")
            .fetch_optional(pool)
            .await?;
    Ok(stored.map_or_else(FitnessRule::default, |v| FitnessRule::from_value(&v)))
}

// ----- permissions (department tree like Nest `computeGrants(…, subDepartments)`) -----

struct Scope<'a> {
    user: &'a AuthedUser,
    parents: HashMap<String, Option<String>>,
}

impl<'a> Scope<'a> {
    async fn load(pool: &PgPool, user: &'a AuthedUser) -> ApiResult<Scope<'a>> {
        let rows = sqlx::query("select id::text as id, parent_id::text as parent_id from masterdata.department")
            .fetch_all(pool)
            .await?;
        let parents = rows
            .into_iter()
            .map(|r| (r.get::<String, _>("id"), r.get::<Option<String>, _>("parent_id")))
            .collect();
        Ok(Self { user, parents })
    }

    fn can_in(&self, permission: &str, department_id: &str) -> bool {
        match grant(self.user, permission) {
            None => false,
            Some(Grant::Brigade) => true,
            Some(Grant::Departments(ids)) => {
                let mut current = Some(department_id.to_string());
                for _ in 0..64 {
                    let Some(id) = current else { return false };
                    if ids.contains(&id) {
                        return true;
                    }
                    current = self.parents.get(&id).cloned().flatten();
                }
                false
            }
        }
    }

    /// Nest `EvidenceService.can`: in one of the person's departments; without department brigade-wide only.
    fn can(&self, permission: &str, person: &Person) -> bool {
        if person.department_ids.is_empty() {
            grant(self.user, permission) == Some(Grant::Brigade)
        } else {
            person.department_ids.iter().any(|d| self.can_in(permission, d))
        }
    }
}

/// `respiratory-protection.examinations` waits for the second factor: `auth.stepUpRequired`, so the UI asks for the code.
async fn require_write(
    auth: &AuthState,
    scope: &Scope<'_>,
    user: &AuthedUser,
    person: &Person,
    kind: &str,
) -> ApiResult<()> {
    let permission = if kind == "examination" { EXAMINATIONS } else { EVIDENCE };
    if scope.can(permission, person) {
        return Ok(());
    }
    if auth.step_up_blocks(user, permission).await? {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled));
    }
    Err(forbidden(permission))
}

// ----- persons -----

/// `PersonSnapshot` as far as the evidence service needs it.
pub(crate) struct Person {
    pub(crate) id: String,
    status: String,
    pub(crate) birth_date: Option<String>,
    pub(crate) first_name: String,
    pub(crate) last_name: String,
    pub(crate) department_ids: Vec<String>,
    pub(crate) qualifications: Vec<String>,
}

impl Person {
    pub(crate) fn is_wearer(&self) -> bool {
        WEARER_STATUSES.contains(&self.status.as_str())
            && self.qualifications.iter().any(|q| q == QUALIFICATION_BREATHING_APPARATUS)
    }

    fn name(&self) -> String {
        format!("{} {}", self.first_name, self.last_name)
    }

    /// Nest digest / status subject label: `lastName, firstName`.
    pub(crate) fn subject_label(&self) -> String {
        format!("{}, {}", self.last_name, self.first_name)
    }
}

pub(crate) async fn load_persons(pool: &PgPool, ids: &[String]) -> ApiResult<Vec<Person>> {
    load_persons_on(pool, ids, None).await
}

/// Nest `PersonDirectory.snapshots(ids, date)`: memberships and qualifications as of a Berlin calendar day
/// (`None` = today / `current_date`).
pub(crate) async fn load_persons_on(pool: &PgPool, ids: &[String], as_of: Option<&str>) -> ApiResult<Vec<Person>> {
    let day = as_of.unwrap_or("current_date");
    // Bind a date when given; otherwise use SQL `current_date` via two query shapes.
    let rows = if let Some(date) = as_of {
        sqlx::query(
            r#"select p.id::text as id, p.first_name, p.last_name, p.birth_date::text as birth_date, p.status,
                      coalesce((select array_agg(distinct m.department_id::text)
                         from masterdata.membership m
                         where m.person_id = p.id and m."from"::text <= $2
                           and (m."to" is null or m."to"::text >= $2)), '{}') as department_ids,
                      coalesce((select array_agg(distinct q.qualification)
                         from masterdata.person_qualification q
                         where q.person_id = p.id and (q.valid_until is null or q.valid_until::text >= $2)), '{}') as qualifications
               from masterdata.person p
               where p.id::text = any($1)"#,
        )
        .bind(ids)
        .bind(date)
        .fetch_all(pool)
        .await?
    } else {
        let _ = day;
        sqlx::query(
            r#"select p.id::text as id, p.first_name, p.last_name, p.birth_date::text as birth_date, p.status,
                      coalesce((select array_agg(distinct m.department_id::text)
                         from masterdata.membership m
                         where m.person_id = p.id and m."from" <= current_date
                           and (m."to" is null or m."to" >= current_date)), '{}') as department_ids,
                      coalesce((select array_agg(distinct q.qualification)
                         from masterdata.person_qualification q
                         where q.person_id = p.id and (q.valid_until is null or q.valid_until >= current_date)), '{}') as qualifications
               from masterdata.person p
               where p.id::text = any($1)"#,
        )
        .bind(ids)
        .fetch_all(pool)
        .await?
    };
    Ok(rows
        .into_iter()
        .map(|r| Person {
            id: r.get("id"),
            status: r.get("status"),
            birth_date: r.get("birth_date"),
            first_name: r.get("first_name"),
            last_name: r.get("last_name"),
            department_ids: r.get("department_ids"),
            qualifications: r.get("qualifications"),
        })
        .collect())
}

/// Nest `EvidenceService.colors(personIds, date)` — traffic lights as of the alarm day.
pub async fn fitness_colors(pool: &PgPool, person_ids: &[String], date: &str) -> ApiResult<HashMap<String, String>> {
    if person_ids.is_empty() {
        return Ok(HashMap::new());
    }
    if forga_core::modules_api::load_inactive(pool)
        .await
        .contains("respiratory-protection")
    {
        return Ok(HashMap::new());
    }
    let rule = load_rule(pool).await?;
    let persons = load_persons_on(pool, person_ids, Some(date)).await?;
    let evidence_rows = sqlx::query(
        r#"select person_id, kind, date::text as date, valid_until::text as valid_until, kilojoules, passed, withdrawn,
                  examination_group, result
           from respiratory_protection.evidence
           where person_id = any($1)"#,
    )
    .bind(person_ids)
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default);
    let mut by_person: HashMap<String, Vec<FitnessEvidence>> = HashMap::new();
    for r in evidence_rows {
        let person_id: String = r.get("person_id");
        by_person.entry(person_id).or_default().push(FitnessEvidence {
            kind: r.get("kind"),
            date: r.get("date"),
            valid_until: r.get("valid_until"),
            kilojoules: r.get("kilojoules"),
            passed: r.get("passed"),
            withdrawn: r.get("withdrawn"),
            examination_group: r.get("examination_group"),
            result: r.get("result"),
        });
    }
    let mut out = HashMap::new();
    for person in persons {
        let evidence = by_person.get(&person.id).map(Vec::as_slice).unwrap_or(&[]);
        let (color, _, _) =
            evaluate_fitness(person.birth_date.as_deref(), &person.qualifications, evidence, &rule, date);
        out.insert(person.id, color);
    }
    Ok(out)
}

async fn load_person(pool: &PgPool, id: &str) -> ApiResult<Person> {
    load_persons(pool, &[id.to_string()])
        .await?
        .pop()
        .ok_or_else(ForgaError::not_found)
}

// ----- evidence -----

fn evidence_dto(r: &PgRow) -> Value {
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "personId": r.get::<String, _>("person_id"),
        "kind": r.get::<String, _>("kind"),
        "date": r.get::<String, _>("date"),
        "validUntil": r.get::<Option<String>, _>("valid_until"),
        "result": r.get::<Option<String>, _>("result"),
        "examiner": r.get::<String, _>("examiner"),
        "restrictions": r.get::<String, _>("restrictions"),
        "examinationGroup": r.get::<Option<String>, _>("examination_group"),
        "device": r.get::<Option<String>, _>("device"),
        "facility": r.get::<String, _>("facility"),
        "kilojoules": r.get::<Option<i32>, _>("kilojoules"),
        "passed": r.get::<Option<bool>, _>("passed"),
        "minutes": r.get::<Option<i32>, _>("minutes"),
        "note": r.get::<String, _>("note"),
        "source": r.get::<String, _>("source"),
        "sourceId": r.get::<Option<String>, _>("source_id"),
        "withdrawn": r.get::<bool, _>("withdrawn"),
        "version": r.get::<i32, _>("version"),
    })
}

const EVIDENCE_COLUMNS: &str = "id, person_id, kind, date, valid_until, result, examiner, restrictions, \
    examination_group, device, facility, kilojoules, passed, minutes, note, source, source_id, withdrawn, version";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EvidenceBody {
    person_id: String,
    kind: String,
    date: String,
    valid_until: Option<String>,
    result: Option<String>,
    examiner: Option<String>,
    restrictions: Option<String>,
    examination_group: Option<String>,
    device: Option<String>,
    facility: Option<String>,
    kilojoules: Option<i64>,
    passed: Option<bool>,
    minutes: Option<i64>,
    note: Option<String>,
}

/// `EvidenceInput` after parsing (defaults applied).
struct EvidenceInput {
    person_id: String,
    kind: String,
    date: String,
    valid_until: Option<String>,
    result: Option<String>,
    examiner: String,
    restrictions: String,
    examination_group: Option<String>,
    device: Option<String>,
    facility: String,
    kilojoules: Option<i32>,
    passed: Option<bool>,
    minutes: Option<i32>,
    note: String,
}

fn evidence_input(body: Value) -> ApiResult<EvidenceInput> {
    let body: EvidenceBody = parse_body(body)?;
    check_uuid("personId", &body.person_id)?;
    one_of("kind", &body.kind, KINDS)?;
    check_date("date", &body.date)?;
    if let Some(v) = &body.valid_until {
        check_date("validUntil", v)?;
    }
    if let Some(v) = &body.result {
        one_of("result", v, RESULTS)?;
    }
    if let Some(v) = &body.examination_group {
        one_of("examinationGroup", v, GROUPS)?;
    }
    if let Some(v) = &body.device {
        one_of("device", v, DEVICES)?;
    }
    Ok(EvidenceInput {
        examiner: text("examiner", body.examiner.as_deref().unwrap_or(""), 500)?,
        restrictions: text("restrictions", body.restrictions.as_deref().unwrap_or(""), 500)?,
        facility: text("facility", body.facility.as_deref().unwrap_or(""), 500)?,
        note: text("note", body.note.as_deref().unwrap_or(""), 500)?,
        kilojoules: range("kilojoules", body.kilojoules, Some(1000))?,
        minutes: range("minutes", body.minutes, Some(1440))?,
        person_id: body.person_id,
        kind: body.kind,
        date: body.date,
        valid_until: body.valid_until,
        result: body.result,
        examination_group: body.examination_group,
        device: body.device,
        passed: body.passed,
    })
}

/// Columns of manual evidence by kind (Nest `fields`).
struct Fields {
    date: String,
    valid_until: Option<String>,
    result: Option<String>,
    examiner: String,
    restrictions: String,
    examination_group: Option<String>,
    device: Option<String>,
    facility: String,
    kilojoules: Option<i32>,
    passed: Option<bool>,
    minutes: Option<i32>,
    note: String,
}

/// Work and duration of the Atemschutzstrecke from the rule; other kinds have no fixed values.
fn track_values(kind: &str, rule: &FitnessRule) -> (Option<i32>, Option<i32>) {
    if kind == "training-track" {
        (rule.track_kilojoules, rule.track_minutes)
    } else {
        (None, None)
    }
}

fn fields(input: &EvidenceInput, rule: &FitnessRule) -> Fields {
    let examination = input.kind == "examination";
    let measured = input.kind == "stress-exercise" || input.kind == "training-track";
    let (track_kj, track_minutes) = track_values(&input.kind, rule);
    Fields {
        date: input.date.clone(),
        valid_until: if examination { input.valid_until.clone() } else { None },
        result: if examination { input.result.clone() } else { None },
        examiner: if examination { input.examiner.clone() } else { String::new() },
        restrictions: if examination { input.restrictions.clone() } else { String::new() },
        examination_group: if examination { input.examination_group.clone() } else { None },
        device: if examination { None } else { input.device.clone() },
        facility: input.facility.clone(),
        kilojoules: if measured { input.kilojoules.or(track_kj) } else { None },
        passed: if measured { input.passed } else { None },
        minutes: input.minutes.or(track_minutes),
        note: input.note.clone(),
    }
}

/// Evidence lies today or in the past (Europe/Berlin).
fn check_not_future(date: &str) -> ApiResult<()> {
    if date > berlin_today().as_str() {
        return Err(bad("respiratory-protection.dateInFuture", json!({ "date": date })));
    }
    Ok(())
}

/// A stress exercise counts with at least the minimum work: unless failed it needs the kJ (or, without measurement, a
/// note with the reason), and not below the minimum.
fn check_kilojoules(
    rule: &FitnessRule,
    person: &Person,
    date: &str,
    kilojoules: Option<i32>,
    passed: Option<bool>,
    note: &str,
) -> ApiResult<()> {
    let name = person.name();
    if passed != Some(false) && kilojoules.is_none() && note.trim().is_empty() {
        return Err(bad("respiratory-protection.kilojoulesRequired", json!({ "name": name })));
    }
    let minimum = minimum_kilojoules(rule, person.birth_date.as_deref(), date);
    if passed == Some(true) && kilojoules.is_some_and(|kj| kj < minimum) {
        return Err(bad("respiratory-protection.belowMinimum", json!({ "minimum": minimum, "name": name })));
    }
    Ok(())
}

/// Plausibility of manual evidence: not in the future; an examination needs a result, "valid until" after the date and
/// at most the interval of the rule; a stress exercise needs the work in kJ.
fn check_input(input: &EvidenceInput, person: &Person, rule: &FitnessRule) -> ApiResult<()> {
    check_not_future(&input.date)?;
    if input.kind == "examination" {
        let Some(result) = input.result.as_deref() else {
            return Err(bad("respiratory-protection.resultRequired", json!({})));
        };
        if result == "no-concerns-limited" && input.valid_until.is_none() {
            return Err(bad("respiratory-protection.validUntilRequired", json!({})));
        }
        if let Some(valid_until) = &input.valid_until {
            if valid_until.as_str() <= input.date.as_str() {
                return Err(bad("respiratory-protection.validUntilNotAfterDate", json!({})));
            }
            let months = examination_months(
                rule,
                person.birth_date.as_deref(),
                &input.date,
                input.examination_group.as_deref(),
            );
            if let Some(max) = add_months(&input.date, months) {
                if valid_until.as_str() > max.as_str() {
                    return Err(bad("respiratory-protection.validUntilTooLate", json!({ "max": max })));
                }
            }
        }
    }
    if input.kind == "stress-exercise" {
        check_kilojoules(rule, person, &input.date, input.kilojoules, input.passed, &input.note)?;
    }
    Ok(())
}

// ----- traffic lights -----

/// Compares the traffic lights of the wearers among `person_ids` with the last known ones (Nest `refresh`): a change
/// to red marks the e-mail as pending; the first status of a person (or a first grey) stores nothing special.
pub async fn refresh(pool: &PgPool, person_ids: &[String]) -> ApiResult<Vec<StatusChange>> {
    let unique: Vec<String> = person_ids.iter().cloned().collect::<HashSet<_>>().into_iter().collect();
    if unique.is_empty() {
        return Ok(Vec::new());
    }
    let wearers: Vec<Person> = load_persons(pool, &unique).await?.into_iter().filter(Person::is_wearer).collect();
    if wearers.is_empty() {
        return Ok(Vec::new());
    }
    let rule = load_rule(pool).await?;
    let ids: Vec<String> = wearers.iter().map(|p| p.id.clone()).collect();
    let rows = sqlx::query(
        r#"select person_id, kind, date, valid_until, kilojoules, passed, withdrawn, examination_group, result
           from respiratory_protection.evidence where person_id = any($1)"#,
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    let mut by_person: HashMap<String, Vec<FitnessEvidence>> = HashMap::new();
    for r in rows {
        by_person.entry(r.get("person_id")).or_default().push(FitnessEvidence {
            kind: r.get("kind"),
            date: r.get("date"),
            valid_until: r.get("valid_until"),
            kilojoules: r.get("kilojoules"),
            passed: r.get("passed"),
            withdrawn: r.get("withdrawn"),
            examination_group: r.get("examination_group"),
            result: r.get("result"),
        });
    }
    let known: HashMap<String, String> = sqlx::query("select person_id, color from respiratory_protection.status where person_id = any($1)")
        .bind(&ids)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|r| (r.get("person_id"), r.get("color")))
        .collect();
    let today = berlin_today();
    let mut changes = Vec::new();
    let mut tx = pool.begin().await?;
    for person in &wearers {
        let evidence = by_person.get(&person.id).map(Vec::as_slice).unwrap_or(&[]);
        let (color, _, _) =
            evaluate_fitness(person.birth_date.as_deref(), &person.qualifications, evidence, &rule, &today);
        let previous = known.get(&person.id);
        if previous == Some(&color) || (previous.is_none() && color == "grey") {
            continue;
        }
        changes.push(StatusChange { person_id: person.id.clone(), previous: previous.cloned(), color: color.to_string() });
        if previous.is_some() {
            sqlx::query(
                "update respiratory_protection.status set color = $2, changed_at = now(), notify_pending = $3 where person_id = $1",
            )
            .bind(&person.id)
            .bind(&color)
            .bind(color == "red")
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "insert into respiratory_protection.status (person_id, color, changed_at, notify_pending) values ($1, $2, now(), false)",
            )
            .bind(&person.id)
            .bind(&color)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(changes)
}

/// A traffic light that changed in a [`refresh`] (Nest `StatusChangedEvent`; `previous` is `None` for the first status).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusChange {
    pub person_id: String,
    pub previous: Option<String>,
    pub color: String,
}

const NOTIFY: &str = "respiratory-protection.notify";

/// Nest `EvidenceService.refresh(personIds)`: update traffic lights, publish `status.changed`, send pending red mails
/// for the given persons (daily job uses [`send_pending`] with `None` for all pending).
pub async fn refresh_and_notify(auth: &AuthState, person_ids: &[String]) -> ApiResult<Vec<StatusChange>> {
    let changes = refresh(&auth.db.pool, person_ids).await?;
    publish_status_changes(auth, &changes).await;
    let _ = send_pending(auth, Some(person_ids)).await;
    Ok(changes)
}

/// Publishes Nest `RESPIRATORY_PROTECTION_EVENTS.statusChanged` for each change.
pub async fn publish_status_changes(auth: &AuthState, changes: &[StatusChange]) {
    let event_ctx = EventContext::from(auth);
    for change in changes {
        events::publish(
            &event_ctx,
            names::RESPIRATORY_STATUS_CHANGED,
            json!({ "personId": change.person_id, "previous": change.previous, "color": change.color }),
        )
        .await;
    }
}

/// Nest `sendPending`: pending red-wearer mails. `person_ids = None` → all pending (daily job);
/// otherwise only among those IDs. Returns (pending, sent).
pub async fn send_pending(auth: &AuthState, person_ids: Option<&[String]>) -> anyhow::Result<(usize, usize)> {
    let pool = &auth.db.pool;
    let pending: Vec<String> = match person_ids {
        Some(ids) if !ids.is_empty() => {
            sqlx::query_scalar(
                "select person_id from respiratory_protection.status \
                 where notify_pending = true and color = 'red' and person_id = any($1)",
            )
            .bind(ids)
            .fetch_all(pool)
            .await?
        }
        Some(_) => Vec::new(),
        None => {
            sqlx::query_scalar(
                "select person_id from respiratory_protection.status where notify_pending = true and color = 'red'",
            )
            .fetch_all(pool)
            .await?
        }
    };
    let mut done = 0;
    for person_id in &pending {
        if !notify_red(auth, person_id).await? {
            continue;
        }
        sqlx::query("update respiratory_protection.status set notify_pending = false where person_id = $1")
            .bind(person_id)
            .execute(pool)
            .await?;
        done += 1;
    }
    Ok((pending.len(), done))
}

fn notify_api_error(error: ForgaError) -> anyhow::Error {
    anyhow::anyhow!("{}", error.body.code)
}

/// Primary department of a person today: the primary membership, else the first current one.
async fn primary_department(pool: &PgPool, person_id: &str, today: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        r#"select department_id::text from masterdata.membership
           where person_id::text = $1 and "from"::text <= $2 and ("to" is null or "to"::text >= $2)
           order by "primary" desc, "from", id limit 1"#,
    )
    .bind(person_id)
    .bind(today)
    .fetch_optional(pool)
    .await
}

/// Nest `notifyRed`: mail to those of the primary department who are to be told when a wearer turns red. `false` if
/// there are recipients but no mail could be sent (e.g. the mail server is down): it is tried again with the next check.
async fn notify_red(auth: &AuthState, person_id: &str) -> anyhow::Result<bool> {
    let pool = &auth.db.pool;
    let Some(person) = sqlx::query("select first_name, last_name from masterdata.person where id::text = $1")
        .bind(person_id)
        .fetch_optional(pool)
        .await?
    else {
        return Ok(true);
    };
    // No e-mails about persons whose processing is restricted (Art. 18).
    if forga_core::privacy::is_restricted(pool, person_id)
        .await
        .map_err(notify_api_error)?
    {
        return Ok(true);
    }
    let name = format!("{} {}", person.get::<String, _>("first_name"), person.get::<String, _>("last_name"));
    let department = primary_department(pool, person_id, &berlin_today()).await?;
    if notifications::recipients(auth, NOTIFY, department.as_deref())
        .await
        .map_err(notify_api_error)?
        .is_empty()
    {
        return Ok(true);
    }
    // Health reference (data protection concept L18): by default without the name; f.orga shows who it is.
    let security: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'security'")
        .fetch_optional(pool)
        .await?;
    let without_names = security
        .as_ref()
        .and_then(|s| s.get("mailHealthWithoutNames"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let path = if without_names {
        "/respiratory-protection/overview".to_string()
    } else {
        format!("/masterdata/persons/{person_id}?tab=respiratory-protection")
    };
    let compose = |language: Language, recipient: &str| compose_red(language, recipient, &name, without_names);
    let sent = notifications::notify(
        auth,
        &Notification {
            permission: NOTIFY,
            department_id: department.as_deref(),
            action: "respiratory-protection.red-notified",
            details: json!({ "personId": person_id, "withoutNames": without_names }),
            path: Some(&path),
            compose: &compose,
        },
    )
    .await;
    Ok(sent > 0)
}

/// Subject and text of the mail to `recipient`.
pub(crate) fn compose_red(language: Language, recipient: &str, name: &str, without_names: bool) -> (String, String) {
    match (language, without_names) {
        (Language::De, true) => (
            "Atemschutz: Ein Geräteträger ist nicht mehr einsatzbereit".into(),
            format!(
                "Hallo {recipient},\n\ndie Atemschutztauglichkeit eines Geräteträgers Ihrer Abteilung ist auf Rot gewechselt. Wer betroffen ist und was fehlt, steht in f.orga unter „Atemschutz → Tauglichkeit“."
            ),
        ),
        (Language::En, true) => (
            "Respiratory protection: a wearer is no longer fit for duty".into(),
            format!(
                "Hello {recipient},\n\nthe respiratory protection status of a wearer of your department turned red. Who it is and what is missing is shown in f.orga under \"Respiratory protection → Fitness\"."
            ),
        ),
        (Language::De, false) => (
            format!("Atemschutz: {name} ist nicht mehr einsatzbereit"),
            format!(
                "Hallo {recipient},\n\ndie Atemschutztauglichkeit von {name} ist auf Rot gewechselt. Die fehlenden Nachweise stehen in der Personalakte im Reiter „Atemschutz“."
            ),
        ),
        (Language::En, false) => (
            format!("Respiratory protection: {name} is no longer fit for duty"),
            format!(
                "Hello {recipient},\n\nthe respiratory protection status of {name} turned red. The missing records are shown in the person file, tab \"Respiratory protection\"."
            ),
        ),
    }
}

/// Nest `FitnessLookup.personalView`: traffic light + next due + evidence/examinations for a personal kiosk.
/// `null` when the person is missing, or grey without any records (same rule as Nest).
pub async fn personal_fitness_view(pool: &PgPool, person_id: &str) -> ApiResult<Option<Value>> {
    let persons = load_persons(pool, &[person_id.to_string()]).await?;
    let Some(person) = persons.into_iter().next() else {
        return Ok(None);
    };
    let rule = load_rule(pool).await?;
    let rows = sqlx::query(
        r#"select kind, date::text as date, valid_until::text as valid_until, kilojoules, passed, withdrawn,
                  examination_group, result
           from respiratory_protection.evidence
           where person_id = $1
           order by date desc"#,
    )
    .bind(person_id)
    .fetch_all(pool)
    .await?;
    let all: Vec<FitnessEvidence> = rows
        .iter()
        .map(|r| FitnessEvidence {
            kind: r.get("kind"),
            date: r.get("date"),
            valid_until: r.get("valid_until"),
            kilojoules: r.get("kilojoules"),
            passed: r.get("passed"),
            withdrawn: r.get("withdrawn"),
            examination_group: r.get("examination_group"),
            result: r.get("result"),
        })
        .collect();
    let today = berlin_today();
    let (color, _, next_due) =
        evaluate_fitness(person.birth_date.as_deref(), &person.qualifications, &all, &rule, &today);

    let mut evidence = Vec::new();
    let mut examinations = Vec::new();
    for e in all.iter().filter(|e| !e.withdrawn) {
        if e.kind == "examination" {
            examinations.push(json!({
                "date": e.date,
                "validUntil": e.valid_until,
                "result": e.result,
            }));
        } else {
            evidence.push(json!({
                "kind": e.kind,
                "date": e.date,
                "validUntil": e.valid_until,
                "passed": e.passed,
            }));
        }
    }
    if color == "grey" && evidence.is_empty() && examinations.is_empty() {
        return Ok(None);
    }
    Ok(Some(json!({
        "color": color,
        "nextDue": next_due,
        "evidence": evidence,
        "examinations": examinations,
    })))
}

/// Nest `wearers(null)`: breathing apparatus wearers among the members of the brigade on `today` (a membership today,
/// processing not restricted while privacy is active, Art. 18), as the person IDs `refresh` checks.
pub async fn wearer_ids(pool: &PgPool, today: &str) -> ApiResult<Vec<String>> {
    let not_restricted = forga_core::privacy::not_restricted_sql(pool, "p.id::text").await;
    let members_sql = format!(
        r#"select distinct p.id::text
           from masterdata.person p
           join masterdata.membership m on m.person_id = p.id
           where true
             {not_restricted}
             and m."from"::text <= $1 and (m."to" is null or m."to"::text >= $1)"#
    );
    let members: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(members_sql.as_str()))
        .bind(today)
        .fetch_all(pool)
        .await?;
    Ok(load_persons(pool, &members).await?.into_iter().filter(Person::is_wearer).map(|p| p.id).collect())
}

// ----- handlers -----

/// Nest `redact` / `visibleStatuses`: examination with concerns → not met, no dates (without examinations permission).
pub(crate) fn redact_status(mut status: Value) -> Value {
    if let Some(conditions) = status.get_mut("conditions").and_then(Value::as_array_mut) {
        for c in conditions.iter_mut() {
            if c.get("concerns") == Some(&json!(true)) {
                *c = json!({
                    "key": c.get("key").cloned().unwrap_or(json!("examination")),
                    "met": false,
                    "lastDate": Value::Null,
                    "dueOn": Value::Null,
                });
            }
        }
        let mut dues: Vec<String> = conditions
            .iter()
            .filter(|c| c.get("key").and_then(Value::as_str) != Some("minimum-age"))
            .filter_map(|c| c.get("dueOn").and_then(Value::as_str).map(str::to_string))
            .collect();
        dues.sort();
        status["nextDue"] = dues.first().cloned().map(Value::String).unwrap_or(Value::Null);
    }
    status
}

async fn fitness_status(pool: &PgPool, person: &Person) -> ApiResult<Value> {
    let rule = load_rule(pool).await?;
    let today = berlin_today();
    let rows = sqlx::query(
        r#"select kind, date::text as date, valid_until::text as valid_until, kilojoules, passed, withdrawn,
                  examination_group, result
           from respiratory_protection.evidence where person_id = $1"#,
    )
    .bind(&person.id)
    .fetch_all(pool)
    .await?;
    let evidence: Vec<FitnessEvidence> = rows
        .iter()
        .map(|r| FitnessEvidence {
            kind: r.get("kind"),
            date: r.get("date"),
            valid_until: r.get("valid_until"),
            kilojoules: r.get("kilojoules"),
            passed: r.get("passed"),
            withdrawn: r.get("withdrawn"),
            examination_group: r.get("examination_group"),
            result: r.get("result"),
        })
        .collect();
    let (color, conditions, next_due) =
        evaluate_fitness(person.birth_date.as_deref(), &person.qualifications, &evidence, &rule, &today);
    Ok(json!({
        "personId": person.id,
        "firstName": person.first_name,
        "lastName": person.last_name,
        "departmentIds": person.department_ids,
        "color": color,
        "conditions": conditions,
        "nextDue": next_due,
        "minimumKilojoules": minimum_kilojoules(&rule, person.birth_date.as_deref(), &today),
    }))
}

async fn assert_not_restricted(auth: &AuthState, user: &AuthedUser, person_id: &str) -> ApiResult<()> {
    let restricted = forga_core::privacy::is_restricted(&auth.db.pool, person_id).await?;
    if !restricted || AuthState::can(user, "privacy.manage") {
        return Ok(());
    }
    if auth.step_up_blocks(user, "privacy.manage").await? {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled));
    }
    Err(ForgaError::new(StatusCode::FORBIDDEN, "privacy.processingRestricted"))
}

/// Nest `GET /me` — own status and all own evidence including examinations.
async fn own_view(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, SELF).await?;
    let person_id = user
        .person_id
        .as_deref()
        .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "respiratory-protection.noPerson"))?;
    let person = load_person(&auth.db.pool, person_id).await?;
    let status = fitness_status(&auth.db.pool, &person).await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "select {EVIDENCE_COLUMNS} from respiratory_protection.evidence where person_id = $1 order by date desc"
    )))
    .bind(person_id)
    .fetch_all(&auth.db.pool)
    .await?;
    let evidence: Vec<Value> = rows.iter().map(evidence_dto).collect();
    Ok(Json(json!({
        "status": status,
        "evidence": evidence,
        "stepUpAvailable": false,
    })))
}

/// Nest `GET /persons/:personId` — examinations redacted without examinations permission.
async fn person_view(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(person_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, READ).await?;
    let person = load_person(&auth.db.pool, &person_id).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    if !scope.can(READ, &person) {
        return Err(ForgaError::not_found());
    }
    assert_not_restricted(&auth, &user, &person_id).await?;
    let mut status = fitness_status(&auth.db.pool, &person).await?;
    let examinations = scope.can(EXAMINATIONS, &person);
    if !examinations {
        status = redact_status(status);
    }
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "select {EVIDENCE_COLUMNS} from respiratory_protection.evidence where person_id = $1 order by date desc"
    )))
    .bind(&person_id)
    .fetch_all(&auth.db.pool)
    .await?;
    if examinations && rows.iter().any(|r| r.get::<String, _>("kind") == "examination") {
        access_log::record(&auth.db.pool, &user, &[Some(person_id.as_str())], EXAMINATIONS_ACCESS_AREA).await;
    }
    let evidence: Vec<Value> = rows
        .iter()
        .filter(|r| examinations || r.get::<String, _>("kind") != "examination")
        .map(evidence_dto)
        .collect();
    let step_up_available = !examinations && auth.step_up_blocks(&user, EXAMINATIONS).await?;
    Ok(Json(json!({
        "status": status,
        "evidence": evidence,
        "stepUpAvailable": step_up_available,
    })))
}

/// `POST /api/respiratory-protection/evidence` – examinations need `…examinations`, other evidence `…evidence`.
async fn create(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let input = evidence_input(body)?;
    let pool = &auth.db.pool;
    let person = load_person(pool, &input.person_id).await?;
    let scope = Scope::load(pool, &user).await?;
    require_write(&auth, &scope, &user, &person, &input.kind).await?;
    let rule = load_rule(pool).await?;
    check_input(&input, &person, &rule)?;

    let f = fields(&input, &rule);
    let id = Uuid::now_v7();
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"insert into respiratory_protection.evidence
           (id, person_id, kind, date, valid_until, result, examiner, restrictions, examination_group, device,
            facility, kilojoules, passed, minutes, note, source, source_id, withdrawn, created_at, version)
           values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, 'manual', null, false, now(), 1)"#,
    )
    .bind(id)
    .bind(&input.person_id)
    .bind(&input.kind)
    .bind(&f.date)
    .bind(&f.valid_until)
    .bind(&f.result)
    .bind(&f.examiner)
    .bind(&f.restrictions)
    .bind(&f.examination_group)
    .bind(&f.device)
    .bind(&f.facility)
    .bind(f.kilojoules)
    .bind(f.passed)
    .bind(f.minutes)
    .bind(&f.note)
    .execute(&mut *tx)
    .await?;
    history::record_created(&mut tx, &HistoryActor::from(&user), EVIDENCE_ENTITY, id, None, &[]).await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("select {EVIDENCE_COLUMNS} from respiratory_protection.evidence where id = $1")))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    refresh_and_notify(&auth, &[input.person_id]).await?;
    Ok((StatusCode::CREATED, Json(evidence_dto(&row))))
}

#[derive(Deserialize)]
struct QuickEntryBody {
    kind: String,
    date: String,
    facility: Option<String>,
    entries: Vec<QuickEntryRow>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuickEntryRow {
    person_id: String,
    kilojoules: Option<i64>,
    passed: Option<bool>,
    minutes: Option<i64>,
}

/// `POST /api/respiratory-protection/evidence/quick` – several persons at once (needs `…evidence`).
async fn quick(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    forga_core::guard::require_permission(&auth, &user, EVIDENCE).await?;
    let body: QuickEntryBody = parse_body(body)?;
    one_of("kind", &body.kind, KINDS)?;
    if body.kind == "examination" {
        return Err(invalid("kind", "Invalid option: expected one of \"stress-exercise\"|\"training-track\"|\"briefing\"|\"exercise\"|\"incident\"|\"chemical-suit\""));
    }
    check_date("date", &body.date)?;
    let facility = text("facility", body.facility.as_deref().unwrap_or(""), 500)?;
    if body.entries.is_empty() {
        return Err(invalid("entries", "Too small: expected array to have >=1 items"));
    }
    let mut entries = Vec::with_capacity(body.entries.len());
    for (i, e) in body.entries.iter().enumerate() {
        check_uuid(&format!("entries.{i}.personId"), &e.person_id)?;
        entries.push((
            e.person_id.clone(),
            range(&format!("entries.{i}.kilojoules"), e.kilojoules, Some(1000))?,
            e.passed,
            range(&format!("entries.{i}.minutes"), e.minutes, None)?,
        ));
    }

    check_not_future(&body.date)?;
    let pool = &auth.db.pool;
    let ids: Vec<String> = entries.iter().map(|e| e.0.clone()).collect();
    let persons: HashMap<String, Person> = load_persons(pool, &ids).await?.into_iter().map(|p| (p.id.clone(), p)).collect();
    let scope = Scope::load(pool, &user).await?;
    for (person_id, ..) in &entries {
        let person = persons.get(person_id).ok_or_else(ForgaError::not_found)?;
        require_write(&auth, &scope, &user, person, &body.kind).await?;
    }
    let rule = load_rule(pool).await?;
    if body.kind == "stress-exercise" {
        for (person_id, kilojoules, passed, _) in &entries {
            check_kilojoules(&rule, &persons[person_id], &body.date, *kilojoules, *passed, "")?;
        }
    }

    let (track_kj, track_minutes) = track_values(&body.kind, &rule);
    let actor = HistoryActor::from(&user);
    let mut tx = pool.begin().await?;
    let mut created = Vec::with_capacity(entries.len());
    for (person_id, kilojoules, passed, minutes) in &entries {
        let id = Uuid::now_v7();
        sqlx::query(
            r#"insert into respiratory_protection.evidence
               (id, person_id, kind, date, facility, kilojoules, passed, minutes, source, source_id, withdrawn, created_at, version)
               values ($1, $2, $3, $4, $5, $6, $7, $8, 'manual', null, false, now(), 1)"#,
        )
        .bind(id)
        .bind(person_id)
        .bind(&body.kind)
        .bind(&body.date)
        .bind(&facility)
        .bind(kilojoules.or(track_kj))
        .bind(passed)
        .bind(minutes.or(track_minutes))
        .execute(&mut *tx)
        .await?;
        history::record_created(&mut tx, &actor, EVIDENCE_ENTITY, id, None, &[]).await?;
        created.push(id);
    }
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "select {EVIDENCE_COLUMNS} from respiratory_protection.evidence where id = any($1)"
    )))
    .bind(&created)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut by_id: HashMap<Uuid, PgRow> = rows.into_iter().map(|r| (r.get("id"), r)).collect();
    let items: Vec<Value> = created.iter().filter_map(|id| by_id.remove(id)).map(|r| evidence_dto(&r)).collect();
    refresh_and_notify(&auth, &ids).await?;
    Ok((StatusCode::CREATED, Json(Value::Array(items))))
}

/// Manual evidence of a person the user may write (Nest `loadManual`): evidence of training or incidents is read-only.
async fn load_manual(
    auth: &AuthState,
    user: &AuthedUser,
    id: &str,
) -> ApiResult<(Uuid, String, String)> {
    let id = Uuid::parse_str(id).map_err(|_| ForgaError::not_found())?;
    let pool = &auth.db.pool;
    let row = sqlx::query("select person_id, kind, source from respiratory_protection.evidence where id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(ForgaError::not_found)?;
    let person_id: String = row.get("person_id");
    let kind: String = row.get("kind");
    let source: String = row.get("source");
    let person = load_person(pool, &person_id).await?;
    let scope = Scope::load(pool, user).await?;
    require_write(auth, &scope, user, &person, &kind).await?;
    if source == "training" || source == "incidents" {
        return Err(bad("respiratory-protection.fromOtherModule", json!({ "source": source })));
    }
    Ok((id, person_id, kind))
}

/// `PUT /api/respiratory-protection/evidence/{id}` – person and kind stay fixed.
async fn update(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = session(&auth, &jar, &headers).await?;
    let input = evidence_input(body)?;
    let (id, person_id, kind) = load_manual(&auth, &user, &id).await?;
    if input.person_id != person_id || input.kind != kind {
        return Err(bad("respiratory-protection.kindFixed", json!({})));
    }
    let pool = &auth.db.pool;
    let rule = load_rule(pool).await?;
    // Imported examinations may lack a result; it is required as soon as they are changed here.
    let person = load_person(pool, &person_id).await?;
    check_input(&input, &person, &rule)?;

    let f = fields(&input, &rule);
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut tx, EVIDENCE_ENTITY, id, &[], &[])
        .await?
        .ok_or_else(ForgaError::not_found)?;
    sqlx::query(
        r#"update respiratory_protection.evidence set date = $2, valid_until = $3, result = $4, examiner = $5,
           restrictions = $6, examination_group = $7, device = $8, facility = $9, kilojoules = $10, passed = $11,
           minutes = $12, note = $13 where id = $1"#,
    )
    .bind(id)
    .bind(&f.date)
    .bind(&f.valid_until)
    .bind(&f.result)
    .bind(&f.examiner)
    .bind(&f.restrictions)
    .bind(&f.examination_group)
    .bind(&f.device)
    .bind(&f.facility)
    .bind(f.kilojoules)
    .bind(f.passed)
    .bind(f.minutes)
    .bind(&f.note)
    .execute(&mut *tx)
    .await?;
    if history::record_updated(&mut tx, &HistoryActor::from(&user), EVIDENCE_ENTITY, id, None, &before, &[]).await? {
        history::bump_version(&mut tx, EVIDENCE_ENTITY, id).await?;
    }
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("select {EVIDENCE_COLUMNS} from respiratory_protection.evidence where id = $1")))
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    refresh_and_notify(&auth, &[person_id]).await?;
    Ok((StatusCode::OK, Json(evidence_dto(&row))))
}

/// `DELETE /api/respiratory-protection/evidence/{id}`.
async fn remove(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = session(&auth, &jar, &headers).await?;
    let (id, person_id, _) = load_manual(&auth, &user, &id).await?;
    let pool = &auth.db.pool;
    let mut tx = pool.begin().await?;
    sqlx::query("delete from respiratory_protection.evidence where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    history::record_deleted(&mut tx, &HistoryActor::from(&user), EVIDENCE_ENTITY, id, None).await?;
    tx.commit().await?;
    refresh_and_notify(&auth, &[person_id]).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(birth: &str) -> Person {
        Person {
            id: "p".into(),
            status: "active".into(),
            birth_date: Some(birth.into()),
            first_name: "Max".into(),
            last_name: "Muster".into(),
            department_ids: vec![],
            qualifications: vec![QUALIFICATION_BREATHING_APPARATUS.into()],
        }
    }

    #[test]
    fn stress_exercise_needs_kilojoules_or_note() {
        let rule = FitnessRule::default();
        let p = person("1990-01-01");
        assert!(check_kilojoules(&rule, &p, "2026-01-01", None, None, "").is_err());
        assert!(check_kilojoules(&rule, &p, "2026-01-01", None, None, "not measured").is_ok());
        assert!(check_kilojoules(&rule, &p, "2026-01-01", None, Some(false), "").is_ok());
        assert!(check_kilojoules(&rule, &p, "2026-01-01", Some(70), Some(true), "").is_err());
        assert!(check_kilojoules(&rule, &p, "2026-01-01", Some(80), Some(true), "").is_ok());
    }

    #[test]
    fn track_uses_rule_values() {
        let mut rule = FitnessRule::default();
        rule.track_kilojoules = Some(90);
        assert_eq!(track_values("training-track", &rule), (Some(90), None));
        assert_eq!(track_values("briefing", &rule), (None, None));
    }

    #[test]
    fn mail_without_names_does_not_name_the_wearer() {
        let (subject, text) = compose_red(Language::De, "Anna", "Max Muster", true);
        assert!(!subject.contains("Max") && !text.contains("Max"));
        assert!(text.starts_with("Hallo Anna,"));
        let (subject, text) = compose_red(Language::En, "Anna", "Max Muster", true);
        assert!(subject.contains("a wearer") && !text.contains("Max"));
    }

    #[test]
    fn mail_with_names_names_the_wearer() {
        let (subject, text) = compose_red(Language::De, "Anna", "Max Muster", false);
        assert_eq!(subject, "Atemschutz: Max Muster ist nicht mehr einsatzbereit");
        assert!(text.contains("von Max Muster ist auf Rot gewechselt"));
        let (subject, _) = compose_red(Language::En, "Anna", "Max Muster", false);
        assert_eq!(subject, "Respiratory protection: Max Muster is no longer fit for duty");
    }

    fn status_json(examination_concerns: bool) -> Value {
        json!({
            "personId": "01a16846-0000-7000-8000-000000000001",
            "firstName": "Jonas",
            "lastName": "Test",
            "departmentIds": [],
            "color": "red",
            "conditions": [
                { "key": "examination", "met": false, "lastDate": "2026-10-01", "dueOn": "2026-10-01", "concerns": examination_concerns },
                { "key": "briefing", "met": true, "lastDate": "2026-05-01", "dueOn": "2027-05-01" },
            ],
            "nextDue": "2026-10-01",
            "minimumKilojoules": 80,
        })
    }

    #[test]
    fn hides_the_date_of_an_examination_with_concerns_also_from_the_next_due_date() {
        let redacted = redact_status(status_json(true));
        assert_eq!(
            redacted["conditions"][0],
            json!({ "key": "examination", "met": false, "lastDate": null, "dueOn": null })
        );
        assert_eq!(redacted["nextDue"], json!("2027-05-01"));
        assert_eq!(redacted["color"], json!("red"));
    }

    fn person_with(status: &str, qualifications: &[&str]) -> Person {
        Person {
            status: status.into(),
            qualifications: qualifications.iter().map(|q| q.to_string()).collect(),
            ..person("1990-01-01")
        }
    }

    #[test]
    fn counts_only_active_members_and_members_on_probation_with_the_qualification_as_wearers() {
        assert!(person_with("active", &[QUALIFICATION_BREATHING_APPARATUS]).is_wearer());
        assert!(person_with("probation", &[QUALIFICATION_BREATHING_APPARATUS]).is_wearer());
        assert!(!person_with("veterans", &[QUALIFICATION_BREATHING_APPARATUS]).is_wearer());
        assert!(!person_with("active", &[]).is_wearer());
    }
}
