//! Nest `annual-statistics.ts`: compute F1–F120 values and plausibility checks for the state portal.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

#[derive(Clone, Debug)]
pub struct ComputedValue {
    pub question: String,
    pub column: String,
    pub source: String,
    pub value: i64,
}

pub struct StatisticsInput {
    pub reference_date: String,
    pub departments: Vec<DepartmentIn>,
    pub station_count: i64,
    pub permanently_staffed_stations: i64,
    pub members: Vec<MemberIn>,
    pub vehicles: Vec<VehicleIn>,
    pub incidents: Vec<Value>,
    pub own_casualties: Vec<CasualtyIn>,
    pub training_casualties: Vec<CasualtyIn>,
}

pub struct DepartmentIn {
    pub id: String,
    pub department_type: String,
    pub special_tasks: Vec<String>,
    pub statistics_relevant: bool,
}

pub struct MemberIn {
    pub department_ids: Vec<String>,
    pub status: String,
    pub gender: String,
    pub employment: String,
    pub musician: bool,
    pub qualifications: Vec<String>,
    pub driver_license_classes: Vec<String>,
}

pub struct VehicleIn {
    pub statistics_category: String,
    pub status: String,
    pub commissioned_on: Option<String>,
    pub decommissioned_on: Option<String>,
}

pub struct CasualtyIn {
    pub department_type: String,
    pub injured: bool,
    pub killed: bool,
}

fn column_of(department_type: &str) -> Option<&'static str> {
    match department_type {
        "operational" | "special-service" | "command" => Some("D"),
        "youth" | "children" => Some("F"),
        "veterans" => Some("G"),
        "music" => Some("H"),
        _ => None,
    }
}

const SPECIAL_TASK_QUESTIONS: &[(&str, &str)] = &[
    ("ambulance-service", "F3"),
    ("emergency-doctor-vehicle", "F4"),
    ("radiation-protection", "F5"),
    ("hazardous-materials", "F6"),
    ("height-rescue", "F7"),
    ("diving", "F8"),
    ("command-unit", "F9"),
];

const TECHNICAL_QUESTIONS: &[(&str, &str)] = &[
    ("rescue-persons", "F38"),
    ("hazardous-materials", "F39"),
    ("oil-trace", "F40"),
    ("animal-rescue", "F41"),
    ("insects", "F42"),
    ("flood-weather", "F43"),
    ("storm", "F44"),
    ("other", "F45"),
];

const FIRE_SIZE_QUESTIONS: &[(&str, &str)] = &[
    ("small-a", "F29"),
    ("small-b", "F30"),
    ("medium", "F31"),
    ("large", "F32"),
];

const FALSE_ALARM_QUESTIONS: &[(&str, &str)] = &[
    ("good-faith", "F52"),
    ("malicious", "F53"),
    ("fire-alarm-system", "F54"),
];

