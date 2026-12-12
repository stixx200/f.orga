//! Payout run routes (Nest `RunsController` / `RunsService`): create, detail, refresh, defer / undefer, close,
//! factual approval, hand over, paid, manual payouts and delete.
//!
//! Exports (workbook, statements PDF, SEPA / CSV) live in [`crate::export`].
//!
//! Every change runs in one transaction and writes `core.history` entries for the run and its items with
//! `forga_core::history`; the audit entries follow after the commit (Nest `Audit.log`).
//! Closing publishes `compensation.run.completed` after the commit (no receiver yet). Draft detail adds the
//! non-blocking `report-not-released` warning for unreleased incident reports of the period.

use std::collections::{HashMap, HashSet};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::access::forbidden;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::error::{ApiResult, ForgaError};
use forga_core::events::{self, names, EventContext};
use forga_core::guard::require_user;
use forga_core::history::{self, HistoryActor, HistoryEntry};
use forga_core::validate::{berlin_date, berlin_day_start, check_date, invalid, parse_body};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::write::{
    audit, authorize, bad, conflict, item_dto, item_rec, iso, load_config, parse_id, reply, round2, Config,
    ItemRec, Reply, ITEM, ITEM_SELECT, RUN, RUNS,
};

const RUNS_READ: &str = "compensation.runs.read";
const APPROVE: &str = "compensation.approve";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/compensation/runs", post(create_run))
        .route("/api/compensation/runs/{id}", get(run_detail).merge(delete(remove_run)))
        .route("/api/compensation/runs/{id}/refresh", post(refresh))
        .route("/api/compensation/runs/{id}/defer", post(defer))
        .route("/api/compensation/runs/{id}/undefer", post(undefer))
        .route("/api/compensation/runs/{id}/close", post(close))
        .route("/api/compensation/runs/{id}/approve", post(approve))
        .route("/api/compensation/runs/{id}/hand-over", post(hand_over))
        .route("/api/compensation/runs/{id}/paid", post(paid))
        .route("/api/compensation/runs/{id}/payouts/{key}/paid", post(manual_payout))
        .with_state(auth)
}

// ----- formatting helpers (de-DE like Nest) -----

/// A number as JavaScript prints it in a template string.
fn js_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// `toLocaleString('de-DE', { style: 'currency', currency: 'EUR' })`: `1.234,50 €` with a no-break space.
pub(crate) fn euro(value: f64) -> String {
    let cents = (value.abs() * 100.0).round() as i64;
    let whole = (cents / 100).to_string();
    let mut grouped = String::new();
    for (i, ch) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i) % 3 == 0 {
            grouped.push('.');
        }
        grouped.push(ch);
    }
    let sign = if value < 0.0 && cents != 0 { "-" } else { "" };
    format!("{sign}{grouped},{:02}\u{a0}€", cents % 100)
}

pub(crate) fn german_date(value: &str) -> String {
    value.split('-').rev().collect::<Vec<_>>().join(".")
}

// ----- IBAN, hours, days (Nest contracts `validIban`, `calendarDays`, `overlapping`) -----

pub(crate) fn normalize_iban(iban: &str) -> String {
    iban.split_whitespace().collect::<String>().to_uppercase()
}

/// Checksum of an IBAN (ISO 13616, mod 97).
pub(crate) fn valid_iban(iban: &str) -> bool {
    let value = normalize_iban(iban);
    let bytes = value.as_bytes();
    let shape = (15..=34).contains(&bytes.len())
        && bytes[..2].iter().all(u8::is_ascii_uppercase)
        && bytes[2..4].iter().all(u8::is_ascii_digit)
        && bytes[4..].iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    if !shape {
        return false;
    }
    let rearranged = format!("{}{}", &value[4..], &value[..4]);
    let mut rest: u32 = 0;
    for ch in rearranged.chars() {
        let digits = match ch {
            '0'..='9' => ch.to_digit(10).unwrap_or(0).to_string(),
            _ => (ch as u32 - 55).to_string(),
        };
        for d in digits.chars() {
            rest = (rest * 10 + d.to_digit(10).unwrap_or(0)) % 97;
        }
    }
    rest == 1
}

fn duration_hours(from: DateTime<Utc>, to: DateTime<Utc>) -> f64 {
    (to - from).num_milliseconds() as f64 / 3_600_000.0
}

fn berlin_day(at: DateTime<Utc>) -> NaiveDate {
    at.with_timezone(&Berlin).date_naive()
}

/// Calendar days (Europe/Berlin) from the start to the end of an assignment, both counted.
fn calendar_days(from: DateTime<Utc>, to: DateTime<Utc>) -> i64 {
    (berlin_day(to) - berlin_day(from)).num_days() + 1
}

/// Intervals that only touch at their ends do not overlap; periods over 24 h (duty officer) are ignored.
fn overlapping(a: (DateTime<Utc>, DateTime<Utc>), b: (DateTime<Utc>, DateTime<Utc>)) -> bool {
    let long = |x: (DateTime<Utc>, DateTime<Utc>)| (x.1 - x.0).num_milliseconds() > 24 * 3_600_000;
    if long(a) || long(b) {
        return false;
    }
    a.0 < b.1 && b.0 < a.1
}

// ----- records -----

pub(crate) struct RunRec {
    pub id: Uuid,
    pub number: String,
    pub from: String,
    pub to: String,
    pub status: String,
    closed_at: Option<DateTime<Utc>>,
    closed_by: Option<String>,
    closed_by_id: Option<String>,
    pub without_iban: Value,
    pub manual_payouts: Value,
    pub approved_at: Option<DateTime<Utc>>,
    approved_by: Option<String>,
    handed_over_at: Option<DateTime<Utc>>,
    paid_at: Option<DateTime<Utc>>,
    version: i32,
}

