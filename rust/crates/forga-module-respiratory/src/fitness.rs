//! Fitness evaluation matching Nest `respiratory-protection-contracts` `fitness.ts`.

use serde_json::{json, Value};

pub const QUALIFICATION_BREATHING_APPARATUS: &str = "breathing-apparatus";
pub const QUALIFICATION_CHEMICAL_SUIT: &str = "chemical-suit";

#[derive(Debug, Clone)]
pub struct FitnessRule {
    pub examination: bool,
    pub briefing: bool,
    pub stress_exercise: bool,
    pub exercise: bool,
    pub chemical_suit: bool,
    pub window: String,
    pub min_kilojoules: i32,
    pub min_kilojoules_from_50: i32,
    pub minimum_age: i32,
    pub older_from_age: i32,
    pub examination_months: i32,
    pub examination_months_older: i32,
    pub examination_months_older_light: i32,
    pub examination_interval: String,
    pub incident_replaces_exercise: bool,
    pub lead_days: i32,
    /// Atemschutzstrecke: fixed work in kJ / duration in minutes of a run (`None` = not set).
    pub track_kilojoules: Option<i32>,
    pub track_minutes: Option<i32>,
}

impl Default for FitnessRule {
    fn default() -> Self {
        Self {
            examination: true,
            briefing: true,
            stress_exercise: true,
            exercise: true,
            chemical_suit: true,
            window: "twelve-months".into(),
            min_kilojoules: 80,
            min_kilojoules_from_50: 60,
            minimum_age: 18,
            older_from_age: 50,
            examination_months: 36,
            examination_months_older: 12,
            examination_months_older_light: 24,
            examination_interval: "by-age".into(),
            incident_replaces_exercise: true,
            lead_days: 60,
            track_kilojoules: None,
            track_minutes: None,
        }
    }
}

impl FitnessRule {
    /// Rule of the setting `respiratory-protection.rule`: stored fields over the defaults (`FitnessRule.parse`).
    /// A stored value of the wrong type falls back to the default of that field.
    pub fn from_value(value: &Value) -> Self {
        let mut rule = Self::default();
        let flag = |key: &str, into: &mut bool| {
            if let Some(v) = value.get(key).and_then(Value::as_bool) {
                *into = v;
            }
        };
        let int = |key: &str, into: &mut i32| {
            if let Some(v) = value.get(key).and_then(Value::as_i64) {
                *into = v as i32;
            }
        };
        let opt = |key: &str, into: &mut Option<i32>| {
            if let Some(v) = value.get(key) {
                *into = v.as_i64().map(|v| v as i32);
            }
        };
        flag("examination", &mut rule.examination);
        flag("briefing", &mut rule.briefing);
        flag("stressExercise", &mut rule.stress_exercise);
        flag("exercise", &mut rule.exercise);
        flag("chemicalSuit", &mut rule.chemical_suit);
        flag("incidentReplacesExercise", &mut rule.incident_replaces_exercise);
        if let Some(w) = value.get("window").and_then(Value::as_str) {
            if w == "twelve-months" || w == "calendar-year" {
                rule.window = w.into();
            }
        }
        int("minKilojoules", &mut rule.min_kilojoules);
        int("minKilojoulesFrom50", &mut rule.min_kilojoules_from_50);
        int("minimumAge", &mut rule.minimum_age);
        int("olderFromAge", &mut rule.older_from_age);
        int("examinationMonths", &mut rule.examination_months);
        int("examinationMonthsOlder", &mut rule.examination_months_older);
        int("examinationMonthsOlderLight", &mut rule.examination_months_older_light);
        int("leadDays", &mut rule.lead_days);
        opt("trackKilojoules", &mut rule.track_kilojoules);
        opt("trackMinutes", &mut rule.track_minutes);
        match value.get("examinationInterval") {
            Some(Value::String(s)) if s == "by-age" => {}
            Some(Value::Number(n)) if matches!(n.as_i64(), Some(1..=3)) => {
                rule.examination_interval = n.to_string();
            }
            _ => {}
        }
        rule
    }
}

#[derive(Debug, Clone)]
pub struct FitnessEvidence {
    pub kind: String,
    pub date: String,
    pub valid_until: Option<String>,
    pub kilojoules: Option<i32>,
    pub passed: Option<bool>,
    pub withdrawn: bool,
    pub examination_group: Option<String>,
    pub result: Option<String>,
}

