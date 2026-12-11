//! Settings preview (Nest `PreviewController`): reports of a period and an incident computed with unsaved settings.

use std::collections::{HashMap, HashSet};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::auth::AuthState;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::validate::{berlin_day_start, check_date, invalid};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::write::{round2, Reply};

const SETTINGS: &str = "compensation.settings.manage";

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/compensation/preview/reports", get(reports))
        .route("/api/compensation/preview", post(preview))
        .with_state(auth)
}

#[derive(Debug, Deserialize)]
struct PeriodQuery {
    from: Option<String>,
    to: Option<String>,
}

fn location_text(location: &Value) -> String {
    let street = [
        location.get("street").and_then(Value::as_str).unwrap_or(""),
        location.get("houseNumber").and_then(Value::as_str).unwrap_or(""),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    let city = [
        location.get("postalCode").and_then(Value::as_str).unwrap_or(""),
        location.get("city").and_then(Value::as_str).unwrap_or(""),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    let district = location.get("district").and_then(Value::as_str).unwrap_or("");
    [street.as_str(), city.as_str(), district]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

fn berlin_day_after(date: &str) -> ApiResult<DateTime<Utc>> {
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| invalid("date", "Invalid ISO date"))?;
    let next = day
        .succ_opt()
        .ok_or_else(|| invalid("date", "Invalid ISO date"))?;
    berlin_day_start(&next.format("%Y-%m-%d").to_string())
}

fn iso(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

async fn reports(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(q): Query<PeriodQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, SETTINGS).await?;
    let Some(from) = q.from.filter(|s| !s.is_empty()) else {
        return Ok(Json(json!([])));
    };
    let Some(to) = q.to.filter(|s| !s.is_empty()) else {
        return Ok(Json(json!([])));
    };
    if check_date("from", &from).is_err() || check_date("to", &to).is_err() {
        return Ok(Json(json!([])));
    }
    let start = berlin_day_start(&from)?;
    let end = berlin_day_after(&to)?;
    // Optional incidents schema: empty list when the module tables are absent.
    let rows = match sqlx::query(
        r#"select r.id as report_id, r.number as report_number, r.department_id, r.unit, r.status, r.locked,
                  i.id as incident_id, i.dispatch_number, i.alarm_keyword, i.alarmed_at, i.location
           from incidents.report r
           join incidents.incident i on i.id = r.incident_id
           where i.alarmed_at >= $1 and i.alarmed_at < $2
           order by i.alarmed_at desc"#,
    )
    .bind(start)
    .bind(end)
    .fetch_all(&auth.db.pool)
    .await
    {
        Ok(rows) => rows,
        Err(err) => {
            tracing::debug!(?err, "compensation preview reports: incidents schema unavailable");
            return Ok(Json(json!([])));
        }
    };
    let out: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let location: Value = r.get("location");
            json!({
                "reportId": r.get::<Uuid, _>("report_id").to_string(),
                "reportNumber": r.get::<String, _>("report_number"),
                "departmentId": r.get::<Option<String>, _>("department_id"),
                "unit": r.get::<Option<String>, _>("unit"),
                "status": r.get::<String, _>("status"),
                "locked": r.get::<bool, _>("locked"),
                "incidentId": r.get::<Uuid, _>("incident_id").to_string(),
                "dispatchNumber": r.get::<String, _>("dispatch_number"),
                "alarmKeyword": r.get::<String, _>("alarm_keyword"),
                "alarmedAt": iso(r.get("alarmed_at")),
                "location": location_text(&location),
            })
        })
        .collect();
    Ok(Json(json!(out)))
}

fn billable_hours(from: &str, to: &str, rounding: &str) -> f64 {
    let from_ms = DateTime::parse_from_rfc3339(from)
        .ok()
        .map(|d| d.timestamp_millis() as f64)
        .unwrap_or(0.0);
    let to_ms = DateTime::parse_from_rfc3339(to)
        .ok()
        .map(|d| d.timestamp_millis() as f64)
        .unwrap_or(0.0);
    let minutes = ((to_ms - from_ms) / 60_000.0).max(0.0);
    if minutes == 0.0 {
        return 0.0;
    }
    match rounding {
        "started-hour" => (minutes / 60.0).ceil(),
        "started-half-hour" => (minutes / 30.0).ceil() / 2.0,
        "exact-minutes" => round2(minutes / 60.0),
        _ => (minutes / 60.0).ceil(),
    }
}

