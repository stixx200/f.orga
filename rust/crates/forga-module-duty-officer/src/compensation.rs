//! Duty compensation matching Nest `duty-officer-contracts` `dutyCompensation`.

use chrono::{DateTime, Timelike, Utc};
use chrono_tz::Europe::Berlin;

#[derive(Debug, Clone)]
pub struct DutyKind {
    pub key: String,
    pub unit: String,
    pub rates: Vec<(String, f64)>, // (valid_from, amount_per_day)
}

fn local_date(iso: &str) -> Option<String> {
    let dt = DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|d| d.with_timezone(&Utc))
        .or_else(|| {
            // Nest also passes ISO from Date.toISOString()
            DateTime::parse_from_rfc3339(&iso.replace(' ', "T")).ok().map(|d| d.with_timezone(&Utc))
        })?;
    let berlin = dt.with_timezone(&Berlin);
    Some(berlin.date_naive().format("%Y-%m-%d").to_string())
}

fn parse_instant(iso: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

fn at_midnight(iso: &str) -> bool {
    let Some(dt) = parse_instant(iso) else {
        return false;
    };
    let berlin = dt.with_timezone(&Berlin);
    berlin.time().hour() == 0 && berlin.time().minute() == 0 && berlin.time().second() == 0
}

pub fn midnight_days(from: &str, to: &str) -> i64 {
    let (Some(a), Some(b)) = (parse_instant(from), parse_instant(to)) else {
        return 0;
    };
    if b <= a {
        return 0;
    }
    let (Some(first), Some(last)) = (local_date(from), local_date(to)) else {
        return 0;
    };
    let first_ms = chrono::NaiveDate::parse_from_str(&first, "%Y-%m-%d")
        .ok()
        .map(|d| d.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp_millis());
    let last_ms = chrono::NaiveDate::parse_from_str(&last, "%Y-%m-%d")
        .ok()
        .map(|d| d.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp_millis());
    let (Some(f), Some(l)) = (first_ms, last_ms) else {
        return 0;
    };
    let dates = (l - f) / 86_400_000 + 1;
    (dates - if at_midnight(from) { 0 } else { 1 } - if at_midnight(to) { 1 } else { 0 }).max(0)
}

pub fn full_days(from: &str, to: &str) -> i64 {
    let (Some(a), Some(b)) = (parse_instant(from), parse_instant(to)) else {
        return 0;
    };
    ((b.timestamp_millis() - a.timestamp_millis()) / 86_400_000).max(0)
}

pub fn started_days(from: &str, to: &str) -> i64 {
    let (Some(a), Some(b)) = (parse_instant(from), parse_instant(to)) else {
        return 0;
    };
    let ms = b.timestamp_millis() - a.timestamp_millis();
    if ms <= 0 {
        return 0;
    }
    ((ms as f64) / 86_400_000.0).ceil() as i64
}

#[derive(Debug, Clone, PartialEq)]
pub struct Compensation {
    pub days: i64,
    pub rate: Option<f64>,
    pub amount: f64,
}

pub fn duty_compensation(from: &str, to: &str, kind_key: &str, kinds: &[DutyKind]) -> Compensation {
    let kind = kinds.iter().find(|k| k.key == kind_key);
    let unit = kind.map(|k| k.unit.as_str()).unwrap_or("full-day");
    let days = match unit {
        "started-day" => started_days(from, to),
        "midnight" => midnight_days(from, to),
        _ => full_days(from, to),
    };
    let date = local_date(from).unwrap_or_default();
    let rates = kind.map(|k| k.rates.as_slice()).unwrap_or(&[]);
    let mut applicable: Vec<&(String, f64)> = rates.iter().filter(|(v, _)| v.as_str() <= date.as_str()).collect();
    applicable.sort_by(|a, b| b.0.cmp(&a.0));
    let rate = applicable.first().map(|(_, a)| *a);
    let amount = ((days as f64) * rate.unwrap_or(0.0) * 100.0).round() / 100.0;
    Compensation { days, rate, amount }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(unit: &str) -> Vec<DutyKind> {
        vec![DutyKind {
            key: "duty-officer".into(),
            unit: unit.into(),
            rates: vec![("2026-01-01".into(), 10.0)],
        }]
    }

    #[test]
    fn full_day_week() {
        let c = duty_compensation(
            "2026-11-02T00:00:00+01:00",
            "2026-11-09T00:00:00+01:00",
            "duty-officer",
            &kinds("full-day"),
        );
        assert_eq!(c, Compensation { days: 7, rate: Some(10.0), amount: 70.0 });
    }

    #[test]
    fn short_shift_zero() {
        let c = duty_compensation(
            "2026-11-02T08:00:00+01:00",
            "2026-11-03T07:00:00+01:00",
            "duty-officer",
            &kinds("full-day"),
        );
        assert_eq!(c.days, 0);
        assert_eq!(c.amount, 0.0);
    }

    #[test]
    fn unknown_kind_null_rate() {
        let c = duty_compensation(
            "2026-11-02T00:00:00+01:00",
            "2026-11-04T00:00:00+01:00",
            "unknown",
            &kinds("full-day"),
        );
        assert_eq!(c, Compensation { days: 2, rate: None, amount: 0.0 });
    }

    #[test]
    fn started_day() {
        let c = duty_compensation(
            "2026-11-02T08:00:00+01:00",
            "2026-11-03T09:00:00+01:00",
            "duty-officer",
            &kinds("started-day"),
        );
        assert_eq!(c, Compensation { days: 2, rate: Some(10.0), amount: 20.0 });
    }

    #[test]
    fn midnight_unit() {
        let c = duty_compensation(
            "2026-11-02T18:00:00+01:00",
            "2026-11-04T07:00:00+01:00",
            "duty-officer",
            &kinds("midnight"),
        );
        assert_eq!(c, Compensation { days: 2, rate: Some(10.0), amount: 20.0 });
    }
}
