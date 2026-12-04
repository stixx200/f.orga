//! Promotion rule evaluation matching Nest `promotions-contracts` `evaluate.ts`.

use serde_json::{json, Map, Value};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct CareerFacts {
    pub rank: Option<String>,
    pub rank_since: Option<String>,
    pub joined_on: Option<String>,
    pub probation_ends_on: Option<String>,
    pub musician: bool,
    pub qualifications: HashMap<String, String>,
    pub offices: Vec<(String, String, Option<String>)>, // office, from, to
    pub rest_periods: Vec<(String, Option<String>)>,    // from, to
}

#[derive(Debug, Clone)]
pub struct Context {
    pub population: Option<i64>,
    pub department_population: Option<i64>,
}

fn add_days(date: &str, days: i64) -> Option<String> {
    let parts: Vec<&str> = date.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let y: i32 = parts[0].parse().ok()?;
    let m: u32 = parts[1].parse().ok()?;
    let d: u32 = parts[2].parse().ok()?;
    let jd = julian_day(y, m, d)? + days;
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

pub fn add_years(date: &str, years: f64) -> Option<String> {
    let parts: Vec<&str> = date.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let y: i32 = parts[0].parse().ok()?;
    let m: i32 = parts[1].parse().ok()?;
    let d: u32 = parts[2].parse().ok()?;
    let whole = years.floor() as i32;
    let months = ((years - years.floor()) * 12.0).round() as i32;
    let total = (y + whole) * 12 + (m - 1) + months;
    let ty = total.div_euclid(12);
    let tm = total.rem_euclid(12) + 1;
    let last = match tm as u32 {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31u32,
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

fn days_between(from: &str, to: &str) -> i64 {
    match (julian_day_parse(from), julian_day_parse(to)) {
        (Some(a), Some(b)) => b - a,
        _ => 0,
    }
}

fn julian_day_parse(date: &str) -> Option<i64> {
    let p: Vec<&str> = date.split('-').collect();
    if p.len() != 3 {
        return None;
    }
    julian_day(p[0].parse().ok()?, p[1].parse().ok()?, p[2].parse().ok()?)
}

pub fn service_end(
    from: &str,
    years: f64,
    rest_periods: &[(String, Option<String>)],
) -> Option<String> {
    let mut end = add_years(from, years)?;
    for _ in 0..=rest_periods.len() {
        let mut days = 0i64;
        for (rf, rt) in rest_periods {
            if rf.as_str() >= end.as_str() {
                continue;
            }
            if rt.as_ref().is_some_and(|t| t.as_str() < from) {
                continue;
            }
            let Some(to) = rt else {
                return None;
            };
            let start = if rf.as_str() < from { from } else { rf.as_str() };
            days += days_between(start, to) + 1;
        }
        let next = add_days(&add_years(from, years)?, days)?;
        if next == end {
            break;
        }
        end = next;
    }
    Some(end)
}

fn latest(dates: &[String]) -> Option<String> {
    dates.iter().max().cloned()
}

fn earliest(dates: &[String]) -> Option<String> {
    dates.iter().min().cloned()
}

/// Nest `explain` → JSON `{ condition, met, metOn, children? }`.
pub fn explain(condition: &Value, facts: &CareerFacts, context: &Context, on: &str) -> Value {
    let ty = condition.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match ty {
        "and" => {
            let children: Vec<Value> = condition
                .get("children")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().map(|c| explain(c, facts, context, on)).collect())
                .unwrap_or_default();
            let dates: Vec<Option<String>> = children
                .iter()
                .map(|c| {
                    if c.get("met") == Some(&json!(true)) {
                        Some(on.to_string())
                    } else {
                        c.get("metOn")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    }
                })
                .collect();
            let met = children.iter().all(|c| c.get("met") == Some(&json!(true)));
            let met_on = if dates.iter().any(|d| d.is_none()) {
                None
            } else {
                latest(&dates.into_iter().flatten().collect::<Vec<_>>())
            };
            json!({
                "condition": condition,
                "met": met,
                "metOn": met_on,
                "children": children,
            })
        }
        "or" => {
            let children: Vec<Value> = condition
                .get("children")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().map(|c| explain(c, facts, context, on)).collect())
                .unwrap_or_default();
            let met = children.iter().any(|c| c.get("met") == Some(&json!(true)));
            let mut dates = Vec::new();
            for c in &children {
                if c.get("met") == Some(&json!(true)) {
                    dates.push(on.to_string());
                } else if let Some(m) = c.get("metOn").and_then(|v| v.as_str()) {
                    dates.push(m.to_string());
                }
            }
            json!({
                "condition": condition,
                "met": met,
                "metOn": earliest(&dates),
                "children": children,
            })
        }
        "rank" => {
            let ranks = condition
                .get("ranks")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let met = facts
                .rank
                .as_ref()
                .is_some_and(|r| ranks.contains(&r.as_str()));
            json!({ "condition": condition, "met": met, "metOn": Value::Null })
        }
        "years-in-rank" | "min-interval" => {
            let years = condition.get("years").and_then(|v| v.as_f64()).unwrap_or(0.0);
            timed(condition, facts.rank_since.as_deref(), years, facts, on)
        }
        "years-since-joining" => {
            let years = condition.get("years").and_then(|v| v.as_f64()).unwrap_or(0.0);
            timed(condition, facts.joined_on.as_deref(), years, facts, on)
        }
        "qualification" => {
            let keys = condition
                .get("keys")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
                .unwrap_or_default();
            let dates: Vec<String> = keys
                .iter()
                .filter_map(|k| facts.qualifications.get(*k).cloned())
                .collect();
            let met_on = earliest(&dates);
            let met = met_on.as_ref().is_some_and(|d| d.as_str() <= on);
            json!({ "condition": condition, "met": met, "metOn": met_on })
        }
        "probation-ended" => {
            let end = facts.probation_ends_on.clone().unwrap_or_default();
            json!({
                "condition": condition,
                "met": end.as_str() <= on,
                "metOn": facts.probation_ends_on,
            })
        }
        "musician" => {
            let value = condition.get("value").and_then(|v| v.as_bool()).unwrap_or(false);
            json!({
                "condition": condition,
                "met": facts.musician == value,
                "metOn": Value::Null,
            })
        }
        "office" => {
            let keys = condition
                .get("keys")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
                .unwrap_or_default();
            let years = condition.get("years").and_then(|v| v.as_f64());
            let current = condition.get("current").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut dates = Vec::new();
            for (office, from, to) in &facts.offices {
                if !keys.contains(&office.as_str()) {
                    continue;
                }
                let met_on = if let Some(y) = years {
                    add_years(from, y).unwrap_or_else(|| from.clone())
                } else {
                    from.clone()
                };
                if to.as_ref().is_some_and(|t| t.as_str() < met_on.as_str()) {
                    continue;
                }
                if current && to.as_ref().is_some_and(|t| t.as_str() < on) {
                    continue;
                }
                dates.push(met_on);
            }
            let met_on = earliest(&dates);
            let met = met_on.as_ref().is_some_and(|d| d.as_str() <= on);
            json!({ "condition": condition, "met": met, "metOn": met_on })
        }
        "population" => {
            let scope = condition.get("scope").and_then(|v| v.as_str()).unwrap_or("");
            let p = if scope == "department" {
                context.department_population.or(context.population)
            } else {
                context.population
            };
            let min = condition.get("min").and_then(|v| v.as_i64());
            let max = condition.get("max").and_then(|v| v.as_i64());
            let met = p.is_some_and(|p| {
                min.map(|m| p >= m).unwrap_or(true) && max.map(|m| p <= m).unwrap_or(true)
            });
            json!({ "condition": condition, "met": met, "metOn": Value::Null })
        }
        _ => json!({ "condition": condition, "met": false, "metOn": Value::Null }),
    }
}

fn timed(
    condition: &Value,
    from: Option<&str>,
    years: f64,
    facts: &CareerFacts,
    on: &str,
) -> Value {
    let met_on = from.and_then(|f| service_end(f, years, &facts.rest_periods));
    let met = met_on.as_ref().is_some_and(|d| d.as_str() <= on);
    json!({ "condition": condition, "met": met, "metOn": met_on })
}

pub fn missing_leaves(e: &Value) -> Vec<Value> {
    if e.get("met") == Some(&json!(true)) {
        return vec![];
    }
    let Some(children) = e.get("children").and_then(|v| v.as_array()) else {
        return vec![e.clone()];
    };
    let cond_type = e
        .get("condition")
        .and_then(|c| c.get("type"))
        .and_then(|v| v.as_str());
    if cond_type == Some("or") {
        let mut with_date: Vec<&Value> = children
            .iter()
            .filter(|c| c.get("metOn").and_then(|v| v.as_str()).is_some())
            .collect();
        with_date.sort_by(|a, b| {
            a.get("metOn")
                .and_then(|v| v.as_str())
                .cmp(&b.get("metOn").and_then(|v| v.as_str()))
        });
        let best = with_date.first().copied().or_else(|| children.first());
        return best.map(missing_leaves).unwrap_or_default();
    }
    children.iter().flat_map(missing_leaves).collect()
}

pub fn starts_from(condition: &Value, rank: Option<&str>) -> bool {
    match condition.get("type").and_then(|v| v.as_str()) {
        Some("rank") => {
            let ranks = condition
                .get("ranks")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
                .unwrap_or_default();
            rank.is_some_and(|r| ranks.contains(&r))
        }
        Some("and") => condition
            .get("children")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().all(|c| starts_from(c, rank)))
            .unwrap_or(true),
        Some("or") => condition
            .get("children")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().any(|c| starts_from(c, rank)))
            .unwrap_or(false),
        _ => true,
    }
}

