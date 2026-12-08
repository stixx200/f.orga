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
        .unwrap_or(24.0);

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

#[cfg(test)]
mod tests {
    use super::*;

    fn t(time: &str) -> String {
        format!("2026-10-21T{time}:00+02:00")
    }

    fn settings() -> Value {
        json!({ "longDurationHours": 24.0, "rules": {} })
    }

    fn person(key: &str) -> Assignment {
        Assignment {
            key: key.into(),
            person_id: Some(key.into()),
            label: key.into(),
            vehicle_id: Some("lf".into()),
            standby_station_id: None,
            from: t("13:05"),
            to: t("15:50"),
            breathing_apparatus: false,
            loss_of_earnings: false,
            during_working_hours: false,
            rate_missing: false,
        }
    }

    fn vehicles(seats: i32) -> HashMap<String, (i32, String)> {
        HashMap::from([("lf".to_string(), (seats, "LF 20".to_string()))])
    }

    fn qualified() -> HashMap<String, Vec<String>> {
        HashMap::from([("jonas".to_string(), vec!["breathing-apparatus".to_string()])])
    }

    fn base() -> RuleInput {
        RuleInput {
            primary: true,
            incident_has_primary: true,
            times: Times { alarmed_at: t("13:05"), departed_at: None, arrived_at: None, ended_at: None, returned_at: t("15:50") },
            end_confirmed: true,
            incident_alarmed_at: None,
            situation: "Rauch aus Fenster".into(),
            actions: "Innenangriff".into(),
            incident_has_statistics: true,
            department_id: None,
            unit: None,
            keyword_main_type: Some(Some("fire".into())),
            keyword_requires_vehicle: Some(true),
            personnel: vec![person("jonas")],
            same_incident: vec![],
            other_incidents: vec![],
            vehicle_times: vec![],
            vehicles: vehicles(9),
            qualifications: qualified(),
            persons: HashMap::new(),
            minimum_age: None,
            breathing_fitness: HashMap::new(),
        }
    }

    fn times(alarmed: &str, returned: &str) -> Times {
        Times { alarmed_at: alarmed.into(), departed_at: None, arrived_at: None, ended_at: None, returned_at: returned.into() }
    }

    fn label(f: &Value) -> String {
        let subject = f["subject"].as_str().map(|s| format!(":{s}")).unwrap_or_default();
        format!("{}:{}{}", f["level"].as_str().unwrap(), f["rule"].as_str().unwrap(), subject)
    }

    fn rules_with(input: &RuleInput, settings: &Value) -> Vec<String> {
        evaluate_rules(input, settings).iter().map(label).collect()
    }

    fn rules(input: &RuleInput) -> Vec<String> {
        rules_with(input, &settings())
    }

    fn vt(vehicle: &str, alarmed: Option<String>, departed: Option<String>, returned: Option<String>) -> VehicleTimes {
        VehicleTimes { vehicle_id: vehicle.into(), alarmed_at: alarmed, departed_at: departed, returned_at: returned }
    }

    fn facts(status: &str, departments: &[&str], birth: &str) -> HashMap<String, PersonFacts> {
        HashMap::from([(
            "jonas".to_string(),
            PersonFacts { status: status.into(), department_ids: departments.iter().map(|d| d.to_string()).collect(), birth_date: Some(birth.into()) },
        )])
    }

    #[test]
    fn accepts_a_complete_report() {
        assert!(rules(&base()).is_empty());
    }

    #[test]
    fn requires_a_primary_report_content_and_personnel() {
        let input = RuleInput { incident_has_primary: false, situation: String::new(), actions: String::new(), personnel: vec![], ..base() };
        assert_eq!(rules(&input), ["error:primary-missing", "error:report-empty", "error:no-personnel"]);
    }

    #[test]
    fn reports_missing_statistics_on_the_primary_report_only_and_only_for_counted_keywords() {
        assert_eq!(rules(&RuleInput { incident_has_statistics: false, ..base() }), ["error:statistics-missing"]);
        assert!(rules(&RuleInput { primary: false, incident_has_statistics: false, ..base() }).is_empty());
        assert!(rules(&RuleInput {
            keyword_main_type: Some(None),
            keyword_requires_vehicle: Some(false),
            incident_has_statistics: false,
            ..base()
        })
        .is_empty());
    }

