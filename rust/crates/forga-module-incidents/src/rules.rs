//! Report validation rules (Nest `domain/rules.ts`).

use std::collections::HashMap;

use chrono::{DateTime, Datelike, NaiveDate};
use chrono_tz::Europe::Berlin;
use serde_json::{json, Map, Value};

const HOUR_MS: i64 = 3_600_000;

const NOT_OPERATIONAL: &[&str] = &["youth", "veterans", "passive", "left"];

fn default_level(rule: &str) -> &'static str {
    match rule {
        "personnel-overlap-other"
        | "duration-long"
        | "rate-missing"
        | "crew-exceeded"
        | "breathing-without-qualification"
        | "breathing-not-fit"
        | "times-order"
        | "incident-time-differs"
        | "personnel-duration-long"
        | "personnel-times-outside"
        | "vehicle-times-outside"
        | "person-not-operational"
        | "person-not-member"
        | "person-too-young" => "warning",
        _ => "error",
    }
}

#[derive(Debug, Clone)]
pub struct Assignment {
    pub key: String,
    pub person_id: Option<String>,
    pub label: String,
    pub vehicle_id: Option<String>,
    pub standby_station_id: Option<String>,
    pub from: String,
    pub to: String,
    pub breathing_apparatus: bool,
    pub loss_of_earnings: bool,
    pub during_working_hours: bool,
    pub rate_missing: bool,
}

#[derive(Debug, Clone)]
pub struct PersonFacts {
    pub status: String,
    pub department_ids: Vec<String>,
    pub birth_date: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RuleInput {
    pub primary: bool,
    pub incident_has_primary: bool,
    pub times: Times,
    pub end_confirmed: bool,
    pub incident_alarmed_at: Option<String>,
    pub situation: String,
    pub actions: String,
    pub incident_has_statistics: bool,
    pub department_id: Option<String>,
    /// `Some` for unit reports (EvD etc.); `None` for department reports.
    pub unit: Option<bool>,
    pub keyword_main_type: Option<Option<String>>,
    pub keyword_requires_vehicle: Option<bool>,
    pub personnel: Vec<Assignment>,
    pub same_incident: Vec<(String, Vec<(Option<String>, String, String)>)>,
    pub other_incidents: Vec<(String, String, String, String)>,
    pub vehicle_times: Vec<VehicleTimes>,
    pub vehicles: HashMap<String, (i32, String)>,
    pub qualifications: HashMap<String, Vec<String>>,
    pub persons: HashMap<String, PersonFacts>,
    pub minimum_age: Option<i32>,
    pub breathing_fitness: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct Times {
    pub alarmed_at: String,
    pub departed_at: Option<String>,
    pub arrived_at: Option<String>,
    pub ended_at: Option<String>,
    pub returned_at: String,
}

#[derive(Debug, Clone)]
pub struct VehicleTimes {
    pub vehicle_id: String,
    pub alarmed_at: Option<String>,
    pub departed_at: Option<String>,
    pub returned_at: Option<String>,
}

fn parse_ms(iso: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|d| d.timestamp_millis())
}

/// Nest `overlaps`: open intervals overlap when each start is before the other's end.
pub fn overlaps(a_from: &str, a_to: &str, b_from: &str, b_to: &str) -> bool {
    match (parse_ms(a_from), parse_ms(a_to), parse_ms(b_from), parse_ms(b_to)) {
        (Some(af), Some(at), Some(bf), Some(bt)) => af < bt && bf < at,
        _ => false,
    }
}

fn duration_hours(from: &str, to: &str) -> f64 {
    match (parse_ms(from), parse_ms(to)) {
        (Some(f), Some(t)) => (t - f) as f64 / HOUR_MS as f64,
        _ => 0.0,
    }
}

fn local_day(iso: &str) -> String {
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

fn age_on(birth: &str, date: &str) -> i32 {
    let parse = |s: &str| {
        let s = &s[..10.min(s.len())];
        NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
    };
    match (parse(birth), parse(date)) {
        (Some(b), Some(d)) => {
            let mut age = d.year() - b.year();
            if (d.month(), d.day()) < (b.month(), b.day()) {
                age -= 1;
            }
            age
        }
        _ => 0,
    }
}

fn wrong_order(times: &Times) -> Option<(String, String)> {
    let steps: Vec<(&str, i64)> = [
        ("alarmedAt", Some(times.alarmed_at.as_str())),
        ("departedAt", times.departed_at.as_deref()),
        ("arrivedAt", times.arrived_at.as_deref()),
        ("endedAt", times.ended_at.as_deref()),
        ("returnedAt", Some(times.returned_at.as_str())),
    ]
    .into_iter()
    .filter_map(|(k, v)| parse_ms(v?).map(|t| (k, t)))
    .collect();
    for i in 1..steps.len() {
        for j in 0..i {
            if steps[j].0 == "alarmedAt" && steps[i].0 == "returnedAt" {
                continue;
            }
            if steps[i].1 < steps[j].1 {
                return Some((steps[j].0.to_string(), steps[i].0.to_string()));
            }
        }
    }
    None
}

fn has_crew_times(v: &VehicleTimes) -> bool {
    v.alarmed_at.is_some() || v.returned_at.is_some()
}

fn inherited(report: &Times, vehicle: Option<&VehicleTimes>) -> (String, String) {
    match vehicle {
        Some(v) => (
            v.alarmed_at
                .clone()
                .unwrap_or_else(|| report.alarmed_at.clone()),
            v.returned_at
                .clone()
                .unwrap_or_else(|| report.returned_at.clone()),
        ),
        None => (report.alarmed_at.clone(), report.returned_at.clone()),
    }
}

pub fn evaluate_rules(input: &RuleInput, settings: &Value) -> Vec<Value> {
    let rules_cfg = settings.get("rules").cloned().unwrap_or(json!({}));
    let long = settings
        .get("longDurationHours")
        .and_then(|v| v.as_f64())
        .unwrap_or(12.0);

    let mut findings: Vec<Value> = Vec::new();
    let mut add = |rule: &str, subject: Option<&str>, params: Map<String, Value>| {
        if let Some(cfg) = rules_cfg.get(rule) {
            if cfg.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
                return;
            }
        }
        let level = rules_cfg
            .get(rule)
            .and_then(|c| c.get("level"))
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| default_level(rule));
        findings.push(json!({
            "rule": rule,
            "level": level,
            "subject": subject,
            "params": params,
        }));
    };