#[derive(Debug, Clone)]
pub struct Evaluation {
    pub rule: Value,
    pub state: String,
    pub met_on: Option<String>,
    pub explanation: Value,
    pub missing: Vec<Value>,
}

pub fn evaluate_rule(
    rule: &Value,
    facts: &CareerFacts,
    context: &Context,
    on: &str,
    preview_until: &str,
) -> Evaluation {
    let condition = rule.get("condition").cloned().unwrap_or(json!({}));
    let explanation = explain(&condition, facts, context, on);
    let state = if explanation.get("met") == Some(&json!(true)) {
        "fulfilled"
    } else if explanation
        .get("metOn")
        .and_then(|v| v.as_str())
        .is_some_and(|m| m <= preview_until)
        && explain(&condition, facts, context, preview_until).get("met") == Some(&json!(true))
    {
        "preview"
    } else {
        "missing"
    };
    let met_on = if explanation.get("met") == Some(&json!(true)) {
        Some(on.to_string())
    } else {
        explanation
            .get("metOn")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    Evaluation {
        rule: rule.clone(),
        state: state.into(),
        met_on,
        explanation: explanation.clone(),
        missing: missing_leaves(&explanation),
    }
}

pub fn evaluate_person(
    facts: &CareerFacts,
    rules: &[Value],
    context: &Context,
    on: &str,
    preview_until: &str,
    rank_order: &[String],
) -> Option<Evaluation> {
    let current = facts
        .rank
        .as_ref()
        .and_then(|r| rank_order.iter().position(|x| x == r))
        .map(|i| i as i32)
        .unwrap_or(-1);
    let mut candidates: Vec<Evaluation> = rules
        .iter()
        .filter(|r| {
            r.get("active").and_then(|v| v.as_bool()).unwrap_or(false)
                && r.get("rank")
                    .and_then(|v| v.as_str())
                    .and_then(|rank| rank_order.iter().position(|x| x == rank))
                    .is_some_and(|i| i as i32 > current)
                && starts_from(
                    r.get("condition").unwrap_or(&json!({})),
                    facts.rank.as_deref(),
                )
        })
        .map(|r| evaluate_rule(r, facts, context, on, preview_until))
        .collect();

    let weight = |s: &str| match s {
        "fulfilled" => 0,
        "preview" => 1,
        _ => 2,
    };
    let level = |e: &Evaluation| {
        e.rule
            .get("rank")
            .and_then(|v| v.as_str())
            .and_then(|r| rank_order.iter().position(|x| x == r))
            .unwrap_or(0) as i32
    };
    candidates.sort_by(|a, b| {
        weight(&a.state)
            .cmp(&weight(&b.state))
            .then_with(|| {
                if a.state == "missing" {
                    a.met_on
                        .as_deref()
                        .unwrap_or("9999")
                        .cmp(b.met_on.as_deref().unwrap_or("9999"))
                        .then(level(a).cmp(&level(b)))
                } else {
                    level(b).cmp(&level(a))
                }
            })
    });
    candidates.into_iter().next()
}

#[allow(dead_code)]
pub fn rule_map(rule: &Value) -> Map<String, Value> {
    rule.as_object().cloned().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_years_half() {
        assert_eq!(add_years("2020-01-15", 0.25).as_deref(), Some("2020-04-15"));
    }
}