pub fn add_months(date: &str, months: i32) -> Option<String> {
    let parts: Vec<&str> = date.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let y: i32 = parts[0].parse().ok()?;
    let m: i32 = parts[1].parse().ok()?;
    let d: u32 = parts[2].parse().ok()?;
    let total = y * 12 + (m - 1) + months;
    let ty = total.div_euclid(12);
    let tm = total.rem_euclid(12) + 1;
    let last = match tm as u32 {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (ty % 4 == 0 && ty % 100 != 0) || ty % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => return None,
    };
    Some(format!("{ty:04}-{tm:02}-{:02}", d.min(last)))
}

pub fn add_days(date: &str, days: i32) -> Option<String> {
    let parts: Vec<&str> = date.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let y: i32 = parts[0].parse().ok()?;
    let m: u32 = parts[1].parse().ok()?;
    let d: u32 = parts[2].parse().ok()?;
    // Julian day arithmetic
    let jd = julian_day(y, m, d)? + days as i64;
    Some(from_julian_day(jd))
}

fn julian_day(y: i32, m: u32, d: u32) -> Option<i64> {
    let (y, m) = if m <= 2 { (y - 1, m + 12) } else { (y, m) };
    let a = y / 100;
    let b = 2 - a + a / 4;
    Some((36525 * (y + 4716) / 100 + 306 * (m as i32 + 1) / 10 + d as i32 + b - 1524) as i64)
}