    #[test]
    fn requires_a_vehicle_or_standby_except_for_keywords_without_vehicles() {
        let mut on_foot = person("jonas");
        on_foot.vehicle_id = None;
        assert_eq!(rules(&RuleInput { personnel: vec![on_foot.clone()], ..base() }), ["error:vehicle-missing:jonas"]);
        let mut standby = on_foot.clone();
        standby.standby_station_id = Some("station".into());
        assert!(rules(&RuleInput { personnel: vec![standby], ..base() }).is_empty());
        assert!(rules(&RuleInput { personnel: vec![on_foot], keyword_requires_vehicle: Some(false), ..base() }).is_empty());
    }

    #[test]
    fn reports_overlaps_within_the_incident_as_error_and_with_other_incidents_as_warning() {
        let same = |from: String, to: String| vec![("Ahornfeld".to_string(), vec![(Some("jonas".to_string()), from, to)])];
        assert_eq!(rules(&RuleInput { same_incident: same(t("15:00"), t("16:00")), ..base() }), ["error:personnel-overlap-incident:jonas"]);
        // Back-to-back assignments are allowed.
        assert!(rules(&RuleInput { same_incident: same(t("15:50"), t("17:00")), ..base() }).is_empty());
        let other = |dispatch: &str, from: String, to: String| vec![(dispatch.to_string(), "jonas".to_string(), from, to)];
        assert_eq!(rules(&RuleInput { other_incidents: other("2026-1", t("12:00"), t("13:30")), ..base() }), ["warning:personnel-overlap-other:jonas"]);
        // Duty officer periods over 24 hours are ignored.
        let long = other("EvD", "2026-10-20T00:00:00+02:00".into(), "2026-10-23T00:00:00+02:00".into());
        assert!(rules(&RuleInput { other_incidents: long, ..base() }).is_empty());
    }

    #[test]
    fn checks_times_crew_size_working_hours_rates_and_breathing_apparatus_qualification() {
        assert_eq!(rules(&RuleInput { times: times(&t("15:00"), &t("14:00")), ..base() }), ["error:times-invalid"]);
        let long = times(&t("13:00"), "2026-10-22T14:00:00+02:00");
        assert_eq!(rules(&RuleInput { times: long, ..base() }), ["warning:duration-long"]);
        // The text uses the configured hours.
        let custom = json!({ "longDurationHours": 12.0, "rules": {} });
        let mut all_day = person("jonas");
        all_day.from = t("00:00");
        all_day.to = t("13:00");
        let found = evaluate_rules(&RuleInput { times: times(&t("00:00"), &t("13:00")), personnel: vec![all_day], ..base() }, &custom);
        let summary: Vec<(String, f64)> = found.iter().map(|f| (f["rule"].as_str().unwrap().to_string(), f["params"]["hours"].as_f64().unwrap())).collect();
        assert_eq!(summary, [("duration-long".to_string(), 12.0), ("personnel-duration-long".to_string(), 12.0)]);
        assert!(rules(&RuleInput { vehicles: vehicles(0), ..base() }).is_empty());
        let crowded = evaluate_rules(&RuleInput { personnel: vec![person("a"), person("b")], vehicles: vehicles(1), qualifications: HashMap::new(), ..base() }, &settings());
        assert_eq!(crowded.iter().map(label).collect::<Vec<_>>(), ["warning:crew-exceeded:lf"]);
        // The text names the vehicle.
        assert_eq!(crowded[0]["params"], json!({ "count": 2, "seats": 1, "vehicle": "LF 20" }));
        let mut paid = person("jonas");
        paid.during_working_hours = true;
        paid.loss_of_earnings = true;
        paid.rate_missing = true;
        assert_eq!(rules(&RuleInput { personnel: vec![paid], ..base() }), ["error:working-hours-and-loss-of-earnings:jonas", "warning:rate-missing:jonas"]);
        let mut lena = person("lena");
        lena.breathing_apparatus = true;
        assert_eq!(rules(&RuleInput { personnel: vec![lena], ..base() }), ["warning:breathing-without-qualification:lena"]);
        // Wearers with a red traffic light of the respiratory protection module.
        let mut wearer = person("jonas");
        wearer.breathing_apparatus = true;
        let fitness = |light: &str| HashMap::from([("jonas".to_string(), light.to_string())]);
        assert_eq!(rules(&RuleInput { personnel: vec![wearer.clone()], breathing_fitness: fitness("red"), ..base() }), ["warning:breathing-not-fit:jonas"]);
        assert!(rules(&RuleInput { personnel: vec![wearer], breathing_fitness: fitness("yellow"), ..base() }).is_empty());
    }