async fn load_run(conn: &mut PgConnection, id: &str, lock: bool) -> ApiResult<RunRec> {
    let id = parse_id(id)?;
    let sql = format!(
        r#"select id, number, "from", "to", status, closed_at, closed_by, closed_by_id, without_iban, manual_payouts,
                  approved_at, approved_by, handed_over_at, paid_at, version
           from compensation.run where id = $1{}"#,
        if lock { " for update" } else { "" }
    );
    let r = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(ForgaError::not_found)?;
    let list = |v: Value| if v.is_null() { json!([]) } else { v };
    Ok(RunRec {
        id: r.get("id"),
        number: r.get("number"),
        from: r.get("from"),
        to: r.get("to"),
        status: r.get("status"),
        closed_at: r.get("closed_at"),
        closed_by: r.get("closed_by"),
        closed_by_id: r.get("closed_by_id"),
        without_iban: list(r.get("without_iban")),
        manual_payouts: list(r.get("manual_payouts")),
        approved_at: r.get("approved_at"),
        approved_by: r.get("approved_by"),
        handed_over_at: r.get("handed_over_at"),
        paid_at: r.get("paid_at"),
        version: r.get("version"),
    })
}

pub(crate) fn amount_of(i: &ItemRec) -> f64 {
    i.amount.unwrap_or(0.0)
}

fn run_dto(run: &RunRec, items: &[ItemRec]) -> Map<String, Value> {
    let Value::Object(map) = json!({
        "id": run.id.to_string(),
        "number": run.number,
        "from": run.from,
        "to": run.to,
        "status": run.status,
        "total": round2(items.iter().map(amount_of).sum()),
        "itemCount": items.len(),
        "closedAt": iso(run.closed_at),
        "closedBy": run.closed_by,
        "withoutIban": run.without_iban,
        "manualPayouts": run.manual_payouts,
        "approvedAt": iso(run.approved_at),
        "approvedBy": run.approved_by,
        "handedOverAt": iso(run.handed_over_at),
        "paidAt": iso(run.paid_at),
        "version": run.version,
    }) else {
        unreachable!("object literal")
    };
    map
}

/// Payment data of a person (Nest `PaymentDetails`).
#[derive(Debug, Clone, Default)]
pub(crate) struct Person {
    pub first_name: String,
    pub last_name: String,
    pub street: String,
    pub postal_code: String,
    pub city: String,
    pub iban: String,
    pub account_holder: String,
    pub personnel_number: String,
    /// Business partner account (alternative to the bank account): business partner number and contract account.
    pub business_partner: String,
    pub contract_account: String,
    pub employer_name: String,
    pub employer_iban: String,
    pub assigned_from: Option<String>,
}

async fn payment_details(conn: &mut PgConnection, ids: &[String]) -> ApiResult<HashMap<String, Person>> {
    let uuids: Vec<Uuid> = ids.iter().filter_map(|i| Uuid::parse_str(i).ok()).collect();
    if uuids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        r#"select id::text as id, first_name, last_name, street, postal_code, city,
                  coalesce(bank->>'iban', '') as iban, coalesce(bank->>'accountHolder', '') as account_holder,
                  coalesce(personnel_number, '') as personnel_number,
                  coalesce(bank->>'businessPartner', '') as business_partner,
                  coalesce(bank->>'contractAccount', '') as contract_account,
                  coalesce(employer->>'name', '') as employer_name, coalesce(employer->>'iban', '') as employer_iban,
                  nullif(employer->>'lossOfEarningsAssignedFrom', '') as assigned_from
           from masterdata.person where id = any($1)"#,
    )
    .bind(&uuids)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .iter()
        .map(|r| {
            (
                r.get::<String, _>("id"),
                Person {
                    first_name: r.get("first_name"),
                    last_name: r.get("last_name"),
                    street: r.get("street"),
                    postal_code: r.get("postal_code"),
                    city: r.get("city"),
                    iban: r.get("iban"),
                    account_holder: r.get("account_holder"),
                    personnel_number: r.get("personnel_number"),
                    business_partner: r.get("business_partner"),
                    contract_account: r.get("contract_account"),
                    employer_name: r.get("employer_name"),
                    employer_iban: r.get("employer_iban"),
                    assigned_from: r.get("assigned_from"),
                },
            )
        })
        .collect())
}

impl Person {
    /// The person is paid to a business partner account instead of a bank account: the business partner number is
    /// the account (the contract account only goes along with it).
    pub fn pays_by_partner(&self) -> bool {
        !self.business_partner.trim().is_empty()
    }
}

pub(crate) fn person_name(p: Option<&Person>) -> String {
    p.map_or_else(|| "–".to_string(), |p| format!("{}, {}", p.last_name, p.first_name))
}

// ----- problems (Nest `RunsService.problems`) -----

pub(crate) struct Problem {
    pub code: &'static str,
    blocking: bool,
    person_id: Option<String>,
    pub name: String,
    item_ids: Vec<Uuid>,
    pub detail: String,
}

impl Problem {
    fn to_json(&self) -> Value {
        json!({
            "code": self.code,
            "blocking": self.blocking,
            "personId": self.person_id,
            "name": self.name,
            "itemIds": self.item_ids.iter().map(Uuid::to_string).collect::<Vec<_>>(),
            "detail": self.detail,
        })
    }
}