fn from_julian_day(jd: i64) -> String {
    let mut l = jd + 68569;
    let n = (4 * l) / 146097;
    l -= (146097 * n + 3) / 4;
    let i = (4000 * (l + 1)) / 1461001;
    l = l - (1461 * i) / 4 + 31;
    let j = (80 * l) / 2447;
    let d = l - (2447 * j) / 80;
    l = j / 11;
    let m = j + 2 - 12 * l;
    let y = 100 * (n - 49) + i + l;
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn age_on(birth_date: Option<&str>, date: &str) -> Option<i32> {
    let birth = birth_date?;
    let bp: Vec<&str> = birth.split('-').collect();
    let dp: Vec<&str> = date.split('-').collect();
    if bp.len() != 3 || dp.len() != 3 {
        return None;
    }
    let by: i32 = bp[0].parse().ok()?;
    let bm: i32 = bp[1].parse().ok()?;
    let bd: i32 = bp[2].parse().ok()?;
    let y: i32 = dp[0].parse().ok()?;
    let m: i32 = dp[1].parse().ok()?;
    let d: i32 = dp[2].parse().ok()?;
    Some(y - by - if m < bm || (m == bm && d < bd) { 1 } else { 0 })
}

fn is_older(rule: &FitnessRule, birth_date: Option<&str>, date: &str) -> bool {
    age_on(birth_date, date).is_some_and(|age| age >= rule.older_from_age)
}

pub fn examination_months(
    rule: &FitnessRule,
    birth_date: Option<&str>,
    date: &str,
    group: Option<&str>,
) -> i32 {
    if rule.examination_interval != "by-age" {
        if let Ok(years) = rule.examination_interval.parse::<i32>() {
            return years * 12;
        }
    }
    if !is_older(rule, birth_date, date) {
        return rule.examination_months;
    }
    if group == Some("up-to-5kg") {
        rule.examination_months_older_light
    } else {
        rule.examination_months_older
    }
}

pub fn minimum_kilojoules(rule: &FitnessRule, birth_date: Option<&str>, date: &str) -> i32 {
    if is_older(rule, birth_date, date) {
        rule.min_kilojoules_from_50
    } else {
        rule.min_kilojoules
    }
}

pub fn evaluate_fitness(
    birth_date: Option<&str>,
    qualifications: &[String],
    evidence: &[FitnessEvidence],
    rule: &FitnessRule,
    today: &str,
) -> (String, Vec<Value>, Option<String>) {
    if !qualifications.iter().any(|q| q == QUALIFICATION_BREATHING_APPARATUS) {
        return (
            "grey".into(),
            vec![json!({
                "key": "qualification",
                "met": false,
                "lastDate": Value::Null,
                "dueOn": Value::Null,
            })],
            None,
        );
    }

    let mut valid: Vec<&FitnessEvidence> = evidence
        .iter()
        .filter(|e| !e.withdrawn && e.date.as_str() <= today)
        .collect();
    valid.sort_by(|a, b| b.date.cmp(&a.date));

    let yearly = |date: &str| -> Option<String> {
        if rule.window == "calendar-year" {
            let y: i32 = date.get(..4)?.parse().ok()?;
            Some(format!("{}-12-31", y + 1))
        } else {
            add_months(date, 12)
        }
    };

    let latest = |kinds: &[&str], accept: &dyn Fn(&FitnessEvidence) -> bool| -> Option<&FitnessEvidence> {
        valid
            .iter()
            .copied()
            .find(|e| kinds.contains(&e.kind.as_str()) && accept(e))
    };

    let condition = |key: &str, found: Option<&FitnessEvidence>, due_on: Option<String>| -> Value {
        let met = due_on.as_ref().is_some_and(|d| d.as_str() >= today);
        json!({
            "key": key,
            "met": met,
            "lastDate": found.map(|e| Value::String(e.date.clone())).unwrap_or(Value::Null),
            "dueOn": due_on.map(Value::String).unwrap_or(Value::Null),
        })
    };

    let mut conditions: Vec<Value> = Vec::new();
    if let Some(age_today) = age_on(birth_date, today) {
        if age_today < rule.minimum_age {
            if let Some(birth) = birth_date {
                conditions.push(json!({
                    "key": "minimum-age",
                    "met": false,
                    "lastDate": Value::Null,
                    "dueOn": add_months(birth, rule.minimum_age * 12),
                }));
            }
        }
    }

    if rule.examination {
        let found = latest(&["examination"], &|_| true);
        if found.is_some_and(|e| e.result.as_deref() == Some("concerns")) {
            let f = found.unwrap();
            conditions.push(json!({
                "key": "examination",
                "met": false,
                "lastDate": f.date,
                "dueOn": f.date,
                "concerns": true,
            }));
        } else {
            let due = found.and_then(|e| {
                e.valid_until.clone().or_else(|| {
                    add_months(
                        &e.date,
                        examination_months(rule, birth_date, &e.date, e.examination_group.as_deref()),
                    )
                })
            });
            conditions.push(condition("examination", found, due));
        }
    }

    if rule.briefing {
        let found = latest(&["briefing"], &|_| true);
        let due = found.and_then(|e| yearly(&e.date));
        conditions.push(condition("briefing", found, due));
    }

    if rule.stress_exercise {
        let accept = |e: &FitnessEvidence| {
            e.passed != Some(false)
                && match e.kilojoules {
                    None => e.passed == Some(true),
                    Some(kj) => kj >= minimum_kilojoules(rule, birth_date, &e.date),
                }
        };
        let found = latest(&["stress-exercise", "training-track"], &accept);
        let due = found.and_then(|e| yearly(&e.date));
        conditions.push(condition("stress-exercise", found, due));
    }

    if rule.exercise {
        let kinds: &[&str] = if rule.incident_replaces_exercise {
            &["exercise", "incident"]
        } else {
            &["exercise"]
        };
        let found = latest(kinds, &|_| true);
        let due = found.and_then(|e| yearly(&e.date));
        conditions.push(condition("exercise", found, due));
    }

    if rule.chemical_suit && qualifications.iter().any(|q| q == QUALIFICATION_CHEMICAL_SUIT) {
        let found = latest(&["chemical-suit"], &|_| true);
        let due = found.and_then(|e| yearly(&e.date));
        conditions.push(condition("chemical-suit", found, due));
    }

    let mut dues: Vec<String> = conditions
        .iter()
        .filter(|c| c.get("key").and_then(|v| v.as_str()) != Some("minimum-age"))
        .filter_map(|c| c.get("dueOn").and_then(|v| v.as_str()).map(str::to_string))
        .collect();
    dues.sort();
    let next_due = dues.first().cloned();
    let unmet = conditions.iter().any(|c| c.get("met") == Some(&json!(false)));
    let yellow_cut = add_days(today, rule.lead_days);
    let color = if unmet {
        "red"
    } else if next_due
        .as_ref()
        .zip(yellow_cut.as_ref())
        .is_some_and(|(n, cut)| n.as_str() <= cut.as_str())
    {
        "yellow"
    } else {
        "green"
    };

    (color.into(), conditions, next_due)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grey_without_qualification() {
        let (color, _, _) = evaluate_fitness(None, &[], &[], &FitnessRule::default(), "2026-11-24");
        assert_eq!(color, "grey");
    }
}