/// Computes the values of the state template F1–F120 (F121–F129 are entered manually).
pub fn compute_annual_statistics(input: &StatisticsInput) -> Vec<ComputedValue> {
    let mut values: HashMap<String, ComputedValue> = HashMap::new();
    let mut add = |question: &str, column: &str, source: &str, amount: i64| {
        if amount == 0 {
            return;
        }
        let key = format!("{question}:{column}");
        let entry = values.entry(key).or_insert(ComputedValue {
            question: question.to_string(),
            column: column.to_string(),
            source: source.to_string(),
            value: 0,
        });
        entry.value += amount;
    };

    let type_of: HashMap<&str, &str> = input
        .departments
        .iter()
        .map(|d| (d.id.as_str(), d.department_type.as_str()))
        .collect();

    for department in &input.departments {
        let Some(column) = column_of(&department.department_type) else {
            continue;
        };
        if !department.statistics_relevant {
            continue;
        }
        if department.department_type == "operational" {
            add("F2", "D", "masterdata", 1);
        }
        if matches!(department.department_type.as_str(), "youth" | "veterans" | "music") {
            add("F2", column, "masterdata", 1);
        }
        for task in &department.special_tasks {
            if let Some((_, q)) = SPECIAL_TASK_QUESTIONS.iter().find(|(k, _)| *k == task.as_str()) {
                add(q, "D", "masterdata", 1);
            }
        }
    }
    add("F10", "D", "masterdata", input.station_count);
    add("F11", "D", "masterdata", input.permanently_staffed_stations);

    for person in &input.members {
        let types: Vec<&str> = person
            .department_ids
            .iter()
            .filter_map(|id| type_of.get(id.as_str()).copied())
            .collect();
        let operational = types
            .iter()
            .any(|t| matches!(*t, "operational" | "special-service" | "command"))
            && matches!(person.status.as_str(), "active" | "probation");
        if operational {
            add("F13", "D", "masterdata", 1);
            let career = match person.employment.as_str() {
                "career-higher" => Some("F15"),
                "career-elevated" => Some("F16"),
                "career-intermediate" => Some("F17"),
                "fire-service-employee" => Some("F18"),
                _ => None,
            };
            if let Some(q) = career {
                add("F14", "D", "masterdata", 1);
                add(q, "D", "masterdata", 1);
            }
            if person.gender == "female" {
                add("F19", "D", "masterdata", 1);
            }
            if person.qualifications.iter().any(|q| q == "breathing-apparatus") {
                add("F20", "D", "masterdata", 1);
            }
            if person
                .driver_license_classes
                .iter()
                .any(|c| matches!(c.to_uppercase().as_str(), "C" | "CE"))
            {
                add("F21", "D", "masterdata", 1);
            }
            if person.qualifications.iter().any(|q| q == "group-leader") {
                add("F22", "D", "masterdata", 1);
            }
            if person.qualifications.iter().any(|q| q == "platoon-leader") {
                add("F23", "D", "masterdata", 1);
            }
            if person.musician {
                add("F24", "D", "masterdata", 1);
            }
        }
        if person.employment == "administration-employee" {
            add("F25", "D", "masterdata", 1);
        }
        let mut columns: HashSet<&str> = HashSet::new();
        for t in &types {
            if let Some(c) = column_of(t) {
                if c != "D" {
                    columns.insert(c);
                }
            }
        }
        for column in columns {
            add("F12", column, "masterdata", 1);
            if person.gender == "female" {
                add("F19", column, "masterdata", 1);
            }
        }
    }

    for casualty in &input.own_casualties {
        let column = column_of(&casualty.department_type).unwrap_or("D");
        if casualty.injured {
            add("F26", column, "incidents", 1);
        }
        if casualty.killed {
            add("F27", column, "incidents", 1);
        }
    }
    for casualty in &input.training_casualties {
        let column = column_of(&casualty.department_type).unwrap_or("D");
        add("F26", column, "training", 1);
    }

    for s in &input.incidents {
        let own = s.get("ownMunicipality").and_then(Value::as_bool).unwrap_or(false);
        let main = s.get("mainType").and_then(Value::as_str).unwrap_or("");
        if main == "fire" {
            if own {
                add("F28", "D", "incidents", 1);
                if let Some(size) = s.get("fireSize").and_then(Value::as_str) {
                    if let Some((_, q)) = FIRE_SIZE_QUESTIONS.iter().find(|(k, _)| *k == size) {
                        add(q, "D", "incidents", 1);
                    }
                }
            } else {
                add("F33", "D", "incidents", 1);
            }
        }
        if main == "technical-assistance" && !own {
            add("F34", "D", "incidents", 1);
        }
        if !own {
            continue;
        }
        if s.get("disasterPreAlarm").and_then(Value::as_bool) == Some(true) {
            add("F35", "D", "incidents", 1);
        }
        if s.get("disasterOperation").and_then(Value::as_bool) == Some(true) {
            add("F36", "D", "incidents", 1);
        }
        if main == "technical-assistance" {
            add("F37", "D", "incidents", 1);
            if let Some(cat) = s.get("technicalCategory").and_then(Value::as_str) {
                if let Some((_, q)) = TECHNICAL_QUESTIONS.iter().find(|(k, _)| *k == cat) {
                    add(q, "D", "incidents", 1);
                }
            }
        }
        if main == "other" {
            add("F50", "D", "incidents", 1);
        }
        if main == "false-alarm" {
            add("F51", "D", "incidents", 1);
            if let Some(fa) = s.get("falseAlarmType").and_then(Value::as_str) {
                if let Some((_, q)) = FALSE_ALARM_QUESTIONS.iter().find(|(k, _)| *k == fa) {
                    add(q, "D", "incidents", 1);
                }
            }
        }
        let rescued = s.get("rescued").and_then(Value::as_i64).unwrap_or(0);
        let smoke = s.get("rescuedSmokeInhalation").and_then(Value::as_i64).unwrap_or(0);
        let dead = s.get("dead").and_then(Value::as_i64).unwrap_or(0);
        let animals = s.get("animalsRescued").and_then(Value::as_i64).unwrap_or(0);
        let vehicle_fire = s.get("vehicleFire").and_then(Value::as_bool) == Some(true);
        let traffic = s.get("trafficAccident").and_then(Value::as_bool) == Some(true);
        if main == "fire" {
            add("F55", "D", "incidents", rescued);
            if vehicle_fire {
                add("F56", "D", "incidents", rescued);
            }
            add("F57", "D", "incidents", smoke);
            add("F59", "D", "incidents", dead);
            if vehicle_fire {
                add("F60", "D", "incidents", dead);
            }
        }
        if main == "technical-assistance" {
            add("F58", "D", "incidents", rescued);
            add("F61", "D", "incidents", dead);
            if traffic {
                add("F62", "D", "incidents", dead);
            }
        }
        let _ = animals; // F63+ vehicles; animals stay manual / unused in Nest compute after F62
    }

    for vehicle in &input.vehicles {
        let commissioned = vehicle
            .commissioned_on
            .as_deref()
            .map(|d| d <= input.reference_date.as_str())
            .unwrap_or(true);
        let decommissioned = vehicle
            .decommissioned_on
            .as_deref()
            .map(|d| d <= input.reference_date.as_str())
            .unwrap_or(false);
        if commissioned && !decommissioned && vehicle.status != "retired" {
            add(&vehicle.statistics_category, "D", "masterdata", 1);
        }
    }

    values.into_values().filter(|v| v.value > 0).collect()
}