    if !input.incident_has_primary {
        add("primary-missing", None, Map::new());
    }
    if input.situation.trim().is_empty() && input.actions.trim().is_empty() {
        add("report-empty", None, Map::new());
    }
    // Nest: keyword known and mainType not null.
    let counted = matches!(&input.keyword_main_type, Some(Some(_)));

    if input.primary && counted && !input.incident_has_statistics {
        add("statistics-missing", None, Map::new());
    }
    if input.personnel.is_empty() {
        add("no-personnel", None, Map::new());
    }

    let report_from = parse_ms(&input.times.alarmed_at).unwrap_or(0);
    let report_to = parse_ms(&input.times.returned_at).unwrap_or(0);
    if report_to <= report_from {
        add("times-invalid", None, Map::new());
    } else if duration_hours(&input.times.alarmed_at, &input.times.returned_at) > long {
        let mut p = Map::new();
        p.insert("hours".into(), json!(long));
        add("duration-long", None, p);
    }
    if let Some((first, second)) = wrong_order(&input.times) {
        let mut p = Map::new();
        p.insert("first".into(), json!(first));
        p.insert("second".into(), json!(second));
        add("times-order", None, p);
    }
    if !input.end_confirmed {
        add("end-unconfirmed", None, Map::new());
    }
    if let Some(ref incident_alarm) = input.incident_alarmed_at {
        if let Some(ia) = parse_ms(incident_alarm) {
            if input.primary {
                if report_from != ia {
                    add("incident-time-differs", None, Map::new());
                }
            } else if report_from < ia {
                add("incident-time-differs", None, Map::new());
            }
        }
    }

    let vehicle_name = |id: &str| {
        input
            .vehicles
            .get(id)
            .map(|(_, d)| d.clone())
            .unwrap_or_else(|| id.to_string())
    };

    let mut own_vehicle_times: HashMap<String, &VehicleTimes> = HashMap::new();
    for v in &input.vehicle_times {
        if v.alarmed_at.is_none() && v.departed_at.is_none() && v.returned_at.is_none() {
            continue;
        }
        if has_crew_times(v) {
            own_vehicle_times.insert(v.vehicle_id.clone(), v);
        }
        let (from, to) = inherited(&input.times, Some(v));
        let alarm = parse_ms(&from).unwrap_or(0);
        let end = parse_ms(&to).unwrap_or(0);
        let departed = v.departed_at.as_deref().and_then(parse_ms);
        if end <= alarm
            || departed
                .map(|d| d < alarm || d > end)
                .unwrap_or(false)
        {
            let mut p = Map::new();
            p.insert("vehicle".into(), json!(vehicle_name(&v.vehicle_id)));
            add("vehicle-times-invalid", Some(&v.vehicle_id), p);
        } else if report_to > report_from && (alarm < report_from || end > report_to) {
            let mut p = Map::new();
            p.insert("vehicle".into(), json!(vehicle_name(&v.vehicle_id)));
            add("vehicle-times-outside", Some(&v.vehicle_id), p);
        }
    }

    let vehicle_required = input.keyword_requires_vehicle.unwrap_or(true)
        && input.unit.unwrap_or(true);
    let mut crew: HashMap<String, i32> = HashMap::new();

