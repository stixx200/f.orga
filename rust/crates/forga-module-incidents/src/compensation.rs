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
    let rate = rate_on(&rates, effective_kind, &local_date(from));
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