    #[test]
    fn checks_report_time_order_confirmed_end_and_incident_alarm() {
        let order = Times { departed_at: Some(t("13:10")), arrived_at: Some(t("13:00")), ..times(&t("13:05"), &t("15:50")) };
        assert_eq!(rules(&RuleInput { times: order, ..base() }), ["warning:times-order"]);
        let ended_late = Times { ended_at: Some(t("16:00")), ..times(&t("13:05"), &t("15:50")) };
        let found = evaluate_rules(&RuleInput { times: ended_late, ..base() }, &settings());
        assert_eq!(found[0]["rule"], "times-order");
        assert_eq!(found[0]["params"], json!({ "first": "endedAt", "second": "returnedAt" }));
        let ordered = Times { departed_at: Some(t("13:08")), arrived_at: Some(t("13:15")), ended_at: Some(t("15:00")), ..times(&t("13:05"), &t("15:50")) };
        assert!(rules(&RuleInput { times: ordered, ..base() }).is_empty());
        assert_eq!(rules(&RuleInput { end_confirmed: false, ..base() }), ["error:end-unconfirmed"]);
        // Primary report: same alarm as the incident; departments alerted later start later, but never earlier.
        assert_eq!(rules(&RuleInput { incident_alarmed_at: Some(t("13:00")), ..base() }), ["warning:incident-time-differs"]);
        assert!(rules(&RuleInput { incident_alarmed_at: Some(t("13:05")), ..base() }).is_empty());
        assert!(rules(&RuleInput { primary: false, incident_alarmed_at: Some(t("13:00")), ..base() }).is_empty());
        assert_eq!(rules(&RuleInput { primary: false, incident_alarmed_at: Some(t("13:10")), ..base() }), ["warning:incident-time-differs"]);
    }

    #[test]
    fn checks_the_times_of_each_person_against_the_report_and_the_configured_long_duration() {
        let assigned = |from: &str, to: &str| {
            let mut p = person("jonas");
            p.from = from.into();
            p.to = to.into();
            p
        };
        assert_eq!(rules(&RuleInput { personnel: vec![assigned(&t("12:00"), &t("14:00"))], ..base() }), ["warning:personnel-times-outside:jonas"]);
        assert_eq!(rules(&RuleInput { personnel: vec![assigned(&t("13:30"), &t("16:00"))], ..base() }), ["warning:personnel-times-outside:jonas"]);
        assert!(rules(&RuleInput { personnel: vec![assigned(&t("13:30"), &t("15:00"))], ..base() }).is_empty());
        let day = "2026-10-20T08:00:00+02:00";
        let long_day = || RuleInput { times: times(day, &t("15:50")), personnel: vec![assigned(day, &t("15:50"))], ..base() };
        assert_eq!(rules(&long_day()), ["warning:duration-long", "warning:personnel-duration-long:jonas"]);
        // A long assignment of the person itself is still compared with other incidents.
        let other = vec![("2026-9".to_string(), "jonas".to_string(), t("09:00"), t("10:00"))];
        assert_eq!(
            rules(&RuleInput { other_incidents: other, ..long_day() }),
            ["warning:duration-long", "warning:personnel-duration-long:jonas", "warning:personnel-overlap-other:jonas"]
        );
    }