    for p in &input.personnel {
        if vehicle_required && p.vehicle_id.is_none() && p.standby_station_id.is_none() {
            let mut params = Map::new();
            params.insert("person".into(), json!(p.label));
            add("vehicle-missing", Some(&p.key), params);
        }
        let invalid = parse_ms(&p.to).unwrap_or(0) <= parse_ms(&p.from).unwrap_or(0);
        if invalid {
            let mut params = Map::new();
            params.insert("person".into(), json!(p.label));
            add("times-invalid", Some(&p.key), params);
        } else if duration_hours(&p.from, &p.to) > long {
            let mut params = Map::new();
            params.insert("person".into(), json!(p.label));
            params.insert("hours".into(), json!(long));
            add("personnel-duration-long", Some(&p.key), params);
        }
        let vehicle = p
            .vehicle_id
            .as_ref()
            .filter(|_| p.standby_station_id.is_none())
            .and_then(|id| own_vehicle_times.get(id).copied());
        let window = if let Some(v) = vehicle {
            inherited(&input.times, Some(v))
        } else {
            (
                input.times.alarmed_at.clone(),
                input.times.returned_at.clone(),
            )
        };
        if !invalid
            && report_to > report_from
            && parse_ms(&window.1).unwrap_or(0) > parse_ms(&window.0).unwrap_or(0)
            && (parse_ms(&p.from).unwrap_or(0) < parse_ms(&window.0).unwrap_or(0)
                || parse_ms(&p.to).unwrap_or(0) > parse_ms(&window.1).unwrap_or(0))
        {
            let mut params = Map::new();
            params.insert("person".into(), json!(p.label));
            if let Some(vid) = &p.vehicle_id {
                if vehicle.is_some() {
                    params.insert("vehicle".into(), json!(vehicle_name(vid)));
                }
            }
            add("personnel-times-outside", Some(&p.key), params);
        }
        if p.during_working_hours && p.loss_of_earnings {
            let mut params = Map::new();
            params.insert("person".into(), json!(p.label));
            add("working-hours-and-loss-of-earnings", Some(&p.key), params);
        }
        if p.rate_missing {
            let mut params = Map::new();
            params.insert("person".into(), json!(p.label));
            add("rate-missing", Some(&p.key), params);
        }
        if let Some(vid) = &p.vehicle_id {
            *crew.entry(vid.clone()).or_insert(0) += 1;
        }
        let Some(person_id) = &p.person_id else {
            continue;
        };
        if let Some(facts) = input.persons.get(person_id) {
            if NOT_OPERATIONAL.contains(&facts.status.as_str()) {
                let mut params = Map::new();
                params.insert("person".into(), json!(p.label));
                params.insert("status".into(), json!(facts.status));
                add("person-not-operational", Some(&p.key), params);
            } else if let Some(dept) = &input.department_id {
                if input.unit.is_none() && !facts.department_ids.contains(dept) {
                    let mut params = Map::new();
                    params.insert("person".into(), json!(p.label));
                    add("person-not-member", Some(&p.key), params);
                }
            }
            if let (Some(birth), Some(min_age)) = (&facts.birth_date, input.minimum_age) {
                if age_on(birth, &local_day(&input.times.alarmed_at)) < min_age {
                    let mut params = Map::new();
                    params.insert("person".into(), json!(p.label));
                    params.insert("age".into(), json!(min_age));
                    add("person-too-young", Some(&p.key), params);
                }
            }
        }
        let quals = input.qualifications.get(person_id).cloned().unwrap_or_default();
        if p.breathing_apparatus && !quals.iter().any(|q| q == "breathing-apparatus") {
            let mut params = Map::new();
            params.insert("person".into(), json!(p.label));
            add("breathing-without-qualification", Some(&p.key), params);
        } else if p.breathing_apparatus
            && input.breathing_fitness.get(person_id).map(String::as_str) == Some("red")
        {
            let mut params = Map::new();
            params.insert("person".into(), json!(p.label));
            add("breathing-not-fit", Some(&p.key), params);
        }
        for (dept, assignments) in &input.same_incident {
            if assignments.iter().any(|(pid, from, to)| {
                pid.as_deref() == Some(person_id.as_str()) && overlaps(from, to, &p.from, &p.to)
            }) {
                let mut params = Map::new();
                params.insert("person".into(), json!(p.label));
                params.insert("department".into(), json!(dept));
                add("personnel-overlap-incident", Some(&p.key), params);
            }
        }
        for (dispatch, oid, from, to) in &input.other_incidents {
            if oid == person_id
                && duration_hours(from, to) <= long
                && overlaps(from, to, &p.from, &p.to)
            {
                let mut params = Map::new();
                params.insert("person".into(), json!(p.label));
                params.insert("dispatchNumber".into(), json!(dispatch));
                add("personnel-overlap-other", Some(&p.key), params);
            }
        }
    }

    for (vehicle_id, count) in crew {
        if let Some((seats, designation)) = input.vehicles.get(&vehicle_id) {
            if *seats > 0 && count > *seats {
                let mut params = Map::new();
                params.insert("count".into(), json!(count));
                params.insert("seats".into(), json!(*seats));
                params.insert("vehicle".into(), json!(designation));
                add("crew-exceeded", Some(&vehicle_id), params);
            }
        }
    }

    findings
}
