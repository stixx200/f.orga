//! Incident load and position calculation for create/recalculate (Nest `NoticesService.calculate` / `create`).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::error::{ApiResult, ForgaError};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::calculation::round2;
use crate::settings::Config;

const PERSONNEL_KINDS: &[&str] = &[
    "volunteer",
    "fire-watch",
    "career",
    "career-intermediate",
    "career-elevated",
    "career-higher",
];

const PERSONNEL_LABELS: &[(&str, &str)] = &[
    ("volunteer", ""),
    ("fire-watch", " – Brandsicherheitswache"),
    ("career", " – Hauptamt"),
    ("career-intermediate", " – Hauptamt mittlerer Dienst"),
    ("career-elevated", " – Hauptamt gehobener Dienst"),
    ("career-higher", " – Hauptamt höherer Dienst"),
];

const DEBTOR_ROLES: &[&str] = &["causer", "vehicle-keeper", "owner"];

const UNIT_SHORT: &[(&str, &str)] = &[("duty-officer", "EvD")];

#[derive(Debug, Clone)]
pub struct Party {
    pub role: String,
    pub name: String,
    pub street: String,
    pub postal_code: String,
    pub city: String,
}

#[derive(Debug, Clone)]
pub struct Personnel {
    pub person_id: Option<String>,
    pub vehicle_id: Option<String>,
    pub from: String,
    pub to: String,
    pub standby: bool,
}