fn local_date(iso: &str) -> String {
    DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|d| {
            d.with_timezone(&Berlin)
                .date_naive()
                .format("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_else(|| iso.chars().take(10).collect())
}

fn rate_on(rates: &[Value], kind: &str, date: &str) -> Option<f64> {
    let mut valid: Vec<&Value> = rates
        .iter()
        .filter(|r| {
            r.get("kind").and_then(|v| v.as_str()) == Some(kind)
                && r.get("validFrom")
                    .and_then(|v| v.as_str())
                    .map(|vf| vf <= date)
                    .unwrap_or(false)
        })
        .collect();
    valid.sort_by(|a, b| {
        let va = a.get("validFrom").and_then(|v| v.as_str()).unwrap_or("");
        let vb = b.get("validFrom").and_then(|v| v.as_str()).unwrap_or("");
        vb.cmp(va)
    });
    valid
        .first()
        .and_then(|r| r.get("amount").and_then(Value::as_f64))
        .or_else(|| {
            // Before the first rate of the kind the oldest one applies (same as the incident report).
            rates
                .iter()
                .filter(|r| r.get("kind").and_then(|v| v.as_str()) == Some(kind))
                .min_by_key(|r| r.get("validFrom").and_then(|v| v.as_str()).unwrap_or("").to_string())
                .and_then(|r| r.get("amount").and_then(Value::as_f64))
        })
}

fn compute_compensation(
    from: &str,
    to: &str,
    guest: bool,
    standby: bool,
    during_working_hours: bool,
    allowances: &[String],
    amount_override: Option<f64>,
    settings: &Value,
    kind: &str,
) -> (f64, Option<f64>, f64, f64, bool) {
    let compensate_during = settings
        .get("compensateDuringWorkingHours")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if guest || (during_working_hours && !compensate_during) {
        return (0.0, None, 0.0, 0.0, false);
    }
    let effective_kind = if standby { "standby" } else { kind };
    let rounding = settings.get("rounding").and_then(Value::as_str).unwrap_or("started-hour");
    let billable = billable_hours(from, to, rounding);
    let standby_hours = settings.get("standbyHours").and_then(Value::as_f64).unwrap_or(0.0);
    let minimum_hours = settings.get("minimumHours").and_then(Value::as_f64).unwrap_or(0.0);
    let hours = if standby {
        standby_hours
    } else if billable > 0.0 && minimum_hours > 0.0 {
        billable.max(minimum_hours)
    } else {
        billable
    };
    let rates = settings.get("rates").and_then(Value::as_array).cloned().unwrap_or_default();
    let rate = rate_on(&rates, effective_kind, &local_date(from));
    let allowance_defs = settings
        .get("allowances")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let allowances_sum = allowance_defs
        .iter()
        .filter(|a| {
            a.get("key")
                .and_then(Value::as_str)
                .map(|k| allowances.iter().any(|x| x == k))
                .unwrap_or(false)
        })
        .filter_map(|a| a.get("amount").and_then(Value::as_f64))
        .sum::<f64>();
    let computed = round2(hours * rate.unwrap_or(0.0) + allowances_sum);
    if let Some(amount) = amount_override {
        return (hours, rate, allowances_sum, round2(amount), true);
    }
    (hours, rate, allowances_sum, computed, false)
}

fn calendar_days_str(from: &str, to: &str) -> i64 {
    let parse = |s: &str| {
        DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|d| d.with_timezone(&Berlin).date_naive())
    };
    match (parse(from), parse(to)) {
        (Some(a), Some(b)) => (b - a).num_days() + 1,
        _ => 1,
    }
}

fn incident_payout(
    from: &str,
    to: &str,
    amount: f64,
    during_working_hours: bool,
    settings: &Value,
) -> (f64, Option<f64>, Vec<&'static str>) {
    let mut hints = Vec::new();
    let max = settings.get("maxPerService").and_then(Value::as_f64);
    let paid = match max {
        Some(max) if amount > max => {
            hints.push("capped");
            max
        }
        _ => amount,
    };
    let after = settings
        .get("refreshment")
        .and_then(|r| r.get("afterHours"))
        .and_then(Value::as_f64)
        .unwrap_or(4.0);
    let refreshment_amount = settings
        .get("refreshment")
        .and_then(|r| r.get("amount"))
        .and_then(|v| if v.is_null() { None } else { v.as_f64() });
    let lasting = !during_working_hours
        && DateTime::parse_from_rfc3339(from)
            .ok()
            .zip(DateTime::parse_from_rfc3339(to).ok())
            .map(|(a, b)| (b.timestamp_millis() - a.timestamp_millis()) as f64 / 3_600_000.0)
            .unwrap_or(0.0)
        > after;
    if lasting && refreshment_amount.is_none() {
        hints.push("refreshment");
    }
    let multi_after = settings
        .get("multiDayAfterDays")
        .and_then(Value::as_i64)
        .unwrap_or(2);
    if calendar_days_str(from, to) > multi_after {
        hints.push("multi-day");
    }
    (
        paid,
        if lasting { refreshment_amount } else { None },
        hints,
    )
}

fn effective_times(
    entry_from: Option<DateTime<Utc>>,
    entry_to: Option<DateTime<Utc>>,
    report_alarmed: DateTime<Utc>,
    report_returned: DateTime<Utc>,
    vehicle: Option<(Option<DateTime<Utc>>, Option<DateTime<Utc>>)>,
    standby: bool,
) -> (String, String) {
    let (inherited_from, inherited_to) = if standby {
        (report_alarmed, report_returned)
    } else {
        match vehicle {
            Some((alarmed, returned)) => (
                alarmed.unwrap_or(report_alarmed),
                returned.unwrap_or(report_returned),
            ),
            None => (report_alarmed, report_returned),
        }
    };
    (
        iso(entry_from.unwrap_or(inherited_from)),
        iso(entry_to.unwrap_or(inherited_to)),
    )
}

async fn preview(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Reply {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, SETTINGS).await?;
    let incident_id = body
        .get("incidentId")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("incidentId", "Required"))?;
    if Uuid::parse_str(incident_id).is_err() {
        return Err(invalid("incidentId", "Invalid UUID"));
    }
    let settings = body
        .get("settings")
        .cloned()
        .ok_or_else(|| invalid("settings", "Required"))?;

    let incident = match sqlx::query(
        r#"select id, dispatch_number, alarm_keyword, alarmed_at from incidents.incident where id = $1"#,
    )
    .bind(Uuid::parse_str(incident_id).unwrap())
    .fetch_optional(&auth.db.pool)
    .await
    {
        Ok(row) => row,
        Err(_) => return Err(ForgaError::not_found()),
    };
    let Some(incident) = incident else {
        return Err(ForgaError::not_found());
    };

    let mut incident_settings: Value = sqlx::query_scalar("select value from core.setting where section = 'incidents.general'")
        .fetch_optional(&auth.db.pool)
        .await?
        .unwrap_or_else(|| json!({}));
    // Nest merges statute rates/rounding/minimumHours over incident settings.
    if let Some(obj) = incident_settings.as_object_mut() {
        if let Some(rates) = settings.get("incidentRates") {
            obj.insert("rates".into(), rates.clone());
        }
        if let Some(rounding) = settings.get("incidentRounding") {
            obj.insert("rounding".into(), rounding.clone());
        }
        if let Some(minimum) = settings.get("incidentMinimumHours") {
            obj.insert("minimumHours".into(), minimum.clone());
        }
    }

    let keyword: String = incident.get("alarm_keyword");
    let kind: String = sqlx::query_scalar(
        "select coalesce(compensation_kind, 'incident') from incidents.alarm_keyword where key = $1",
    )
    .bind(&keyword)
    .fetch_optional(&auth.db.pool)
    .await?
    .unwrap_or_else(|| "incident".to_string());

    let reports = sqlx::query(
        r#"select id, number, department_id, unit, status, alarmed_at, returned_at
           from incidents.report where incident_id = $1 order by id"#,
    )
    .bind(incident.get::<Uuid, _>("id"))
    .fetch_all(&auth.db.pool)
    .await
    .unwrap_or_else(forga_core::error::log_default);

    let report_ids: Vec<Uuid> = reports.iter().map(|r| r.get("id")).collect();
    let personnel = if report_ids.is_empty() {
        vec![]
    } else {
        sqlx::query(
            r#"select id, report_id, person_id, guest_name, vehicle_id, standby_station_id,
                      "from", "to", during_working_hours, allowances, compensation_override
               from incidents.report_personnel where report_id = any($1) order by id"#,
        )
        .bind(&report_ids)
        .fetch_all(&auth.db.pool)
        .await
        .unwrap_or_else(forga_core::error::log_default)
    };
    let vehicles = if report_ids.is_empty() {
        vec![]
    } else {
        sqlx::query(
            r#"select report_id, vehicle_id, alarmed_at, returned_at
               from incidents.report_vehicle where report_id = any($1)"#,
        )
        .bind(&report_ids)
        .fetch_all(&auth.db.pool)
        .await
        .unwrap_or_else(forga_core::error::log_default)
    };

    let person_ids: Vec<String> = personnel
        .iter()
        .filter_map(|p| p.get::<Option<String>, _>("person_id"))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let uuids: Vec<Uuid> = person_ids.iter().filter_map(|p| Uuid::parse_str(p).ok()).collect();
    let names: HashMap<String, String> = if uuids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query("select id::text as id, last_name, first_name from masterdata.person where id = any($1)")
            .bind(&uuids)
            .fetch_all(&auth.db.pool)
            .await?
            .into_iter()
            .map(|r| {
                (
                    r.get::<String, _>("id"),
                    format!("{}, {}", r.get::<String, _>("last_name"), r.get::<String, _>("first_name")),
                )
            })
            .collect()
    };

    let report_json: Vec<Value> = reports
        .iter()
        .map(|report| {
            let report_id: Uuid = report.get("id");
            let report_alarmed: DateTime<Utc> = report.get("alarmed_at");
            let report_returned: DateTime<Utc> = report.get("returned_at");
            let people: Vec<Value> = personnel
                .iter()
                .filter(|p| p.get::<Uuid, _>("report_id") == report_id)
                .map(|p| {
                    let person_id: Option<String> = p.get("person_id");
                    let standby = p
                        .get::<Option<String>, _>("standby_station_id")
                        .map(|s| !s.is_empty())
                        .unwrap_or(false);
                    let vehicle_id: Option<String> = p.get("vehicle_id");
                    let vehicle = if standby {
                        None
                    } else {
                        vehicle_id.as_ref().and_then(|vid| {
                            vehicles.iter().find(|v| {
                                v.get::<Uuid, _>("report_id") == report_id
                                    && v.get::<String, _>("vehicle_id") == *vid
                            }).map(|v| {
                                (
                                    v.get::<Option<DateTime<Utc>>, _>("alarmed_at"),
                                    v.get::<Option<DateTime<Utc>>, _>("returned_at"),
                                )
                            })
                        })
                    };
                    let (from, to) = effective_times(
                        p.get("from"),
                        p.get("to"),
                        report_alarmed,
                        report_returned,
                        vehicle,
                        standby,
                    );
                    let during_working_hours: bool = p.get("during_working_hours");
                    let allowances_val: Value = p.get("allowances");
                    let allowances: Vec<String> = allowances_val
                        .as_array()
                        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                        .unwrap_or_default();
                    let over: Option<Value> = p.get("compensation_override");
                    let amount_override = over.as_ref().and_then(|o| o.get("amount").and_then(Value::as_f64));
                    let (hours, rate, allowances_sum, amount, overridden) = compute_compensation(
                        &from,
                        &to,
                        person_id.is_none(),
                        standby,
                        during_working_hours,
                        &allowances,
                        amount_override,
                        &incident_settings,
                        &kind,
                    );
                    let (payout_amount, refreshment, hints) = if person_id.is_some() {
                        incident_payout(&from, &to, amount, during_working_hours, &settings)
                    } else {
                        (0.0, None, vec![])
                    };
                    let name = person_id
                        .as_ref()
                        .and_then(|id| names.get(id).cloned())
                        .unwrap_or_else(|| p.get::<String, _>("guest_name"));
                    json!({
                        "personId": person_id,
                        "name": name,
                        "from": from,
                        "to": to,
                        "standby": standby,
                        "duringWorkingHours": during_working_hours,
                        "hours": hours,
                        "rate": rate,
                        "allowances": allowances_sum,
                        "computed": amount,
                        "overridden": overridden,
                        "amount": payout_amount,
                        "refreshment": refreshment,
                        "hints": hints,
                    })
                })
                .collect();
            json!({
                "reportId": report_id.to_string(),
                "reportNumber": report.get::<String, _>("number"),
                "departmentId": report.get::<Option<String>, _>("department_id"),
                "unit": report.get::<Option<String>, _>("unit"),
                "status": report.get::<String, _>("status"),
                "personnel": people,
            })
        })
        .collect();

    crate::write::reply(
        StatusCode::OK,
        json!({
            "incidentId": incident.get::<Uuid, _>("id").to_string(),
            "dispatchNumber": incident.get::<String, _>("dispatch_number"),
            "alarmKeyword": keyword,
            "alarmedAt": iso(incident.get("alarmed_at")),
            "compensationKind": kind,
            "reports": report_json,
        }),
    )
}