    #[test]
    fn checks_own_vehicle_times_against_the_report_and_the_crew_against_the_vehicle() {
        let later = || vec![vt("lf", Some(t("14:00")), Some(t("14:05")), None)];
        let from = |p: &mut Assignment, at: &str| p.from = t(at);
        // The crew follows the alarm of the vehicle (the effective times come from the service).
        let mut follows = person("jonas");
        from(&mut follows, "14:00");
        assert!(rules(&RuleInput { vehicle_times: later(), personnel: vec![follows], ..base() }).is_empty());
        // Own times of a person outside the vehicle's times: warning naming the vehicle.
        let mut early = person("jonas");
        from(&mut early, "13:30");
        let found = evaluate_rules(&RuleInput { vehicle_times: later(), personnel: vec![early.clone()], ..base() }, &settings());
        assert_eq!(found.iter().map(label).collect::<Vec<_>>(), ["warning:personnel-times-outside:jonas"]);
        assert_eq!(found[0]["params"], json!({ "person": "jonas", "vehicle": "LF 20" }));
        // Persons on standby are compared with the report, not with a vehicle.
        let mut standby = early;
        standby.vehicle_id = None;
        standby.standby_station_id = Some("station".into());
        assert!(rules(&RuleInput { vehicle_times: later(), personnel: vec![standby], ..base() }).is_empty());
        // A departure alone does not change the crew's times.
        assert!(rules(&RuleInput { vehicle_times: vec![vt("lf", None, Some(t("13:10")), None)], ..base() }).is_empty());
        // Vehicle alarm or return outside the report (warning).
        let mut at_thirteen = person("jonas");
        from(&mut at_thirteen, "13:00");
        assert_eq!(
            rules(&RuleInput { vehicle_times: vec![vt("lf", Some(t("13:00")), None, None)], personnel: vec![at_thirteen], ..base() }),
            ["warning:vehicle-times-outside:lf"]
        );
        assert_eq!(
            rules(&RuleInput { vehicle_times: vec![vt("lf", None, None, Some(t("16:30")))], personnel: vec![], ..base() }),
            ["error:no-personnel", "warning:vehicle-times-outside:lf"]
        );
        // Alarm, departure and return in the wrong order (error).
        let invalid = evaluate_rules(&RuleInput { vehicle_times: vec![vt("lf", Some(t("15:00")), None, Some(t("14:00")))], personnel: vec![], ..base() }, &settings());
        assert_eq!(invalid.iter().map(|f| format!("{}:{}", f["level"].as_str().unwrap(), f["rule"].as_str().unwrap())).collect::<Vec<_>>(), ["error:no-personnel", "error:vehicle-times-invalid"]);
        assert_eq!(invalid[1]["params"], json!({ "vehicle": "LF 20" }));
        assert_eq!(
            rules(&RuleInput { vehicle_times: vec![vt("lf", Some(t("14:00")), Some(t("13:50")), None)], personnel: vec![], ..base() }),
            ["error:no-personnel", "error:vehicle-times-invalid:lf"]
        );
        assert_eq!(
            rules(&RuleInput { vehicle_times: vec![vt("lf", None, Some(t("15:55")), Some(t("15:00")))], personnel: vec![], ..base() }),
            ["error:no-personnel", "error:vehicle-times-invalid:lf"]
        );
        // Vehicles without own times are not checked.
        assert!(rules(&RuleInput { vehicle_times: vec![vt("lf", None, None, None)], ..base() }).is_empty());
    }

    #[test]
    fn checks_status_membership_and_age_of_persons_on_the_incident_date() {
        let own = || RuleInput { department_id: Some("musterstadt".into()), minimum_age: Some(18), ..base() };
        assert!(rules(&RuleInput { persons: facts("active", &["musterstadt"], "1990-05-01"), ..own() }).is_empty());
        for status in ["youth", "veterans", "passive", "left"] {
            assert_eq!(rules(&RuleInput { persons: facts(status, &["musterstadt"], "1990-05-01"), ..own() }), ["warning:person-not-operational:jonas"]);
        }
        assert_eq!(rules(&RuleInput { persons: facts("active", &["ahornfeld"], "1990-05-01"), ..own() }), ["warning:person-not-member:jonas"]);
        // 18th birthday on the day after the incident.
        assert_eq!(rules(&RuleInput { persons: facts("active", &["musterstadt"], "2008-10-22"), ..own() }), ["warning:person-too-young:jonas"]);
        assert!(rules(&RuleInput { persons: facts("active", &["musterstadt"], "2008-10-21"), ..own() }).is_empty());
        // Guests are not checked.
        let mut guest = person("guest:Gast");
        guest.person_id = None;
        assert!(rules(&RuleInput { persons: facts("active", &["musterstadt"], "1990-05-01"), personnel: vec![guest], ..own() }).is_empty());
    }

    #[test]
    fn takes_the_persons_of_a_brigade_wide_unit_from_every_department_with_a_vehicle_only_if_the_unit_needs_one() {
        let unit = |vehicle_required: bool| {
            let mut on_foot = person("jonas");
            on_foot.vehicle_id = None;
            RuleInput {
                primary: false,
                department_id: None,
                persons: facts("active", &["ahornfeld"], "1990-05-01"),
                unit: Some(vehicle_required),
                personnel: vec![on_foot],
                ..base()
            }
        };
        assert!(rules(&unit(false)).is_empty());
        assert_eq!(rules(&unit(true)), ["error:vehicle-missing:jonas"]);
    }

    #[test]
    fn applies_the_rule_settings() {
        let custom = json!({ "longDurationHours": 24.0, "rules": { "report-empty": { "enabled": false }, "no-personnel": { "level": "warning" } } });
        let input = RuleInput { situation: String::new(), actions: String::new(), personnel: vec![], ..base() };
        assert_eq!(rules_with(&input, &custom), ["warning:no-personnel"]);
    }

    #[test]
    fn treats_touching_intervals_as_not_overlapping() {
        assert!(!overlaps(&t("10:00"), &t("11:00"), &t("11:00"), &t("12:00")));
        assert!(overlaps(&t("10:00"), &t("11:01"), &t("11:00"), &t("12:00")));
    }
}