#[derive(Debug, Clone)]
pub struct VehicleUse {
    pub vehicle_id: String,
    pub alarmed_at: Option<String>,
    pub departed_at: Option<String>,
    pub returned_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ReportData {
    pub report_id: String,
    pub department_id: Option<String>,
    pub unit: Option<String>,
    pub status: String,
    pub alarmed_at: String,
    pub departed_at: Option<String>,
    pub returned_at: String,
    pub personnel: Vec<Personnel>,
    pub vehicles: Vec<VehicleUse>,
    pub parties: Vec<Party>,
}

#[derive(Debug, Clone)]
pub struct IncidentForCostRecovery {
    pub incident_id: String,
    pub dispatch_number: String,
    pub alarm_keyword: String,
    pub alarmed_at: DateTime<Utc>,
    pub location: String,
    pub object: String,
    pub false_alarm_type: Option<String>,
    pub chargeable: bool,
    pub released: bool,
    pub compensation_kind: String,
    pub reports: Vec<ReportData>,
}

fn iso(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn berlin_date(at: DateTime<Utc>) -> String {
    at.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

fn german_date(iso_day: &str) -> String {
    let parts: Vec<&str> = iso_day.split('-').collect();
    if parts.len() == 3 {
        format!("{}.{}.{}", parts[2], parts[1], parts[0])
    } else {
        iso_day.to_string()
    }
}

fn num(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn normalized(value: &str) -> String {
    value
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn debtor_key(name: &str, street: &str, postal: &str, city: &str) -> String {
    [name, street, postal, city]
        .iter()
        .map(|s| normalized(s))
        .collect::<Vec<_>>()
        .join("|")
}

/// Nest `cleanLocation`: drops repeated parts (district equal to the city, …).
pub fn clean_location(location: &str) -> String {
    let parts: Vec<String> = location
        .split(',')
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    let mut kept: Vec<String> = Vec::new();
    for part in parts {
        let lower = part.to_lowercase();
        if kept.iter().any(|k| {
            let kl = k.to_lowercase();
            kl == lower || kl.ends_with(&format!(" {lower}"))
        }) {
            continue;
        }
        kept.push(part);
    }
    kept.join(", ")
}

fn location_text(location: &Value) -> (String, String) {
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
    let text = [street.as_str(), city.as_str(), district]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let object = location
        .get("object")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    (clean_location(&text), object)
}

/// Nest `billableHours`.
pub fn billable_hours(from: &str, to: &str, rounding: &str) -> f64 {
    let Ok(start) = DateTime::parse_from_rfc3339(from) else {
        return 0.0;
    };
    let Ok(end) = DateTime::parse_from_rfc3339(to) else {
        return 0.0;
    };
    let minutes = ((end.timestamp_millis() - start.timestamp_millis()) as f64 / 60_000.0).max(0.0);
    if minutes == 0.0 {
        return 0.0;
    }
    match rounding {
        "started-half-hour" => (minutes / 30.0).ceil() / 2.0,
        "started-hour" => (minutes / 60.0).ceil(),
        // half-then-hour (default)
        _ => {
            if minutes <= 30.0 {
                0.5
            } else {
                (minutes / 60.0).ceil()
            }
        }
    }
}

/// Nest `suggestOffense`.
pub fn suggest_offense(false_alarm_type: Option<&str>, compensation_kind: &str) -> Option<&'static str> {
    match false_alarm_type {
        Some("fire-alarm-system") => Some("fire-alarm-system"),
        Some("malicious") => Some("false-alarm"),
        _ if compensation_kind == "fire-watch" => Some("voluntary"),
        _ => None,
    }
}

fn unit_short(unit: Option<&str>) -> String {
    unit.and_then(|u| UNIT_SHORT.iter().find(|(k, _)| *k == u).map(|(_, s)| (*s).to_string()))
        .unwrap_or_default()
}

fn personnel_label_suffix(kind: &str) -> &'static str {
    PERSONNEL_LABELS
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, s)| *s)
        .unwrap_or("")
}

fn inherited_times(report_alarmed: &str, report_returned: &str, vehicle: Option<&VehicleUse>) -> (String, String) {
    let from = vehicle
        .and_then(|v| v.alarmed_at.clone())
        .unwrap_or_else(|| report_alarmed.to_string());
    let to = vehicle
        .and_then(|v| v.returned_at.clone())
        .unwrap_or_else(|| report_returned.to_string());
    (from, to)
}

fn effective_times(
    own_from: Option<String>,
    own_to: Option<String>,
    report_alarmed: &str,
    report_returned: &str,
    vehicle: Option<&VehicleUse>,
) -> (String, String) {
    let (inh_from, inh_to) = inherited_times(report_alarmed, report_returned, vehicle);
    (
        own_from.unwrap_or(inh_from),
        own_to.unwrap_or(inh_to),
    )
}

pub async fn load_incident(pool: &PgPool, incident_id: &str) -> ApiResult<IncidentForCostRecovery> {
    let unknown = || ForgaError::new(axum::http::StatusCode::NOT_FOUND, "cost-recovery.unknownIncident");
    let id = Uuid::parse_str(incident_id).map_err(|_| unknown())?;

    let incident = sqlx::query(
        r#"select i.id, i.dispatch_number, i.alarm_keyword, i.alarmed_at, i.location, i.chargeable,
                  i.statistics, i.billing_released_at, k.false_alarm_type, k.compensation_kind, k.main_type
           from incidents.incident i
           left join incidents.alarm_keyword k on k.key = i.alarm_keyword
           where i.id = $1"#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(unknown)?;

    let location: Value = incident.get("location");
    let (location_text, object) = location_text(&location);
    let statistics: Option<Value> = incident.get("statistics");
    let false_alarm_type = statistics
        .as_ref()
        .and_then(|s| s.get("falseAlarmType"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| incident.get::<Option<String>, _>("false_alarm_type"));

    let reports_rows = sqlx::query(
        r#"select id, department_id, unit, status, alarmed_at, departed_at, returned_at, "primary"
           from incidents.report where incident_id = $1
           order by "primary" desc, alarmed_at"#,
    )
    .bind(id)
    .fetch_all(pool)
    .await?;

    let mut reports = Vec::new();
    for r in reports_rows {
        let report_id: Uuid = r.get("id");
        let report_alarmed: DateTime<Utc> = r.get("alarmed_at");
        let report_returned: DateTime<Utc> = r.get("returned_at");
        let report_alarmed_iso = iso(report_alarmed);
        let report_returned_iso = iso(report_returned);

        let vehicles_rows = sqlx::query(
            r#"select vehicle_id, alarmed_at, departed_at, returned_at
               from incidents.report_vehicle where report_id = $1"#,
        )
        .bind(report_id)
        .fetch_all(pool)
        .await?;
        let vehicles: Vec<VehicleUse> = vehicles_rows
            .into_iter()
            .map(|v| VehicleUse {
                vehicle_id: v.get::<String, _>("vehicle_id"),
                alarmed_at: v
                    .get::<Option<DateTime<Utc>>, _>("alarmed_at")
                    .map(iso),
                departed_at: v
                    .get::<Option<DateTime<Utc>>, _>("departed_at")
                    .map(iso),
                returned_at: v
                    .get::<Option<DateTime<Utc>>, _>("returned_at")
                    .map(iso),
            })
            .collect();

        let personnel_rows = sqlx::query(
            r#"select person_id, vehicle_id, standby_station_id, "from", "to"
               from incidents.report_personnel where report_id = $1"#,
        )
        .bind(report_id)
        .fetch_all(pool)
        .await?;
        let personnel = personnel_rows
            .into_iter()
            .map(|p| {
                let vehicle_id: Option<String> = p.get("vehicle_id");
                let standby: Option<String> = p.get("standby_station_id");
                let vehicle = if standby.is_some() {
                    None
                } else {
                    vehicles.iter().find(|v| Some(v.vehicle_id.as_str()) == vehicle_id.as_deref())
                };
                let (from, to) = effective_times(
                    p.get::<Option<DateTime<Utc>>, _>("from").map(iso),
                    p.get::<Option<DateTime<Utc>>, _>("to").map(iso),
                    &report_alarmed_iso,
                    &report_returned_iso,
                    vehicle,
                );
                Personnel {
                    person_id: p.get("person_id"),
                    vehicle_id,
                    from,
                    to,
                    standby: standby.is_some(),
                }
            })
            .collect();

        let parties_rows = sqlx::query(
            r#"select role, name, street, postal_code, city
               from incidents.involved_party where report_id = $1"#,
        )
        .bind(report_id)
        .fetch_all(pool)
        .await?;
        let parties = parties_rows
            .into_iter()
            .map(|p| Party {
                role: p.get("role"),
                name: p.get("name"),
                street: p.get("street"),
                postal_code: p.get("postal_code"),
                city: p.get("city"),
            })
            .collect();

        reports.push(ReportData {
            report_id: report_id.to_string(),
            department_id: r.get::<Option<String>, _>("department_id"),
            unit: r.get("unit"),
            status: r.get("status"),
            alarmed_at: report_alarmed_iso,
            departed_at: r.get::<Option<DateTime<Utc>>, _>("departed_at").map(iso),
            returned_at: report_returned_iso,
            personnel,
            vehicles,
            parties,
        });
    }

    let released = incident.get::<Option<DateTime<Utc>>, _>("billing_released_at").is_some()
        && !reports.is_empty()
        && reports.iter().all(|r| r.status.starts_with("released"));

    Ok(IncidentForCostRecovery {
        incident_id: id.to_string(),
        dispatch_number: incident.get("dispatch_number"),
        alarm_keyword: incident.get("alarm_keyword"),
        alarmed_at: incident.get("alarmed_at"),
        location: location_text,
        object,
        false_alarm_type,
        chargeable: incident.get("chargeable"),
        released,
        compensation_kind: incident
            .get::<Option<String>, _>("compensation_kind")
            .unwrap_or_else(|| "incident".into()),
        reports,
    })
}

/// Nest `calculate`: personnel/vehicle positions and materials from equipment usage.
pub async fn calculate(pool: &PgPool, incident: &IncidentForCostRecovery, config: &Config) -> ApiResult<(Vec<Value>, i32)> {
    let date = berlin_date(incident.alarmed_at);
    let departments: HashMap<String, String> = sqlx::query("select id::text, coalesce(nullif(short_name, ''), name) from masterdata.department")
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|r| (r.get::<String, _>(0), r.get::<String, _>(1)))
        .collect();

    let vehicles: HashMap<String, (String, String)> = sqlx::query(
        r#"select id::text,
                  coalesce(nullif(radio_call_sign, ''), designation) as label,
                  coalesce(nullif(cost_recovery_category, ''), vehicle_type) as category
           from masterdata.vehicle"#,
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| {
        (
            r.get::<String, _>(0),
            (r.get::<String, _>(1), r.get::<String, _>(2)),
        )
    })
    .collect();

    let person_ids: Vec<String> = incident
        .reports
        .iter()
        .flat_map(|r| r.personnel.iter().filter_map(|p| p.person_id.clone()))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut employment: HashMap<String, String> = HashMap::new();
    if !person_ids.is_empty() {
        let rows = sqlx::query("select id::text, employment from masterdata.person where id::text = any($1)")
            .bind(&person_ids)
            .fetch_all(pool)
            .await?;
        for row in rows {
            employment.insert(row.get(0), row.get(1));
        }
    }

    let fire_watch = incident.compensation_kind == "fire-watch";
    let kind_of = |person_id: Option<&str>| -> String {
        if fire_watch {
            return "fire-watch".into();
        }
        let Some(id) = person_id else {
            return "volunteer".into();
        };
        match employment.get(id).map(String::as_str) {
            Some("career-intermediate") | Some("career-elevated") | Some("career-higher") => {
                let e = employment.get(id).unwrap();
                if config.personnel_rates.iter().any(|r| r.key == *e) {
                    e.clone()
                } else {
                    "career".into()
                }
            }
            Some("fire-service-employee") => "career".into(),
            _ => "volunteer".into(),
        }
    };

    let mut usage: HashMap<String, (String, String)> = HashMap::new();
    for report in &incident.reports {
        for v in &report.vehicles {
            let from = v
                .departed_at
                .clone()
                .or_else(|| report.departed_at.clone())
                .unwrap_or_else(|| report.alarmed_at.clone());
            let to = v
                .returned_at
                .clone()
                .unwrap_or_else(|| report.returned_at.clone());
            usage
                .entry(v.vehicle_id.clone())
                .and_modify(|(known_from, known_to)| {
                    if from.as_str() < known_from.as_str() {
                        *known_from = from.clone();
                    }
                    if to.as_str() > known_to.as_str() {
                        *known_to = to.clone();
                    }
                })
                .or_insert((from, to));
        }
    }

    let stock_categories: HashSet<String> = sqlx::query_scalar(
        "select key from equipment.category where tracking = 'stock'",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default)
    .into_iter()
    .collect();

    let mut billed = HashSet::new();
    let mut positions = Vec::new();
    let mut guests_not_charged = 0i32;

    for report in &incident.reports {
        let present: Vec<&Personnel> = report
            .personnel
            .iter()
            .filter(|p| config.charge_standby || !p.standby)
            .collect();
        let guests: Vec<&&Personnel> = present.iter().filter(|p| p.person_id.is_none()).collect();
        let charged: Vec<&Personnel> = if config.guests == "volunteer" {
            present.clone()
        } else {
            present.iter().copied().filter(|p| p.person_id.is_some()).collect()
        };
        let uncharged = if config.guests == "volunteer" {
            0
        } else {
            guests.len() as i32
        };
        guests_not_charged += uncharged;

        let dept_label = report
            .department_id
            .as_ref()
            .and_then(|d| departments.get(d).cloned())
            .unwrap_or_else(|| unit_short(report.unit.as_deref()));

        for kind in PERSONNEL_KINDS {
            let group: Vec<&Personnel> = charged
                .iter()
                .copied()
                .filter(|p| kind_of(p.person_id.as_deref()) == *kind)
                .collect();
            if group.is_empty() {
                continue;
            }
            let rate = config.personnel_rate_on(kind, &date);
            let each: Vec<f64> = group
                .iter()
                .map(|p| billable_hours(&p.from, &p.to, &config.rounding))
                .collect();
            let hours = round2(each.iter().sum());
            let amount = round2(hours * rate.unwrap_or(0.0));
            let count = if group.len() == 1 {
                "1 Person".to_string()
            } else {
                format!("{} Personen", group.len())
            };
            let rate_hint = if rate.is_none() { " – kein Satz" } else { "" };
            let label = format!(
                "Personal {dept_label}{} ({count}){rate_hint}",
                personnel_label_suffix(kind)
            )
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
            let hours_each = if each.iter().all(|h| (*h - each[0]).abs() < 1e-9) {
                Some(each[0])
            } else {
                None
            };
            positions.push(json!({
                "kind": "personnel",
                "label": label,
                "quantity": num(hours),
                "unit": "h",
                "rate": num(rate.unwrap_or(0.0)),
                "amount": num(amount),
                "computedAmount": num(amount),
                "reason": "",
                "category": kind,
                "vehicleId": null,
                "persons": group.len() as i64,
                "hoursEach": hours_each.map(num),
            }));
        }

        for v in &report.vehicles {
            if !billed.insert(v.vehicle_id.clone()) {
                continue;
            }
            let (label_base, category) = vehicles
                .get(&v.vehicle_id)
                .cloned()
                .unwrap_or_else(|| ("Fahrzeug".into(), String::new()));
            let rate = config.vehicle_rate_on(&category, &date);
            let (from, to) = usage.get(&v.vehicle_id).cloned().unwrap_or_else(|| {
                (
                    report.departed_at.clone().unwrap_or_else(|| report.alarmed_at.clone()),
                    report.returned_at.clone(),
                )
            });
            let hours = billable_hours(&from, &to, config.vehicle_rounding());
            let amount = round2(hours * rate.unwrap_or(0.0));
            let rate_hint = if rate.is_none() { " – kein Satz" } else { "" };
            positions.push(json!({
                "kind": "vehicle",
                "label": format!("{label_base}{rate_hint}"),
                "quantity": num(hours),
                "unit": "h",
                "rate": num(rate.unwrap_or(0.0)),
                "amount": num(amount),
                "computedAmount": num(amount),
                "reason": "",
                "category": category,
                "vehicleId": v.vehicle_id,
                "persons": null,
                "hoursEach": null,
            }));
        }

        let usage_rows = sqlx::query(
            r#"select u.quantity, i.name, i.inventory_number, i.category_key
               from equipment.usage u
               join equipment.item i on i.id = u.item_id
               where u.report_id = $1 and u.source = 'incidents'"#,
        )
        .bind(&report.report_id)
        .fetch_all(pool)
        .await
        .unwrap_or_else(forga_core::error::log_default);

        for used in usage_rows {
            let category: String = used.get("category_key");
            if !stock_categories.contains(&category) {
                continue;
            }
            let inventory: String = used.get("inventory_number");
            let name: String = used.get("name");
            let quantity: i32 = used.get("quantity");
            let material = config
                .materials
                .iter()
                .find(|m| m.key == inventory || m.name == name);
            let price = material.map(|m| m.price).unwrap_or(0.0);
            let amount = round2(quantity as f64 * price);
            positions.push(json!({
                "kind": "material",
                "label": material.map(|m| m.name.as_str()).unwrap_or(name.as_str()),
                "quantity": quantity,
                "unit": material.map(|m| m.unit.as_str()).unwrap_or("Stück"),
                "rate": num(price),
                "amount": num(amount),
                "computedAmount": num(amount),
                "reason": "",
                "category": null,
                "vehicleId": null,
                "persons": null,
                "hoursEach": null,
            }));
        }
    }

    Ok((positions, guests_not_charged))
}

pub fn fill_template(template: &str, incident: &IncidentForCostRecovery, basis: &str) -> String {
    template
        .replace("{date}", &german_date(&berlin_date(incident.alarmed_at)))
        .replace(
            "{location}",
            if incident.location.is_empty() {
                "–"
            } else {
                &incident.location
            },
        )
        .replace("{basis}", basis)
}

pub fn merge_debtors(debtors: Vec<Value>) -> Vec<Value> {
    let mut seen = HashMap::new();
    let mut out = Vec::new();
    for d in debtors {
        let key = debtor_key(
            d.get("name").and_then(Value::as_str).unwrap_or(""),
            d.get("street").and_then(Value::as_str).unwrap_or(""),
            d.get("postalCode").and_then(Value::as_str).unwrap_or(""),
            d.get("city").and_then(Value::as_str).unwrap_or(""),
        );
        if seen.insert(key, ()).is_none() {
            out.push(d);
        }
    }
    out
}

pub fn position_key(p: &Value) -> String {
    let kind = p.get("kind").and_then(Value::as_str).unwrap_or("");
    if kind == "vehicle" {
        if let Some(id) = p.get("vehicleId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return format!("vehicle:{id}");
        }
    }
    let label = p.get("label").and_then(Value::as_str).unwrap_or("");
    format!("{kind}:{label}")
}

pub async fn build_debtors(pool: &PgPool, incident: &IncidentForCostRecovery) -> ApiResult<Vec<Value>> {
    let book = sqlx::query("select name, street, postal_code, city from cost_recovery.address_book")
        .fetch_all(pool)
        .await?;
    let mut debtors = Vec::new();
    for report in &incident.reports {
        for p in &report.parties {
            if !DEBTOR_ROLES.contains(&p.role.as_str()) {
                continue;
            }
            let known = book.iter().find(|b| {
                b.get::<String, _>("name").eq_ignore_ascii_case(&p.name)
            });
            if let Some(b) = known {
                debtors.push(json!({
                    "name": b.get::<String, _>("name"),
                    "street": b.get::<String, _>("street"),
                    "postalCode": b.get::<String, _>("postal_code"),
                    "city": b.get::<String, _>("city"),
                    "role": p.role,
                }));
            } else {
                debtors.push(json!({
                    "name": p.name,
                    "street": p.street,
                    "postalCode": p.postal_code,
                    "city": p.city,
                    "role": p.role,
                }));
            }
        }
    }
    Ok(merge_debtors(debtors))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_repeated_city() {
        assert_eq!(
            clean_location("Hauptstraße 1, 12345 Musterstadt, Musterstadt"),
            "Hauptstraße 1, 12345 Musterstadt"
        );
    }

    #[test]
    fn billable_half_then_hour() {
        assert_eq!(
            billable_hours("2026-01-01T10:00:00.000Z", "2026-01-01T10:20:00.000Z", "half-then-hour"),
            0.5
        );
        assert_eq!(
            billable_hours("2026-01-01T10:00:00.000Z", "2026-01-01T11:01:00.000Z", "half-then-hour"),
            2.0
        );
    }
}