/// Checks before closing; only missing amounts block. Statute hints (refreshment, multi-day, day maximum) only warn.
/// Persons confirmed without IBAN when closing (`other_payment`) show as "other payment" instead of "no IBAN".
fn problems(
    items: &[ItemRec],
    people: &HashMap<String, Person>,
    config: &Config,
    paid_during_working_hours: bool,
    other_payment: &HashSet<String>,
) -> Vec<Problem> {
    let mut out: Vec<Problem> = Vec::new();
    let mut add = |code: &'static str, list: &[&ItemRec], detail: String| {
        let person_id = list.first().map(|i| i.person_id.clone());
        out.push(Problem {
            code,
            blocking: code == "amount-missing",
            name: person_name(person_id.as_deref().and_then(|p| people.get(p))),
            person_id,
            item_ids: list.iter().map(|i| i.id).collect(),
            detail,
        });
    };
    // Persons in the order of their first item.
    let mut order: Vec<&str> = Vec::new();
    let mut by_person: HashMap<&str, Vec<&ItemRec>> = HashMap::new();
    for item in items {
        let entry = by_person.entry(item.person_id.as_str()).or_default();
        if entry.is_empty() {
            order.push(item.person_id.as_str());
        }
        entry.push(item);
    }
    for person_id in order {
        let list = &by_person[person_id];
        for &item in list {
            if item.amount.is_none() {
                add("amount-missing", &[item], item.label.clone());
            }
            if (item.source == "incident" || item.source == "training") && !item.correction && (item.from.is_none() || item.to.is_none()) {
                add("time-missing", &[item], item.label.clone());
            }
            // Pay during working hours is a conflict unless the incidents settings compensate it; loss of earnings always is.
            if item.working_hours
                && ((!paid_during_working_hours && amount_of(item) > 0.0)
                    || list.iter().any(|o| o.kind == "loss-of-earnings" && o.source_id == item.source_id))
            {
                add("working-hours-conflict", &[item], item.label.clone());
            }
            let (Some(from), Some(to)) = (item.from, item.to) else { continue };
            if item.source != "incident" || item.kind != "compensation" || item.correction {
                continue;
            }
            let hours = duration_hours(from, to);
            let refreshed = list
                .iter()
                .any(|o| o.kind == "flat-rate" && o.source == "incident" && o.source_id == item.source_id);
            if config.refreshment.amount.is_none() && !refreshed && !item.working_hours && hours > config.refreshment.after_hours {
                add("refreshment", &[item], format!("{} ({} h)", item.label, js_number(round2(hours))));
            }
            let days = calendar_days(from, to);
            if days > config.multi_day_after_days {
                let household = config
                    .household_rates
                    .iter()
                    .filter(|r| r.valid_from.as_str() <= item.date.as_str())
                    .max_by(|a, b| a.valid_from.cmp(&b.valid_from));
                let extra = household
                    .map(|h| format!("; Haushaltsführende {} je Stunde", euro(h.amount)))
                    .unwrap_or_default();
                add("multi-day", &[item], format!("{} ({days} Tage){extra}", item.label));
            }
        }
        if let Some(max) = config.max_per_day {
            let mut days: Vec<&str> = Vec::new();
            let mut per_day: HashMap<&str, Vec<&ItemRec>> = HashMap::new();
            for &item in list.iter().filter(|i| i.kind == "compensation") {
                let entry = per_day.entry(item.date.as_str()).or_default();
                if entry.is_empty() {
                    days.push(item.date.as_str());
                }
                entry.push(item);
            }
            for day in days {
                let day_items = &per_day[day];
                let sum = round2(day_items.iter().map(|i| amount_of(i)).sum());
                if sum > max {
                    add("above-day-maximum", day_items, format!("{}: {} > {}", german_date(day), euro(sum), euro(max)));
                }
            }
        }
        let timed: Vec<&ItemRec> = list
            .iter()
            .copied()
            .filter(|i| i.kind == "compensation" && !i.correction && i.from.is_some() && i.to.is_some())
            .collect();
        for a in 0..timed.len() {
            for b in (a + 1)..timed.len() {
                let (x, y) = (timed[a], timed[b]);
                let (xf, xt, yf, yt) = (x.from.unwrap_or_default(), x.to.unwrap_or_default(), y.from.unwrap_or_default(), y.to.unwrap_or_default());
                if xf == yf {
                    add("duplicate", &[x, y], format!("{} / {}", x.label, y.label));
                } else if overlapping((xf, xt), (yf, yt)) {
                    add("overlap", &[x, y], format!("{} / {}", x.label, y.label));
                }
            }
        }
        let total: f64 = list.iter().map(|i| amount_of(i)).sum();
        if total > 0.0 && other_payment.contains(person_id) {
            add("other-payment", list, String::new());
        } else if total > 0.0
            && !people.get(person_id).is_some_and(Person::pays_by_partner)
            && !valid_iban(people.get(person_id).map_or("", |p| p.iban.as_str()))
        {
            add("no-iban", list, String::new());
        }
        if total < 0.0 {
            add("negative-total", list, js_number(round2(total)));
        }
    }
    out
}

// ----- detail -----

pub(crate) struct PersonTotal {
    pub person_id: String,
    pub name: String,
    pub department_id: Option<String>,
    pub reports: HashSet<String>,
    pub trainings: HashSet<String>,
    pub amount: f64,
}

pub(crate) struct Detail {
    pub run: RunRec,
    pub items: Vec<ItemRec>,
    deferred: Vec<ItemRec>,
    pub persons: Vec<PersonTotal>,
    pub departments: Vec<Value>,
    pub problems: Vec<Problem>,
    pub people: HashMap<String, Person>,
    pub total: f64,
}

impl Detail {
    fn to_json(&self) -> Value {
        let mut map = run_dto(&self.run, &self.items);
        map.insert("items".into(), json!(self.items.iter().map(item_dto).collect::<Vec<_>>()));
        map.insert("deferred".into(), json!(self.deferred.iter().map(item_dto).collect::<Vec<_>>()));
        map.insert(
            "persons".into(),
            json!(self
                .persons
                .iter()
                .map(|p| json!({
                    "personId": p.person_id,
                    "name": p.name,
                    "departmentId": p.department_id,
                    "incidents": p.reports.len(),
                    "sessions": p.trainings.len(),
                    "amount": p.amount,
                }))
                .collect::<Vec<_>>()),
        );
        map.insert(
            "partnerPayees".into(),
            json!(payees(self).iter().filter(|p| p.partner).map(|p| p.name.clone()).collect::<Vec<_>>()),
        );
        map.insert("departments".into(), json!(self.departments));
        map.insert("problems".into(), json!(self.problems.iter().map(Problem::to_json).collect::<Vec<_>>()));
        Value::Object(map)
    }
}

async fn run_items(conn: &mut PgConnection, run_id: Uuid) -> ApiResult<Vec<ItemRec>> {
    let sql = format!("{ITEM_SELECT} where i.run_id = $1 order by i.date asc, i.created_at asc, i.id asc");
    Ok(sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(run_id)
        .fetch_all(conn)
        .await?
        .iter()
        .map(item_rec)
        .collect())
}

