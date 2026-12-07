//! Event subscribers of the compensation module (Nest `ItemsService.onModuleInit`, `items.service.ts`).
//!
//! Ported: `incidents.report.released` → [`from_incident`], `incidents.report.unlocked` → withdraw,
//! `training.session.closed` / `.reopened` → [`from_training`] / withdraw,
//! `duty-officer.duty.changed` → [`from_duty`],
//! `masterdata.course.passed` / `.revoked` → [`from_course`] / withdraw.
//! All run `apply_items`, so open items are updated in place and amounts already in a closed run are corrected by a
//! difference item.

use std::collections::HashMap;

use anyhow::Context;
use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::events::{self, names, EventContext};
use forga_core::history::HistoryActor;
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;

use crate::write::{apply_items, load_config, primary_departments_on, round2, Config, Desired};

/// The brigade-wide unit of the EvD report (Nest `DUTY_OFFICER_UNIT`).
const DUTY_OFFICER_UNIT: &str = "duty-officer";

/// Registers the subscribers on the process-wide bus; call once at startup (repeated calls are ignored).
pub fn register_events() {
    events::subscribe(names::INCIDENTS_REPORT_RELEASED, "compensation.fromIncident", |ctx, payload| async move {
        from_incident(&ctx, &payload).await
    });
    // Unlocked for correction: its open items are withdrawn, amounts already paid out reversed, until it is released
    // again. A report is only deleted as draft (after unlocking), so nothing is left to withdraw then.
    events::subscribe(names::INCIDENTS_REPORT_UNLOCKED, "compensation.withdrawIncident", |ctx, payload| async move {
        let report_id = payload.get("reportId").and_then(Value::as_str).context("reportId missing")?;
        apply(&ctx, "incident", report_id, &[]).await
    });
    events::subscribe(names::TRAINING_SESSION_CLOSED, "compensation.fromTraining", |ctx, payload| async move {
        from_training(&ctx, &payload).await
    });
    // Reopened: open items disappear, amounts already paid out are reversed until it is closed again.
    events::subscribe(names::TRAINING_SESSION_REOPENED, "compensation.withdrawTraining", |ctx, payload| async move {
        let session_id = payload.get("sessionId").and_then(Value::as_str).context("sessionId missing")?;
        apply(&ctx, "training", session_id, &[]).await
    });
    events::subscribe(names::DUTY_OFFICER_DUTY_CHANGED, "compensation.fromDuty", |ctx, payload| async move {
        from_duty(&ctx, &payload).await
    });
    events::subscribe(names::MASTERDATA_COURSE_PASSED, "compensation.fromCourse", |ctx, payload| async move {
        from_course(&ctx, &payload).await
    });
    // A deleted course attendance: an open allowance disappears, one already paid out is reversed by a correction item.
    events::subscribe(names::MASTERDATA_COURSE_REVOKED, "compensation.withdrawCourse", |ctx, payload| async move {
        let attendance_id = payload.get("attendanceId").and_then(Value::as_str).context("attendanceId missing")?;
        apply(&ctx, "course", attendance_id, &[]).await
    });
}

async fn apply(ctx: &EventContext, source: &str, source_id: &str, desired: &[Desired]) -> anyhow::Result<()> {
    let mut tx = ctx.pool().begin().await?;
    apply_items(&mut tx, &HistoryActor::system(), source, source_id, desired)
        .await
        .map_err(|e| anyhow::anyhow!("applying the compensation items failed: {}", e.body.code))?;
    tx.commit().await?;
    Ok(())
}