#[derive(Clone, Debug)]
pub struct StatisticsCheck {
    pub code: String,
    pub ok: bool,
    pub params: Value,
}

/// Sum and subset checks of the template; a failed check does not block the export.
pub fn check_annual_statistics(value: &dyn Fn(&str) -> i64) -> Vec<StatisticsCheck> {
    let sum = |keys: &[&str]| keys.iter().map(|k| value(&format!("{k}:D"))).sum::<i64>();
    let equal = |code: &str, total: &str, parts: &[&str]| {
        let total_v = value(&format!("{total}:D"));
        let parts_v = sum(parts);
        StatisticsCheck {
            code: code.to_string(),
            ok: total_v == parts_v,
            params: serde_json::json!({ "total": total_v, "parts": parts_v }),
        }
    };
    let at_most = |code: &str, part: &str, total: &str| {
        let part_v = value(&format!("{part}:D"));
        let total_v = value(&format!("{total}:D"));
        StatisticsCheck {
            code: code.to_string(),
            ok: part_v <= total_v,
            params: serde_json::json!({ "part": part_v, "total": total_v }),
        }
    };
    vec![
        equal("statistics.fireSizes", "F28", &["F29", "F30", "F31", "F32"]),
        equal(
            "statistics.technicalCategories",
            "F37",
            &["F38", "F39", "F40", "F41", "F42", "F43", "F44", "F45"],
        ),
        equal("statistics.falseAlarms", "F51", &["F52", "F53", "F54"]),
        equal("statistics.careerStaff", "F14", &["F15", "F16", "F17", "F18"]),
        at_most("statistics.careerOfMembers", "F14", "F13"),
        at_most("statistics.rescuedVehicleFires", "F56", "F55"),
        at_most("statistics.rescuedSmoke", "F57", "F55"),
        at_most("statistics.deadVehicleFires", "F60", "F59"),
        at_most("statistics.deadTrafficAccidents", "F62", "F61"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_organisation() {
        let values = compute_annual_statistics(&StatisticsInput {
            reference_date: "2026-12-31".into(),
            departments: vec![
                DepartmentIn {
                    id: "op".into(),
                    department_type: "operational".into(),
                    special_tasks: vec!["height-rescue".into()],
                    statistics_relevant: true,
                },
                DepartmentIn {
                    id: "jf".into(),
                    department_type: "youth".into(),
                    special_tasks: vec![],
                    statistics_relevant: true,
                },
            ],
            station_count: 2,
            permanently_staffed_stations: 0,
            members: vec![],
            vehicles: vec![],
            incidents: vec![],
            own_casualties: vec![],
            training_casualties: vec![],
        });
        let map: HashMap<_, _> = values.into_iter().map(|v| (format!("{}:{}", v.question, v.column), v.value)).collect();
        assert_eq!(map.get("F2:D"), Some(&1));
        assert_eq!(map.get("F2:F"), Some(&1));
        assert_eq!(map.get("F7:D"), Some(&1));
        assert_eq!(map.get("F10:D"), Some(&2));
    }

    fn department(id: &str, department_type: &str, special_tasks: &[&str]) -> DepartmentIn {
        DepartmentIn {
            id: id.into(),
            department_type: department_type.into(),
            special_tasks: special_tasks.iter().map(|t| t.to_string()).collect(),
            statistics_relevant: true,
        }
    }

    fn member(department_ids: &[&str], status: &str) -> MemberIn {
        MemberIn {
            department_ids: department_ids.iter().map(|d| d.to_string()).collect(),
            status: status.into(),
            gender: "male".into(),
            employment: "volunteer".into(),
            musician: false,
            qualifications: vec![],
            driver_license_classes: vec![],
        }
    }

    fn stats(extra: Value) -> Value {
        let mut base = serde_json::json!({
            "ownMunicipality": true, "mainType": "fire", "fireSize": null, "technicalCategory": null, "falseAlarmType": null,
            "disasterPreAlarm": false, "disasterOperation": false, "rescued": 0, "rescuedSmokeInhalation": 0, "dead": 0,
            "vehicleFire": false, "trafficAccident": false, "animalsRescued": 0,
        });
        for (key, value) in extra.as_object().unwrap() {
            base[key] = value.clone();
        }
        base
    }

    fn vehicle(category: &str, commissioned_on: Option<&str>, decommissioned_on: Option<&str>) -> VehicleIn {
        VehicleIn {
            statistics_category: category.into(),
            status: "in-service".into(),
            commissioned_on: commissioned_on.map(String::from),
            decommissioned_on: decommissioned_on.map(String::from),
        }
    }

    fn input() -> StatisticsInput {
        StatisticsInput {
            reference_date: "2026-12-31".into(),
            departments: vec![
                department("musterstadt", "operational", &["height-rescue"]),
                department("ahornfeld", "operational", &[]),
                department("jf", "youth", &[]),
                department("alt", "veterans", &[]),
            ],
            station_count: 6,
            permanently_staffed_stations: 0,
            members: vec![],
            vehicles: vec![],
            incidents: vec![],
            own_casualties: vec![],
            training_casualties: vec![],
        }
    }

    fn as_map(values: Vec<ComputedValue>) -> HashMap<String, i64> {
        values.into_iter().map(|v| (format!("{}:{}", v.question, v.column), v.value)).collect()
    }

    fn expected(pairs: &[(&str, i64)]) -> HashMap<String, i64> {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    #[test]
    fn counts_organisation_and_members_per_column() {
        let mut first = member(&["musterstadt"], "active");
        first.gender = "female".into();
        first.qualifications = vec!["breathing-apparatus".into(), "group-leader".into()];
        first.driver_license_classes = vec!["B".into(), "CE".into()];
        let mut second = member(&["musterstadt", "ahornfeld"], "probation");
        second.employment = "career-intermediate".into();
        second.musician = true;
        let mut youth = member(&["jf"], "youth");
        youth.gender = "female".into();
        let values = as_map(compute_annual_statistics(&StatisticsInput {
            members: vec![first, second, member(&["ahornfeld"], "passive"), youth, member(&["alt"], "veterans")],
            ..input()
        }));
        assert_eq!(
            values,
            expected(&[
                ("F2:D", 2), ("F2:F", 1), ("F2:G", 1), ("F7:D", 1), ("F10:D", 6),
                ("F13:D", 2), ("F14:D", 1), ("F17:D", 1), ("F19:D", 1), ("F20:D", 1), ("F21:D", 1), ("F22:D", 1), ("F24:D", 1),
                ("F12:F", 1), ("F19:F", 1), ("F12:G", 1),
            ])
        );
    }

    #[test]
    fn counts_incidents_of_the_own_municipality_by_type_and_category_and_assistance_elsewhere_separately() {
        use serde_json::json;
        let values = as_map(compute_annual_statistics(&StatisticsInput {
            incidents: vec![
                stats(json!({ "fireSize": "small-b", "rescued": 2, "rescuedSmokeInhalation": 1 })),
                stats(json!({ "fireSize": "medium", "vehicleFire": true, "dead": 1 })),
                stats(json!({ "ownMunicipality": false, "fireSize": "large" })),
                stats(json!({ "mainType": "technical-assistance", "technicalCategory": "rescue-persons", "rescued": 1, "trafficAccident": true })),
                stats(json!({ "mainType": "technical-assistance", "technicalCategory": "oil-trace", "ownMunicipality": false })),
                stats(json!({ "mainType": "false-alarm", "falseAlarmType": "fire-alarm-system" })),
                stats(json!({ "mainType": "other" })),
            ],
            own_casualties: vec![CasualtyIn { department_type: "operational".into(), injured: true, killed: false }],
            ..input()
        }));
        for (key, value) in [
            ("F26:D", 1), ("F28:D", 2), ("F30:D", 1), ("F31:D", 1), ("F33:D", 1), ("F34:D", 1),
            ("F37:D", 1), ("F38:D", 1), ("F50:D", 1), ("F51:D", 1), ("F54:D", 1),
            ("F55:D", 2), ("F57:D", 1), ("F58:D", 1), ("F59:D", 1), ("F60:D", 1),
        ] {
            assert_eq!(values.get(key), Some(&value), "{key}");
        }
        assert_eq!(values.get("F32:D"), None);
        assert_eq!(values.get("F40:D"), None);
    }

    #[test]
    fn counts_vehicles_in_service_on_the_reference_date() {
        let values = as_map(compute_annual_statistics(&StatisticsInput {
            vehicles: vec![vehicle("F70", None, None), vehicle("F70", None, None), vehicle("F65", None, Some("2026-06-30")), vehicle("F107", Some("2027-01-15"), None)],
            ..input()
        }));
        assert_eq!(values.get("F70:D"), Some(&2));
        assert_eq!(values.get("F65:D"), None);
        assert_eq!(values.get("F107:D"), None);
    }

    #[test]
    fn reports_sums_that_do_not_add_up() {
        let values: HashMap<&str, i64> = HashMap::from([("F28:D", 3), ("F29:D", 1), ("F30:D", 1), ("F55:D", 1), ("F57:D", 2)]);
        let checks = check_annual_statistics(&|key| values.get(key).copied().unwrap_or(0));
        let failed: Vec<&str> = checks.iter().filter(|c| !c.ok).map(|c| c.code.as_str()).collect();
        assert_eq!(failed, ["statistics.fireSizes", "statistics.rescuedSmoke"]);
    }
}