pub(crate) async fn detail(conn: &mut PgConnection, id: &str) -> ApiResult<Detail> {
    let run = load_run(conn, id, false).await?;
    let items = run_items(conn, run.id).await?;
    let person_ids: Vec<String> = {
        let mut seen = HashSet::new();
        items
            .iter()
            .filter(|i| seen.insert(i.person_id.clone()))
            .map(|i| i.person_id.clone())
            .collect()
    };
    let people = payment_details(conn, &person_ids).await?;
    let known: Vec<String> = person_ids.iter().filter(|p| people.contains_key(*p)).cloned().collect();
    let primary = crate::write::primary_departments(conn, &known).await?;

    let mut persons: Vec<PersonTotal> = Vec::new();
    for item in &items {
        let index = match persons.iter().position(|p| p.person_id == item.person_id) {
            Some(i) => i,
            None => {
                persons.push(PersonTotal {
                    person_id: item.person_id.clone(),
                    name: person_name(people.get(&item.person_id)),
                    department_id: primary.get(&item.person_id).cloned(),
                    reports: HashSet::new(),
                    trainings: HashSet::new(),
                    amount: 0.0,
                });
                persons.len() - 1
            }
        };
        let total = &mut persons[index];
        if let (Some(source_id), "incident") = (&item.source_id, item.source.as_str()) {
            total.reports.insert(source_id.clone());
        }
        if let (Some(source_id), "training") = (&item.source_id, item.source.as_str()) {
            total.trainings.insert(source_id.clone());
        }
        total.amount = round2(total.amount + amount_of(item));
    }
    persons.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

    struct DepartmentTotal {
        department_id: Option<String>,
        persons: HashSet<String>,
        incidents: HashSet<String>,
        amount: f64,
    }
    let mut departments: Vec<DepartmentTotal> = Vec::new();
    for item in &items {
        let index = match departments.iter().position(|d| d.department_id == item.department_id) {
            Some(i) => i,
            None => {
                departments.push(DepartmentTotal {
                    department_id: item.department_id.clone(),
                    persons: HashSet::new(),
                    incidents: HashSet::new(),
                    amount: 0.0,
                });
                departments.len() - 1
            }
        };
        let d = &mut departments[index];
        d.persons.insert(item.person_id.clone());
        if let (Some(source_id), "incident") = (&item.source_id, item.source.as_str()) {
            d.incidents.insert(source_id.clone());
        }
        d.amount = round2(d.amount + amount_of(item));
    }

    let deferred = if run.status == "draft" {
        let sql = format!("{ITEM_SELECT} where i.run_id is null and i.deferred_from = $1 order by i.date asc, i.id asc");
        sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(run.id.to_string())
            .fetch_all(&mut *conn)
            .await?
            .iter()
            .map(item_rec)
            .collect()
    } else {
        vec![]
    };

    let config = load_config(conn).await?;
    let incident_settings: Option<Value> =
        sqlx::query_scalar("select value from core.setting where section = 'incidents.general'")
            .fetch_optional(&mut *conn)
            .await?;
    let paid_during_working_hours = incident_settings
        .as_ref()
        .and_then(|v| v.get("compensateDuringWorkingHours"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let other_payment: HashSet<String> = run
        .manual_payouts
        .as_array()
        .map(|payouts| {
            payouts
                .iter()
                .flat_map(|p| p.get("personIds").and_then(Value::as_array).cloned().unwrap_or_default())
                .filter_map(|id| id.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let mut problems = problems(&items, &people, &config, paid_during_working_hours, &other_payment);
    // Reports of the period that are not released yet: their compensation is missing from the draft (warning only).
    if run.status == "draft" {
        problems.extend(unreleased_reports(conn, &run.from, &run.to).await?);
    }
    let total = round2(items.iter().map(amount_of).sum());
    let departments = departments
        .into_iter()
        .map(|d| {
            json!({
                "departmentId": d.department_id,
                "persons": d.persons.len(),
                "incidents": d.incidents.len(),
                "amount": d.amount,
            })
        })
        .collect();
    Ok(Detail {
        run,
        items,
        deferred,
        persons,
        departments,
        problems,
        people,
        total,
    })
}

/// Start of the calendar day after `date` in Europe/Berlin (Nest `berlinDayAfter`).
fn berlin_day_after(date: &str) -> ApiResult<DateTime<Utc>> {
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| invalid("date", "Invalid ISO date"))?;
    let next = day.succ_opt().ok_or_else(|| invalid("date", "Invalid ISO date"))?;
    berlin_day_start(&next.format("%Y-%m-%d").to_string())
}

/// Reports of the period that are not released yet (Nest `RunsService.unreleasedReports` / `INCIDENTS_LOOKUP.unreleased`).
async fn unreleased_reports(conn: &mut PgConnection, from: &str, to: &str) -> ApiResult<Vec<Problem>> {
    let start = berlin_day_start(from)?;
    let end = berlin_day_after(to)?;
    let rows = match sqlx::query(
        r#"select r.number as report_number, r.department_id::text as department_id,
                  i.dispatch_number, i.alarm_keyword, i.alarmed_at
           from incidents.report r
           join incidents.incident i on i.id = r.incident_id
           where r.status in ('draft', 'review')
             and i.alarmed_at >= $1 and i.alarmed_at < $2
           order by i.alarmed_at asc"#,
    )
    .bind(start)
    .bind(end)
    .fetch_all(&mut *conn)
    .await
    {
        Ok(rows) => rows,
        Err(err) => {
            // Optional incidents schema: no warning when the module tables are absent (Nest skips without the lookup).
            tracing::debug!(?err, "compensation unreleased reports: incidents schema unavailable");
            return Ok(vec![]);
        }
    };
    if rows.is_empty() {
        return Ok(vec![]);
    }
    let departments: HashMap<String, String> = match sqlx::query(
        r#"select id::text as id, coalesce(nullif(short_name, ''), name) as label
           from masterdata.department"#,
    )
    .fetch_all(&mut *conn)
    .await
    {
        Ok(deps) => deps
            .into_iter()
            .map(|r| (r.get::<String, _>("id"), r.get::<String, _>("label")))
            .collect(),
        Err(_) => HashMap::new(),
    };
    Ok(rows
        .into_iter()
        .map(|r| {
            let alarmed_at: DateTime<Utc> = r.get("alarmed_at");
            let dispatch: String = r.get("dispatch_number");
            let keyword: String = r.get("alarm_keyword");
            let report_number: String = r.get("report_number");
            let department_id: Option<String> = r.get("department_id");
            // Reports of brigade-wide units (e.g. `EvD-2026-001`) are recognised by their number.
            let detail = match department_id.as_deref() {
                Some(id) => format!("{report_number} ({})", departments.get(id).map(String::as_str).unwrap_or("")),
                None => report_number,
            };
            Problem {
                code: "report-not-released",
                blocking: false,
                person_id: None,
                name: format!("{} {keyword} {dispatch}", berlin_date(alarmed_at)),
                item_ids: vec![],
                detail,
            }
        })
        .collect())
}

// ----- payees (Nest `RunsService.payees`) -----

/// A transfer of a run: a person, or an employer receiving the assigned loss of earnings of `person_ids`.
pub(crate) struct Payee {
    pub key: String,
    pub name: String,
    pub iban: String,
    pub amount: f64,
    pub person_ids: Vec<String>,
    /// Paid to the business partner account of the person (no IBAN, not in the SEPA file).
    pub partner: bool,
}

/// Loss of earnings of a person that is assigned to the employer (items from the assignment date), paid to the employer.
pub(crate) fn is_assigned_item(detail: &Detail, item: &ItemRec) -> bool {
    item.kind == "loss-of-earnings"
        && detail
            .people
            .get(&item.person_id)
            .and_then(|p| p.assigned_from.as_deref())
            .is_some_and(|from| item.date.as_str() >= from)
}

fn assigned_total(detail: &Detail, person_id: &str) -> f64 {
    round2(
        detail
            .items
            .iter()
            .filter(|i| i.person_id == person_id && is_assigned_item(detail, i))
            .map(|i| i.amount.unwrap_or(0.0))
            .sum(),
    )
}

/// Transfers of a run: one per person with a positive total, minus the loss of earnings assigned to the employer
/// (items from the assignment date), which is paid to the employer, one transfer per employer account.
pub(crate) fn payees(detail: &Detail) -> Vec<Payee> {
    let assigned = |person_id: &str| assigned_total(detail, person_id);
    // Persons confirmed as paid another way at closing stay with that payout, whatever account they got later.
    let confirmed = crate::export::confirmed_person_ids(detail);
    let mut result: Vec<Payee> = Vec::new();
    let mut employers: Vec<(String, Payee)> = Vec::new();
    for p in detail.persons.iter().filter(|p| p.amount > 0.0) {
        let details = detail.people.get(&p.person_id);
        let to_employer = assigned(&p.person_id).min(p.amount);
        let own = round2(p.amount - to_employer);
        if own > 0.0 {
            let holder = details.map(|d| d.account_holder.clone()).filter(|h| !h.is_empty());
            let full = details
                .map(|d| format!("{} {}", d.first_name, d.last_name).trim().to_string())
                .filter(|n| !n.is_empty());
            result.push(Payee {
                key: p.person_id.clone(),
                name: holder.or(full).unwrap_or_else(|| p.name.clone()),
                iban: details.map(|d| d.iban.clone()).unwrap_or_default(),
                amount: own,
                person_ids: vec![p.person_id.clone()],
                partner: details.is_some_and(Person::pays_by_partner) && !confirmed.contains(&p.person_id),
            });
        }
        if to_employer > 0.0 {
            let iban = details.map(|d| d.employer_iban.clone()).unwrap_or_default();
            let group = if iban.is_empty() { p.person_id.clone() } else { iban.clone() };
            let position = employers.iter().position(|(g, _)| g == &group);
            let index = match position {
                Some(i) => i,
                None => {
                    employers.push((
                        group.clone(),
                        Payee {
                            key: format!("employer-{group}"),
                            name: details
                                .map(|d| d.employer_name.clone())
                                .filter(|n| !n.is_empty())
                                .unwrap_or_else(|| p.name.clone()),
                            iban,
                            amount: 0.0,
                            person_ids: vec![],
                            partner: false,
                        },
                    ));
                    employers.len() - 1
                }
            };
            let employer = &mut employers[index].1;
            employer.amount = round2(employer.amount + to_employer);
            employer.person_ids.push(p.person_id.clone());
        }
    }
    result.extend(employers.into_iter().map(|(_, p)| p));
    result
}

// ----- moving items between runs -----

struct Move {
    id: Uuid,
    old_run: Option<Uuid>,
    old_deferred: Option<String>,
    new_run: Option<Uuid>,
    new_deferred: Option<String>,
}

/// Moves items between runs / the deferred state; one `updated` history entry per changed item (Nest tracks the
/// `run` and `deferredFrom` changes of each item).
async fn move_items(conn: &mut PgConnection, actor: &HistoryActor, moves: &[Move]) -> ApiResult<()> {
    for m in moves {
        let mut changes = Map::new();
        if m.old_run != m.new_run {
            changes.insert(
                "run".into(),
                json!({ "old": m.old_run.map(|u| u.to_string()), "new": m.new_run.map(|u| u.to_string()) }),
            );
        }
        if m.old_deferred != m.new_deferred {
            changes.insert("deferredFrom".into(), json!({ "old": m.old_deferred, "new": m.new_deferred }));
        }
        if changes.is_empty() {
            continue;
        }
        sqlx::query("update compensation.item set run_id = $2, deferred_from = $3, version = version + 1 where id = $1")
            .bind(m.id)
            .bind(m.new_run)
            .bind(&m.new_deferred)
            .execute(&mut *conn)
            .await?;
        history::record_history(
            &mut *conn,
            actor,
            HistoryEntry {
                entity: ITEM,
                entity_id: m.id.to_string(),
                parent: None,
                action: history::UPDATED,
                changes: Value::Object(changes),
            },
        )
        .await?;
    }
    Ok(())
}

/// Open items up to the end of the period that are in no run yet (also older ones), except those deferred from this run.
async fn collect(conn: &mut PgConnection, actor: &HistoryActor, run: &RunRec) -> ApiResult<()> {
    let rows = sqlx::query(
        r#"select id, deferred_from from compensation.item
           where run_id is null and date <= $1 and (deferred_from is null or deferred_from <> $2)
           order by date asc, id asc"#,
    )
    .bind(&run.to)
    .bind(run.id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    let moves: Vec<Move> = rows
        .iter()
        .map(|r| Move {
            id: r.get("id"),
            old_run: None,
            old_deferred: r.get("deferred_from"),
            new_run: Some(run.id),
            new_deferred: None,
        })
        .collect();
    move_items(conn, actor, &moves).await
}

fn require_draft(run: &RunRec) -> ApiResult<()> {
    if run.status == "draft" {
        Ok(())
    } else {
        Err(conflict("compensation.runClosed", json!({})))
    }
}

/// Updates the run with `sql` (bound to `$1` = id by `bind`) and writes the history entry; bumps the version.
async fn record_run_update(
    conn: &mut PgConnection,
    actor: &HistoryActor,
    id: Uuid,
    before: &history::Fields,
) -> ApiResult<()> {
    if history::record_updated(conn, actor, RUN, id, None, before, &[]).await? {
        history::bump_version(conn, RUN, id).await?;
    }
    Ok(())
}

// ----- routes -----

/// Reading runs: who prepares the runs, or who may view them.
pub(crate) fn assert_can_read(user: &AuthedUser) -> ApiResult<()> {
    if AuthState::can(user, RUNS) || AuthState::can(user, RUNS_READ) {
        Ok(())
    } else {
        Err(forbidden(RUNS_READ))
    }
}

async fn run_detail(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let user = require_user(&auth, &jar, &headers).await?;
    assert_can_read(&user)?;
    let mut conn = auth.db.pool.acquire().await?;
    let d = detail(&mut conn, &id).await?;
    reply(StatusCode::OK, d.to_json())
}

#[derive(Deserialize)]
struct RunBody {
    from: String,
    to: String,
}

async fn create_run(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let user = authorize(&auth, &jar, &headers, RUNS).await?;
    let body: RunBody = parse_body(body)?;
    check_date("from", &body.from)?;
    check_date("to", &body.to)?;
    if body.from > body.to {
        return Err(invalid("to", "End before start"));
    }
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let draft: bool = sqlx::query_scalar("select exists(select 1 from compensation.run where status = 'draft')")
        .fetch_one(&mut *tx)
        .await?;
    if draft {
        return Err(conflict("compensation.draftExists", json!({})));
    }
    let year = &body.to[..4];
    let count: i64 = sqlx::query_scalar("select count(*) from compensation.run where number like $1")
        .bind(format!("{year}-%"))
        .fetch_one(&mut *tx)
        .await?;
    let id = Uuid::now_v7();
    sqlx::query(
        r#"insert into compensation.run (id, number, "from", "to", status, created_at)
           values ($1, $2, $3, $4, 'draft', now())"#,
    )
    .bind(id)
    .bind(format!("{year}-{:02}", count + 1))
    .bind(&body.from)
    .bind(&body.to)
    .execute(&mut *tx)
    .await?;
    // Nest only sets these when the run is closed, approved, handed over and paid (`undefined` on creation).
    history::record_created_skipping(
        &mut tx,
        &actor,
        RUN,
        id,
        None,
        &[],
        &[
            "closedAt",
            "closedBy",
            "closedById",
            "withoutIban",
            "manualPayouts",
            "approvedAt",
            "approvedBy",
            "handedOverAt",
            "paidAt",
        ],
    )
    .await?;
    let run = load_run(&mut tx, &id.to_string(), false).await?;
    collect(&mut tx, &actor, &run).await?;
    let d = detail(&mut tx, &id.to_string()).await?;
    tx.commit().await?;
    reply(StatusCode::CREATED, d.to_json())
}

/// A draft takes over items that arose since it was created.
async fn refresh(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let user = authorize(&auth, &jar, &headers, RUNS).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let run = load_run(&mut tx, &id, true).await?;
    require_draft(&run)?;
    collect(&mut tx, &actor, &run).await?;
    let d = detail(&mut tx, &id).await?;
    tx.commit().await?;
    reply(StatusCode::OK, d.to_json())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeferBody {
    item_ids: Vec<String>,
}

fn defer_ids(body: Value) -> ApiResult<Vec<Uuid>> {
    let body: DeferBody = parse_body(body)?;
    if body.item_ids.is_empty() {
        return Err(invalid("itemIds", "Too small: expected array to have >=1 items"));
    }
    body.item_ids
        .iter()
        .enumerate()
        .map(|(i, id)| match Uuid::parse_str(id) {
            Ok(uuid) if id.len() == 36 => Ok(uuid),
            _ => Err(invalid(&format!("itemIds.{i}"), "Invalid UUID")),
        })
        .collect()
}

/// Moves items of the draft to the next run ("In nächsten Lauf verschieben").
async fn defer(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, RUNS).await?;
    let ids = defer_ids(body)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let run = load_run(&mut tx, &id, true).await?;
    require_draft(&run)?;
    let rows = sqlx::query("select id, deferred_from from compensation.item where id = any($1) and run_id = $2 order by date asc, id asc")
        .bind(&ids)
        .bind(run.id)
        .fetch_all(&mut *tx)
        .await?;
    if rows.len() != ids.len() {
        return Err(bad("compensation.notInRun", json!({})));
    }
    let moves: Vec<Move> = rows
        .iter()
        .map(|r| Move {
            id: r.get("id"),
            old_run: Some(run.id),
            old_deferred: r.get("deferred_from"),
            new_run: None,
            new_deferred: Some(run.id.to_string()),
        })
        .collect();
    move_items(&mut tx, &actor, &moves).await?;
    let d = detail(&mut tx, &id).await?;
    tx.commit().await?;
    reply(StatusCode::OK, d.to_json())
}

/// Takes deferred items back into the draft.
async fn undefer(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, RUNS).await?;
    let ids = defer_ids(body)?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let run = load_run(&mut tx, &id, true).await?;
    require_draft(&run)?;
    let rows = sqlx::query(
        "select id, deferred_from from compensation.item where id = any($1) and run_id is null and deferred_from = $2 \
         order by date asc, id asc",
    )
    .bind(&ids)
    .bind(run.id.to_string())
    .fetch_all(&mut *tx)
    .await?;
    let moves: Vec<Move> = rows
        .iter()
        .map(|r| Move {
            id: r.get("id"),
            old_run: None,
            old_deferred: r.get("deferred_from"),
            new_run: Some(run.id),
            new_deferred: None,
        })
        .collect();
    move_items(&mut tx, &actor, &moves).await?;
    let d = detail(&mut tx, &id).await?;
    tx.commit().await?;
    reply(StatusCode::OK, d.to_json())
}

async fn remove_run(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let user = authorize(&auth, &jar, &headers, RUNS).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let run = load_run(&mut tx, &id, true).await?;
    require_draft(&run)?;
    let rows = sqlx::query("select id, deferred_from from compensation.item where run_id = $1 order by date asc, id asc")
        .bind(run.id)
        .fetch_all(&mut *tx)
        .await?;
    let moves: Vec<Move> = rows
        .iter()
        .map(|r| {
            let deferred: Option<String> = r.get("deferred_from");
            Move {
                id: r.get("id"),
                old_run: Some(run.id),
                old_deferred: deferred.clone(),
                new_run: None,
                new_deferred: deferred,
            }
        })
        .collect();
    move_items(&mut tx, &actor, &moves).await?;
    history::record_deleted(&mut tx, &actor, RUN, run.id, None).await?;
    sqlx::query("delete from compensation.run where id = $1")
        .bind(run.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct CloseBody {
    accept_missing_iban: bool,
}

/// Closes the run. Persons (or employers) without valid IBAN block it unless confirmed (`acceptMissingIban`); the
/// confirmed payees are left out of the transfer files and kept as payouts another way, open until marked as paid.
async fn close(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, RUNS).await?;
    let body: CloseBody = match body {
        Some(Json(value)) => parse_body(value)?,
        None => CloseBody::default(),
    };
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let run = load_run(&mut tx, &id, true).await?;
    let d = detail(&mut tx, &id).await?;
    require_draft(&run)?;
    let blocking = d.problems.iter().filter(|p| p.blocking).count();
    if blocking > 0 {
        return Err(conflict("compensation.problemsOpen", json!({ "count": blocking })));
    }
    let without_iban: Vec<Payee> = payees(&d).into_iter().filter(|p| !p.partner && !valid_iban(&p.iban)).collect();
    if !without_iban.is_empty() && !body.accept_missing_iban {
        return Err(conflict(
            "compensation.ibanMissing",
            json!({ "names": without_iban.iter().map(|p| p.name.clone()).collect::<Vec<_>>() }),
        ));
    }
    let before = history::load_fields(&mut tx, RUN, run.id, &[], &[]).await?.unwrap_or_default();
    let names: Vec<String> = without_iban.iter().map(|p| p.name.clone()).collect();
    let payouts: Vec<Value> = without_iban
        .iter()
        .map(|p| {
            json!({ "key": p.key, "name": p.name, "personIds": p.person_ids, "amount": p.amount, "paidAt": null, "paidBy": null })
        })
        .collect();
    // A negative total (corrections after a payout) cannot be transferred: those items stay open and are offset
    // against the person's next amounts.
    let mut totals: HashMap<&str, f64> = HashMap::new();
    for item in &d.items {
        *totals.entry(item.person_id.as_str()).or_insert(0.0) += amount_of(item);
    }
    let moves: Vec<Move> = d
        .items
        .iter()
        .filter(|i| totals.get(i.person_id.as_str()).copied().unwrap_or(0.0) < 0.0)
        .map(|i| Move {
            id: i.id,
            old_run: Some(run.id),
            old_deferred: i.deferred_from.clone(),
            new_run: None,
            new_deferred: i.deferred_from.clone(),
        })
        .collect();
    move_items(&mut tx, &actor, &moves).await?;
    sqlx::query(
        r#"update compensation.run set without_iban = $2, manual_payouts = $3, status = 'closed', closed_at = now(),
               closed_by = $4, closed_by_id = $5
           where id = $1"#,
    )
    .bind(run.id)
    .bind(json!(names))
    .bind(json!(payouts))
    .bind(&user.display_name)
    .bind(user.id.to_string())
    .execute(&mut *tx)
    .await?;
    record_run_update(&mut tx, &actor, run.id, &before).await?;
    let closed = detail(&mut tx, &id).await?;
    tx.commit().await?;
    // Nest publishes after the flush; no receiver yet, but the bus records handler failures if one is registered later.
    events::publish(
        &EventContext::from(&auth),
        names::COMPENSATION_RUN_COMPLETED,
        json!({
            "runId": run.id.to_string(),
            "number": run.number,
            "from": run.from,
            "to": run.to,
            "total": closed.total,
        }),
    )
    .await;
    audit(
        &auth.db.pool,
        &user,
        "compensation.run-closed",
        json!({ "runId": run.id.to_string(), "number": run.number, "total": closed.total, "withoutIban": names }),
    )
    .await?;
    reply(StatusCode::OK, closed.to_json())
}

/// Factual approval ("sachlich richtig") of a closed run before it is handed over for payout; not by who closed it.
async fn approve(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> Reply {
    let user = authorize(&auth, &jar, &headers, APPROVE).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let run = load_run(&mut tx, &id, true).await?;
    if run.status != "closed" {
        return Err(conflict("compensation.invalidTransition", json!({ "from": run.status })));
    }
    if run.approved_at.is_some() {
        return Err(conflict("compensation.alreadyApproved", json!({})));
    }
    if run.closed_by_id.as_deref() == Some(user.id.to_string().as_str()) {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "compensation.approverIsCloser"));
    }
    let before = history::load_fields(&mut tx, RUN, run.id, &[], &[]).await?.unwrap_or_default();
    sqlx::query("update compensation.run set approved_at = now(), approved_by = $2 where id = $1")
        .bind(run.id)
        .bind(&user.display_name)
        .execute(&mut *tx)
        .await?;
    record_run_update(&mut tx, &actor, run.id, &before).await?;
    let d = detail(&mut tx, &id).await?;
    tx.commit().await?;
    audit(
        &auth.db.pool,
        &user,
        "compensation.run-approved",
        json!({ "runId": run.id.to_string(), "number": run.number }),
    )
    .await?;
    reply(StatusCode::OK, d.to_json())
}

/// `closed` → `handed-over` → `paid`.
async fn advance(auth: AuthState, jar: CookieJar, headers: HeaderMap, id: String, status: &str) -> Reply {
    let user = authorize(&auth, &jar, &headers, RUNS).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let run = load_run(&mut tx, &id, true).await?;
    let from = if status == "handed-over" { "closed" } else { "handed-over" };
    if run.status != from {
        return Err(conflict("compensation.invalidTransition", json!({ "from": run.status })));
    }
    if status == "handed-over" && load_config(&mut tx).await?.factual_approval && run.approved_at.is_none() {
        return Err(conflict("compensation.approvalMissing", json!({})));
    }
    let before = history::load_fields(&mut tx, RUN, run.id, &[], &[]).await?.unwrap_or_default();
    let sql = if status == "handed-over" {
        "update compensation.run set status = $2, handed_over_at = now() where id = $1"
    } else {
        "update compensation.run set status = $2, paid_at = now() where id = $1"
    };
    sqlx::query(sql).bind(run.id).bind(status).execute(&mut *tx).await?;
    record_run_update(&mut tx, &actor, run.id, &before).await?;
    let d = detail(&mut tx, &id).await?;
    tx.commit().await?;
    audit(
        &auth.db.pool,
        &user,
        &format!("compensation.run-{status}"),
        json!({ "runId": run.id.to_string(), "number": run.number }),
    )
    .await?;
    reply(StatusCode::OK, d.to_json())
}

async fn hand_over(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> Reply {
    advance(auth, jar, headers, id, "handed-over").await
}

async fn paid(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap, Path(id): Path<String>) -> Reply {
    advance(auth, jar, headers, id, "paid").await
}

/// A payout another way (payee without IBAN) is done, e.g. in cash or by a later transfer of the treasury.
async fn manual_payout(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path((id, key)): Path<(String, String)>,
) -> Reply {
    let user = authorize(&auth, &jar, &headers, RUNS).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let run = load_run(&mut tx, &id, true).await?;
    if run.status == "draft" {
        return Err(conflict("compensation.runNotClosed", json!({})));
    }
    let payouts = run.manual_payouts.as_array().cloned().unwrap_or_default();
    let payout = payouts
        .iter()
        .find(|p| p.get("key").and_then(Value::as_str) == Some(key.as_str()))
        .cloned()
        .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "compensation.unknownPayout"))?;
    if payout.get("paidAt").is_some_and(|v| !v.is_null()) {
        return Err(conflict("compensation.payoutDone", json!({})));
    }
    let paid_at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let updated: Vec<Value> = payouts
        .into_iter()
        .map(|mut p| {
            if p.get("key").and_then(Value::as_str) == Some(key.as_str()) {
                p["paidAt"] = json!(paid_at);
                p["paidBy"] = json!(user.display_name);
            }
            p
        })
        .collect();
    let before = history::load_fields(&mut tx, RUN, run.id, &[], &[]).await?.unwrap_or_default();
    sqlx::query("update compensation.run set manual_payouts = $2 where id = $1")
        .bind(run.id)
        .bind(json!(updated))
        .execute(&mut *tx)
        .await?;
    record_run_update(&mut tx, &actor, run.id, &before).await?;
    let d = detail(&mut tx, &id).await?;
    tx.commit().await?;
    audit(
        &auth.db.pool,
        &user,
        "compensation.manual-payout-marked",
        json!({
            "runId": run.id.to_string(),
            "number": run.number,
            "payee": payout.get("name"),
            "amount": payout.get("amount"),
        }),
    )
    .await?;
    reply(StatusCode::OK, d.to_json())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iban_checksum() {
        assert!(valid_iban("DE59000000000004711555"));
        assert!(valid_iban("de02 1203 0000 0000 2020 51"));
        assert!(!valid_iban("DE59000000000004711556"));
        assert!(!valid_iban(""));
        assert!(!valid_iban("DE59"));
    }

    #[test]
    fn euro_like_de_de() {
        assert_eq!(euro(15.0), "15,00\u{a0}€");
        assert_eq!(euro(1234.5), "1.234,50\u{a0}€");
        assert_eq!(euro(-0.5), "-0,50\u{a0}€");
    }

    #[test]
    fn js_numbers() {
        assert_eq!(js_number(5.0), "5");
        assert_eq!(js_number(5.25), "5.25");
        assert_eq!(js_number(-12.5), "-12.5");
    }

    #[test]
    fn german_dates() {
        assert_eq!(german_date("2026-11-24"), "24.11.2026");
    }

    #[test]
    fn overlap_ignores_touching_and_long_periods() {
        let t = |h: i64| DateTime::<Utc>::from_timestamp(h * 3600, 0).unwrap();
        assert!(overlapping((t(0), t(2)), (t(1), t(3))));
        assert!(!overlapping((t(0), t(2)), (t(2), t(3))));
        assert!(!overlapping((t(0), t(30)), (t(1), t(3))));
    }

    #[test]
    fn calendar_days_count_both_ends() {
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        assert_eq!(calendar_days(at("2026-01-01T10:00:00Z"), at("2026-01-01T12:00:00Z")), 1);
        assert_eq!(calendar_days(at("2026-01-01T22:00:00Z"), at("2026-01-02T05:00:00Z")), 2);
        // 23:30 UTC is already the next day in Berlin.
        assert_eq!(calendar_days(at("2026-01-01T23:30:00Z"), at("2026-01-02T01:00:00Z")), 1);
    }
}