fn berlin_date(at: DateTime<Utc>) -> String {
    at.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

fn instant(value: &Value, key: &str) -> anyhow::Result<DateTime<Utc>> {
    let text = value.get(key).and_then(Value::as_str).with_context(|| format!("{key} missing"))?;
    Ok(DateTime::parse_from_rfc3339(text)?.with_timezone(&Utc))
}

/// Nest `billableHours`.
fn billable_hours(from: DateTime<Utc>, to: DateTime<Utc>, rounding: &str) -> f64 {
    let minutes = (to - from).num_milliseconds().max(0) as f64 / 60_000.0;
    if minutes == 0.0 {
        return 0.0;
    }
    match rounding {
        "started-half-hour" => (minutes / 30.0).ceil() / 2.0,
        "exact-minutes" => round2(minutes / 60.0),
        _ => (minutes / 60.0).ceil(),
    }
}

/// Nest `trainingRateOn`.
fn training_rate_on(rates: &[crate::write::TrainingRate], kind: &str, date: &str) -> Option<f64> {
    let mut valid: Vec<&crate::write::TrainingRate> = rates.iter().filter(|r| r.kind == kind && r.valid_from.as_str() <= date).collect();
    valid.sort_by(|a, b| b.valid_from.cmp(&a.valid_from));
    valid.first().map(|r| r.amount)
}

fn capped(amount: f64, max: Option<f64>) -> f64 {
    match max {
        Some(max) if amount > max => max,
        _ => amount,
    }
}

/// Person fields used by [`from_training`] / [`from_duty`] / [`from_course`] (Nest `PersonDirectory.snapshots`).
struct PersonSnap {
    status: String,
    primary_department_id: Option<String>,
    department_ids: Vec<String>,
}

async fn person_snapshots(ctx: &EventContext, person_ids: &[String], day: &str) -> anyhow::Result<HashMap<String, PersonSnap>> {
    let ids: Vec<Uuid> = person_ids.iter().filter_map(|p| Uuid::parse_str(p).ok()).collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let persons = sqlx::query("select id::text as id, status from masterdata.person where id = any($1)")
        .bind(&ids)
        .fetch_all(ctx.pool())
        .await?;
    let memberships = sqlx::query(
        r#"select person_id::text as person_id, department_id::text as department_id, "primary"
           from masterdata.membership
           where person_id = any($1) and "from" <= $2::date and ("to" is null or "to" >= $2::date)
           order by "primary" desc, "from" asc"#,
    )
    .bind(&ids)
    .bind(day)
    .fetch_all(ctx.pool())
    .await?;
    let mut out: HashMap<String, PersonSnap> = persons
        .into_iter()
        .map(|r| {
            (
                r.get::<String, _>("id"),
                PersonSnap {
                    status: r.get("status"),
                    primary_department_id: None,
                    department_ids: Vec::new(),
                },
            )
        })
        .collect();
    for row in memberships {
        let person_id: String = row.get("person_id");
        let department_id: String = row.get("department_id");
        let primary: bool = row.get("primary");
        if let Some(snap) = out.get_mut(&person_id) {
            if primary && snap.primary_department_id.is_none() {
                snap.primary_department_id = Some(department_id.clone());
            }
            if snap.primary_department_id.is_none() {
                snap.primary_department_id = Some(department_id.clone());
            }
            if !snap.department_ids.contains(&department_id) {
                snap.department_ids.push(department_id);
            }
        }
    }
    Ok(out)
}

/// What the statute makes of the computed compensation of one person (Nest `incidentPayout`, contracts
/// `calculation.ts`): at most `maxPerService`, and the refreshment allowance for long incidents outside working hours
/// when the statute names an amount.
pub(crate) fn incident_payout(
    amount: f64,
    hours_lasting: f64,
    during_working_hours: bool,
    config: &Config,
) -> (f64, Option<f64>) {
    let capped = match config.max_per_service {
        Some(max) if amount > max => max,
        _ => amount,
    };
    let lasting = !during_working_hours && hours_lasting > config.refreshment.after_hours;
    (capped, if lasting { config.refreshment.amount } else { None })
}

/// Released incident report: one item per person (at most `maxPerService`), plus an open loss-of-earnings item where
/// claimed and the refreshment allowance for long incidents when the statute names an amount. The items of a report
/// of a brigade-wide unit (e.g. the EvD report) belong to the person's primary department; the hours of EvD reports
/// are not paid if the statute covers them with the duty flat rate (`dutyOfficerReportPaid`).
pub async fn from_incident(ctx: &EventContext, event: &Value) -> anyhow::Result<()> {
    let report_id = event.get("reportId").and_then(Value::as_str).context("reportId missing")?;
    let mut conn = ctx.pool().acquire().await?;
    let config = load_config(&mut conn).await.map_err(|e| anyhow::anyhow!("settings: {}", e.body.code))?;
    let str_of = |key: &str| event.get(key).and_then(Value::as_str).unwrap_or_default();
    let label = format!("{} · {}", str_of("dispatchNumber"), str_of("alarmKeyword"));
    let department_id = event.get("departmentId").and_then(Value::as_str).map(str::to_string);
    let unit = event.get("unit").and_then(Value::as_str);
    let hours_paid = unit != Some(DUTY_OFFICER_UNIT) || config.duty_officer_report_paid;
    let personnel = event.get("personnel").and_then(Value::as_array).cloned().unwrap_or_default();
    let primary = if department_id.is_some() {
        Default::default()
    } else {
        let ids: Vec<String> = personnel
            .iter()
            .filter_map(|p| p.get("personId").and_then(Value::as_str).map(str::to_string))
            .collect();
        primary_departments_on(&mut conn, &ids, &berlin_date(instant(event, "alarmedAt")?))
            .await
            .map_err(|e| anyhow::anyhow!("departments: {}", e.body.code))?
    };
    drop(conn);
    let mut rows: Vec<Desired> = Vec::new();
    for p in &personnel {
        let person_id = p.get("personId").and_then(Value::as_str).context("personId missing")?.to_string();
        let (from, to) = (instant(p, "from")?, instant(p, "to")?);
        let number = |key: &str| p.get(key).and_then(Value::as_f64);
        let flag = |key: &str| p.get(key).and_then(Value::as_bool).unwrap_or(false);
        let during_working_hours = flag("duringWorkingHours");
        let amount = number("amount").unwrap_or(0.0);
        let department_id = department_id.clone().or_else(|| primary.get(&person_id).cloned());
        let base = Desired {
            person_id,
            department_id,
            kind: String::new(),
            label: label.clone(),
            date: berlin_date(from),
            from: Some(from),
            to: Some(to),
            hours: None,
            rate: None,
            amount: None,
            working_hours: during_working_hours,
        };
        let lasting_hours = (to - from).num_milliseconds() as f64 / 3_600_000.0;
        let (payout, refreshment) = incident_payout(amount, lasting_hours, during_working_hours, &config);
        // Unpaid during working hours (unless the incidents settings compensate them).
        let unpaid = during_working_hours && amount == 0.0;
        if hours_paid {
            rows.push(Desired {
                kind: "compensation".into(),
                hours: Some(if unpaid { 0.0 } else { number("hours").unwrap_or(0.0) }),
                rate: if unpaid { None } else { number("rate") },
                amount: Some(payout),
                ..base.clone()
            });
        }
        if flag("lossOfEarnings") {
            rows.push(Desired {
                kind: "loss-of-earnings".into(),
                label: format!("{label} · Verdienstausfall"),
                working_hours: false,
                ..base.clone()
            });
        }
        if let (true, Some(amount)) = (hours_paid, refreshment) {
            rows.push(Desired {
                kind: "flat-rate".into(),
                label: format!("{label} · Erfrischungszuschuss"),
                amount: Some(round2(amount)),
                working_hours: false,
                ..base
            });
        }
    }
    apply(ctx, "incident", report_id, &rows).await
}

/// Closed session: hours × training, special-service or fire-watch rate of the statute, at most `maxPerService`, for
/// persons with a status the statute pays (`paidStatuses`). The item belongs to the session's department of the person,
/// for a guest from another department to the person's primary department. Items of special services are labelled
/// "Sonderdienst · <title>".
pub async fn from_training(ctx: &EventContext, event: &Value) -> anyhow::Result<()> {
    let session_id = event.get("sessionId").and_then(Value::as_str).context("sessionId missing")?;
    let mut conn = ctx.pool().acquire().await?;
    let config = load_config(&mut conn).await.map_err(|e| anyhow::anyhow!("settings: {}", e.body.code))?;
    drop(conn);
    let starts_at = instant(event, "startsAt")?;
    let day = berlin_date(starts_at);
    let compensation = event.get("compensation").and_then(Value::as_str).unwrap_or("none");
    let title = event.get("title").and_then(Value::as_str).unwrap_or_default();
    let department_ids: Vec<String> = event
        .get("departmentIds")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let attendances = event.get("attendances").and_then(Value::as_array).cloned().unwrap_or_default();
    let person_ids: Vec<String> = attendances
        .iter()
        .filter_map(|a| a.get("personId").and_then(Value::as_str).map(str::to_string))
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    let persons = person_snapshots(ctx, &person_ids, &day).await?;
    let label = if compensation == "special-service" {
        format!("Sonderdienst · {title}")
    } else {
        title.to_string()
    };
    let rows: Vec<Desired> = if compensation == "none" {
        vec![]
    } else {
        let mut out = Vec::new();
        for a in &attendances {
            let person_id = a.get("personId").and_then(Value::as_str).context("personId missing")?.to_string();
            let person = persons.get(&person_id);
            if let Some(person) = person {
                if !config.paid_statuses.iter().any(|s| s == &person.status) {
                    continue;
                }
            }
            let from = instant(a, "from")?;
            let to = instant(a, "to")?;
            let date = berlin_date(from);
            let hours = billable_hours(from, to, &config.training_rounding);
            let rate_kind = if compensation == "none" { "training" } else { compensation };
            let rate = training_rate_on(&config.training_rates, rate_kind, &date);
            let department_id = person
                .and_then(|p| {
                    let mut candidates = Vec::new();
                    if let Some(primary) = &p.primary_department_id {
                        candidates.push(primary.clone());
                    }
                    candidates.extend(p.department_ids.iter().cloned());
                    candidates.into_iter().find(|d| department_ids.contains(d))
                })
                .or_else(|| person.and_then(|p| p.primary_department_id.clone()))
                .or_else(|| department_ids.first().cloned());
            out.push(Desired {
                person_id,
                department_id,
                kind: "compensation".into(),
                label: label.clone(),
                date,
                from: Some(from),
                to: Some(to),
                hours: Some(hours),
                rate,
                amount: rate.map(|r| capped(round2(hours * r), config.max_per_service)),
                working_hours: false,
            });
        }
        out
    };
    apply(ctx, "training", session_id, &rows).await
}

/// Special service of the duty roster: one flat-rate item with the amount per full day; a deleted duty removes it
/// (or reverses it when already paid out).
pub async fn from_duty(ctx: &EventContext, event: &Value) -> anyhow::Result<()> {
    let duty_id = event.get("dutyId").and_then(Value::as_str).context("dutyId missing")?;
    let deleted = event.get("deleted").and_then(Value::as_bool).unwrap_or(false);
    let days = event.get("days").and_then(Value::as_i64).unwrap_or(0);
    if deleted || days == 0 {
        return apply(ctx, "duty", duty_id, &[]).await;
    }
    let person_id = event.get("personId").and_then(Value::as_str).context("personId missing")?.to_string();
    let from = instant(event, "from")?;
    let to = instant(event, "to")?;
    let day = berlin_date(from);
    let persons = person_snapshots(ctx, &[person_id.clone()], &day).await?;
    let department_id = persons.get(&person_id).and_then(|p| p.primary_department_id.clone());
    let kind_name = event.get("kindName").and_then(Value::as_str).unwrap_or("duty");
    let label = format!(
        "{kind_name} ({days} {})",
        if days == 1 { "Tag" } else { "Tage" }
    );
    let rate = event.get("rate").and_then(Value::as_f64);
    let amount = if rate.is_none() {
        None
    } else {
        event.get("amount").and_then(Value::as_f64)
    };
    apply(
        ctx,
        "duty",
        duty_id,
        &[Desired {
            person_id,
            department_id,
            kind: "flat-rate".into(),
            label,
            date: day,
            from: Some(from),
            to: Some(to),
            hours: None,
            rate,
            amount,
            working_hours: false,
        }],
    )
    .await
}

/// Passed course with an allowance in the statute: one flat-rate item, valid amount on the day the course was passed.
pub async fn from_course(ctx: &EventContext, event: &Value) -> anyhow::Result<()> {
    let attendance_id = event.get("attendanceId").and_then(Value::as_str).context("attendanceId missing")?;
    let course = event.get("course").and_then(Value::as_str).context("course missing")?;
    let passed_on = event.get("passedOn").and_then(Value::as_str).context("passedOn missing")?;
    let person_id = event.get("personId").and_then(Value::as_str).context("personId missing")?.to_string();
    let course_name = event.get("courseName").and_then(Value::as_str).unwrap_or(course);
    let mut conn = ctx.pool().acquire().await?;
    let config = load_config(&mut conn).await.map_err(|e| anyhow::anyhow!("settings: {}", e.body.code))?;
    drop(conn);
    let mut allowances: Vec<_> = config
        .course_allowances
        .iter()
        .filter(|a| a.course == course && a.valid_from.as_str() <= passed_on)
        .collect();
    allowances.sort_by(|a, b| b.valid_from.cmp(&a.valid_from));
    let Some(amount) = allowances.first().map(|a| a.amount) else {
        return Ok(());
    };
    let persons = person_snapshots(ctx, &[person_id.clone()], passed_on).await?;
    let department_id = persons.get(&person_id).and_then(|p| p.primary_department_id.clone());
    apply(
        ctx,
        "course",
        attendance_id,
        &[Desired {
            person_id,
            department_id,
            kind: "flat-rate".into(),
            label: format!("Lehrgangspauschale {course_name}"),
            date: passed_on.to_string(),
            from: None,
            to: None,
            hours: None,
            rate: None,
            amount: Some(amount),
            working_hours: false,
        }],
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(max: Option<f64>, refreshment: Option<f64>) -> Config {
        let mut config = Config::default();
        config.max_per_service = max;
        config.refreshment.amount = refreshment;
        config
    }

    #[test]
    fn payout_is_capped_per_service() {
        assert_eq!(incident_payout(80.0, 2.0, false, &config(Some(60.0), None)).0, 60.0);
        assert_eq!(incident_payout(40.0, 2.0, false, &config(Some(60.0), None)).0, 40.0);
        assert_eq!(incident_payout(80.0, 2.0, false, &config(None, None)).0, 80.0);
    }

    #[test]
    fn refreshment_needs_a_long_incident_outside_working_hours_and_an_amount() {
        assert_eq!(incident_payout(10.0, 5.0, false, &config(None, Some(6.0))).1, Some(6.0));
        assert_eq!(incident_payout(10.0, 4.0, false, &config(None, Some(6.0))).1, None);
        assert_eq!(incident_payout(10.0, 5.0, true, &config(None, Some(6.0))).1, None);
        assert_eq!(incident_payout(10.0, 5.0, false, &config(None, None)).1, None);
    }

    #[test]
    fn billable_hours_match_nest() {
        let from = DateTime::parse_from_rfc3339("2026-03-01T19:00:00Z").unwrap().with_timezone(&Utc);
        let to = DateTime::parse_from_rfc3339("2026-03-01T21:10:00Z").unwrap().with_timezone(&Utc);
        assert_eq!(billable_hours(from, to, "started-hour"), 3.0);
        assert_eq!(billable_hours(from, to, "started-half-hour"), 2.5);
        let exact_to = DateTime::parse_from_rfc3339("2026-03-01T21:00:00Z").unwrap().with_timezone(&Utc);
        assert_eq!(billable_hours(from, exact_to, "exact-minutes"), 2.0);
    }
}
