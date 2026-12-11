//! Incident personnel compensation (Nest `domain/compensation.ts`).

use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use serde_json::Value;

const MINUTE: f64 = 60_000.0;

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

pub fn local_date(iso: &str) -> String {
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

pub fn billable_hours(from: &str, to: &str, rounding: &str) -> f64 {
    let from_ms = DateTime::parse_from_rfc3339(from)
        .ok()
        .map(|d| d.timestamp_millis() as f64)
        .unwrap_or(0.0);
    let to_ms = DateTime::parse_from_rfc3339(to)
        .ok()
        .map(|d| d.timestamp_millis() as f64)
        .unwrap_or(0.0);
    let minutes = ((to_ms - from_ms) / MINUTE).max(0.0);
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
        .and_then(|r| r.get("amount").and_then(|v| v.as_f64()))
}

/// Rate of the day; before the first defined rate of the kind (e.g. a report of the previous year) the oldest
/// rate applies, so that a person never gets nothing only because the settings start later.
fn rate_for(rates: &[Value], kind: &str, date: &str) -> Option<f64> {
    rate_on(rates, kind, date).or_else(|| {
        rates
            .iter()
            .filter(|r| r.get("kind").and_then(|v| v.as_str()) == Some(kind))
            .min_by_key(|r| r.get("validFrom").and_then(|v| v.as_str()).unwrap_or("").to_string())
            .and_then(|r| r.get("amount").and_then(|v| v.as_f64()))
    })
}

#[derive(Debug, Clone)]
pub struct Compensation {
    pub hours: f64,
    pub rate: Option<f64>,
    pub allowances: f64,
    pub amount: f64,
    pub overridden: bool,
}

pub fn compute_compensation(
    from: &str,
    to: &str,
    guest: bool,
    standby: bool,
    during_working_hours: bool,
    allowances: &[String],
    amount_override: Option<(f64, String)>,
    settings: &Value,
    kind: &str,
) -> Compensation {
    let compensate_during = settings
        .get("compensateDuringWorkingHours")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if guest || (during_working_hours && !compensate_during) {
        return Compensation {
            hours: 0.0,
            rate: None,
            allowances: 0.0,
            amount: 0.0,
            overridden: false,
        };
    }
    let effective_kind = if standby { "standby" } else { kind };
    let rounding = settings
        .get("rounding")
        .and_then(|v| v.as_str())
        .unwrap_or("started-hour");
    let billable = billable_hours(from, to, rounding);
    let standby_hours = settings
        .get("standbyHours")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let minimum_hours = settings
        .get("minimumHours")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let hours = if standby {
        standby_hours
    } else if billable > 0.0 && minimum_hours > 0.0 {
        billable.max(minimum_hours)
    } else {
        billable
    };
    let rates = settings
        .get("rates")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let rate = rate_for(&rates, effective_kind, &local_date(from));
    let allowance_defs = settings
        .get("allowances")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let allowances_sum = allowance_defs
        .iter()
        .filter(|a| {
            a.get("key")
                .and_then(|v| v.as_str())
                .map(|k| allowances.iter().any(|x| x == k))
                .unwrap_or(false)
        })
        .filter_map(|a| a.get("amount").and_then(|v| v.as_f64()))
        .sum::<f64>()
        + 0.0; // an empty sum is -0.0, which JSON would show as -0
    let computed = round2(hours * rate.unwrap_or(0.0) + allowances_sum);
    if let Some((amount, _)) = amount_override {
        return Compensation {
            hours,
            rate,
            allowances: allowances_sum,
            amount: round2(amount),
            overridden: true,
        };
    }
    Compensation {
        hours,
        rate,
        allowances: allowances_sum,
        amount: computed,
        overridden: false,
    }
}

pub fn iso(ts: Option<DateTime<Utc>>) -> Option<String> {
    ts.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// Nest `effectiveTimes` / `inheritedTimes`: vehicle alarm+return if present, else report.
pub fn effective_times(
    entry_from: Option<String>,
    entry_to: Option<String>,
    report_alarmed: &str,
    report_returned: &str,
    vehicle: Option<(Option<String>, Option<String>)>,
) -> (String, String) {
    let (inherited_from, inherited_to) = match vehicle {
        Some((alarmed, returned)) => (
            alarmed.unwrap_or_else(|| report_alarmed.to_string()),
            returned.unwrap_or_else(|| report_returned.to_string()),
        ),
        None => (report_alarmed.to_string(), report_returned.to_string()),
    };
    (
        entry_from.unwrap_or(inherited_from),
        entry_to.unwrap_or(inherited_to),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings() -> Value {
        json!({
            "rounding": "started-hour",
            "minimumHours": null,
            "standbyHours": 1.0,
            "compensateDuringWorkingHours": false,
            "rates": [
                { "kind": "incident", "amount": 12.5, "validFrom": "2020-01-01" },
                { "kind": "incident", "amount": 15, "validFrom": "2025-07-01" },
                { "kind": "standby", "amount": 15, "validFrom": "2025-07-01" },
            ],
            "allowances": [{ "key": "dirt", "name": { "de": "Schmutzzulage", "en": "Dirt allowance" }, "amount": 5 }],
        })
    }

    #[derive(Default)]
    struct Entry {
        guest: bool,
        standby: bool,
        during_working_hours: bool,
        allowances: Vec<String>,
        amount_override: Option<(f64, String)>,
    }

    fn compute(from: &str, to: &str, entry: Entry, settings: &Value) -> Compensation {
        compute_compensation(from, to, entry.guest, entry.standby, entry.during_working_hours, &entry.allowances, entry.amount_override, settings, "incident")
    }

    #[test]
    fn counts_started_hours() {
        assert_eq!(billable_hours("2026-10-21T13:05:00+02:00", "2026-10-21T14:10:00+02:00", "started-hour"), 2.0);
        assert_eq!(billable_hours("2026-10-21T13:00:00+02:00", "2026-10-21T14:00:00+02:00", "started-hour"), 1.0);
        assert_eq!(billable_hours("2026-10-21T13:00:00+02:00", "2026-10-21T13:00:00+02:00", "started-hour"), 0.0);
    }

    #[test]
    fn supports_half_hours_and_exact_minutes() {
        assert_eq!(billable_hours("2026-10-21T13:05:00+02:00", "2026-10-21T14:10:00+02:00", "started-half-hour"), 1.5);
        assert_eq!(billable_hours("2026-10-21T13:00:00+02:00", "2026-10-21T13:45:00+02:00", "exact-minutes"), 0.75);
    }

    #[test]
    fn uses_the_rate_valid_on_the_day() {
        let s = settings();
        let rates = s["rates"].as_array().unwrap();
        assert_eq!(rate_on(rates, "incident", "2025-06-30"), Some(12.5));
        assert_eq!(rate_on(rates, "incident", "2025-07-01"), Some(15.0));
        assert_eq!(rate_on(rates, "standby", "2025-01-01"), None);
        // Before the first rate the oldest one applies.
        assert_eq!(rate_for(rates, "standby", "2025-01-01"), Some(15.0));
        assert_eq!(rate_for(rates, "incident", "2019-01-01"), Some(12.5));
        assert_eq!(rate_for(rates, "fire-watch", "2025-01-01"), None);
    }

    #[test]
    fn pays_a_report_before_the_first_rate_with_the_oldest_rate() {
        let result = compute("2025-12-31T14:37:00+01:00", "2025-12-31T16:10:00+01:00", Entry::default(), &json!({
            "rounding": "started-hour",
            "rates": [{ "kind": "incident", "amount": 15, "validFrom": "2026-01-01" }],
        }));
        assert_eq!((result.hours, result.rate, result.amount), (2.0, Some(15.0), 30.0));
    }

    #[test]
    fn takes_the_date_in_europe_berlin() {
        assert_eq!(local_date("2025-06-30T22:30:00Z"), "2025-07-01");
    }

    #[test]
    fn multiplies_started_hours_with_the_rate_and_adds_allowances() {
        let entry = Entry { allowances: vec!["dirt".into(), "unknown".into()], ..Default::default() };
        let result = compute("2026-10-21T13:05:00+02:00", "2026-10-21T15:50:00+02:00", entry, &settings());
        assert_eq!((result.hours, result.rate, result.allowances, result.amount, result.overridden), (3.0, Some(15.0), 5.0, 50.0, false));
    }

    #[test]
    fn pays_standby_always_with_the_configured_hours() {
        let result = compute("2026-10-21T13:05:00+02:00", "2026-10-21T18:00:00+02:00", Entry { standby: true, ..Default::default() }, &settings());
        assert_eq!((result.hours, result.rate, result.amount), (1.0, Some(15.0), 15.0));
    }

    #[test]
    fn counts_at_least_the_minimum_duration_but_not_for_standby() {
        let mut minimum = settings();
        minimum["rounding"] = json!("exact-minutes");
        minimum["minimumHours"] = json!(2.0);
        let short = compute("2026-10-21T13:00:00+02:00", "2026-10-21T13:20:00+02:00", Entry::default(), &minimum);
        assert_eq!((short.hours, short.amount), (2.0, 30.0));
        assert_eq!(compute("2026-10-21T13:00:00+02:00", "2026-10-21T15:30:00+02:00", Entry::default(), &minimum).hours, 2.5);
        assert_eq!(compute("2026-10-21T13:00:00+02:00", "2026-10-21T13:20:00+02:00", Entry { standby: true, ..Default::default() }, &minimum).hours, 1.0);
    }

    #[test]
    fn pays_nothing_during_working_hours_or_to_guests() {
        let working = compute("2026-10-21T13:00:00+02:00", "2026-10-21T15:00:00+02:00", Entry { during_working_hours: true, ..Default::default() }, &settings());
        let guest = compute("2026-10-21T13:00:00+02:00", "2026-10-21T15:00:00+02:00", Entry { guest: true, ..Default::default() }, &settings());
        assert_eq!(working.amount, 0.0);
        assert_eq!(guest.amount, 0.0);
    }

    #[test]
    fn compensates_working_hours_when_the_statute_says_so() {
        let mut paid = settings();
        paid["compensateDuringWorkingHours"] = json!(true);
        let result = compute("2026-10-21T13:00:00+02:00", "2026-10-21T15:00:00+02:00", Entry { during_working_hours: true, ..Default::default() }, &paid);
        assert!(result.amount > 0.0);
    }

    #[test]
    fn respects_a_manual_override() {
        let entry = Entry { amount_override: Some((90.0, "Pauschale".into())), ..Default::default() };
        let result = compute("2026-10-21T13:00:00+02:00", "2026-10-21T15:00:00+02:00", entry, &settings());
        assert_eq!((result.hours, result.rate, result.amount, result.overridden), (2.0, Some(15.0), 90.0, true));
    }
}
