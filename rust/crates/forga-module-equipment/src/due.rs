//! Due-date computation matching Nest `equipment-contracts` `due.ts`.

use serde_json::{json, Map, Value};

/// `date` plus months (ISO), clamped to the end of shorter months.
pub fn add_months(date: &str, months: i32) -> Option<String> {
    let parts: Vec<&str> = date.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let y: i32 = parts[0].parse().ok()?;
    let m: i32 = parts[1].parse().ok()?;
    let d: u32 = parts[2].parse().ok()?;
    let total = (y * 12 + (m - 1) + months) as i32;
    let ty = total.div_euclid(12);
    let tm = total.rem_euclid(12) + 1;
    let last = days_in_month(ty, tm as u32)?;
    let day = d.min(last);
    Some(format!("{ty:04}-{tm:02}-{day:02}"))
}

fn days_in_month(year: i32, month: u32) -> Option<u32> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if is_leap(year) { 29 } else { 28 }),
        _ => None,
    }
}

fn is_leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

#[derive(Debug, Clone)]
pub struct LastInspection {
    pub date: String,
    pub next_due_on: Option<String>,
    pub result: Option<String>,
}

/// Nest `computeDues`.
pub fn compute_dues(
    inspections: &[Value],
    last: &std::collections::HashMap<String, LastInspection>,
    triggered: &Map<String, Value>,
    today: &str,
    purchased_on: Option<&str>,
    created_on: &str,
    due_from_recording: bool,
) -> Vec<Value> {
    inspections
        .iter()
        .filter_map(|type_| {
            let key = type_.get("key")?.as_str()?.to_string();
            let name = type_.get("name").cloned().unwrap_or(Value::Null);
            let interval = type_
                .get("intervalMonths")
                .and_then(|v| v.as_i64())
                .map(|n| n as i32);
            let previous = last.get(&key);
            let trigger = triggered
                .get(&key)
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            let mut not_recorded = false;
            let due_on: Option<String> =
                if let Some(ref t) = trigger {
                    if previous.as_ref().map(|p| t.as_str() >= p.date.as_str()).unwrap_or(true) {
                        Some(t.clone())
                    } else {
                        due_from_previous(
                            previous,
                            interval,
                            purchased_on,
                            created_on,
                            due_from_recording,
                            &mut not_recorded,
                        )
                    }
                } else {
                    due_from_previous(
                        previous,
                        interval,
                        purchased_on,
                        created_on,
                        due_from_recording,
                        &mut not_recorded,
                    )
                };

            let overdue = due_on.as_ref().map(|d| d.as_str() <= today).unwrap_or(false);
            Some(json!({
                "key": key,
                "name": name,
                "lastDate": previous.map(|p| Value::String(p.date.clone())).unwrap_or(Value::Null),
                "dueOn": due_on.map(Value::String).unwrap_or(Value::Null),
                "overdue": overdue,
                "notRecorded": not_recorded,
                "expiry": false,
            }))
        })
        .collect()
}

/// Synthetic due entry for the item's expiry date (`expires_on`): retire the item once it is reached.
pub fn expiry_due(expires_on: &str, today: &str) -> Value {
    json!({
        "key": "expires",
        "name": {"de": "Ablauf (aussondern)", "en": "Expiry (retire)"},
        "lastDate": Value::Null,
        "dueOn": expires_on,
        "overdue": expires_on <= today,
        "notRecorded": false,
        "expiry": true,
    })
}

fn due_from_previous(
    previous: Option<&LastInspection>,
    interval: Option<i32>,
    purchased_on: Option<&str>,
    created_on: &str,
    due_from_recording: bool,
    not_recorded: &mut bool,
) -> Option<String> {
    if previous.map(|p| p.result.as_deref() == Some("failed")).unwrap_or(false) {
        return previous.map(|p| p.date.clone());
    }
    if let Some(next) = previous.and_then(|p| p.next_due_on.clone()) {
        return Some(next);
    }
    if let (Some(months), Some(prev)) = (interval, previous) {
        return add_months(&prev.date, months);
    }
    if let (Some(months), Some(purchased)) = (interval, purchased_on) {
        return add_months(purchased, months);
    }
    if interval.is_some() && due_from_recording {
        return Some(created_on.to_string());
    }
    if interval.is_some() && previous.is_none() {
        *not_recorded = true;
    }
    None
}

pub fn with_intervals(inspections: &[Value], overrides: &Map<String, Value>) -> Vec<Value> {
    inspections
        .iter()
        .map(|t| {
            let mut copy = t.clone();
            if let Some(key) = t.get("key").and_then(|k| k.as_str()) {
                if let Some(months) = overrides.get(key).and_then(|v| v.as_i64()) {
                    if let Some(obj) = copy.as_object_mut() {
                        obj.insert("intervalMonths".into(), json!(months));
                    }
                }
            }
            copy
        })
        .collect()
}

pub fn is_blocked(dues: &[Value], lock_when_overdue: bool, today: &str) -> bool {
    lock_when_overdue
        && dues.iter().any(|d| {
            d.get("dueOn")
                .and_then(|v| v.as_str())
                .map(|due| due < today)
                .unwrap_or(false)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_months_clamps_end_of_month() {
        assert_eq!(add_months("2024-01-31", 1).as_deref(), Some("2024-02-29"));
        assert_eq!(add_months("2025-01-31", 1).as_deref(), Some("2025-02-28"));
    }

    #[test]
    fn compute_dues_periodic() {
        let types = vec![json!({
            "key": "check",
            "name": {"de": "Prüfung", "en": "Check"},
            "intervalMonths": 6,
            "trigger": "periodic",
        })];
        let mut last = std::collections::HashMap::new();
        last.insert(
            "check".into(),
            LastInspection {
                date: "2026-06-01".into(),
                next_due_on: None,
                result: Some("passed".into()),
            },
        );
        let dues = compute_dues(&types, &last, &Map::new(), "2026-11-24", None, "2026-01-01", true);
        assert_eq!(dues[0]["dueOn"], "2026-12-01");
        assert_eq!(dues[0]["overdue"], false);
    }
}
