//! Clothing due dates matching Nest `clothing-contracts` `dueDates` / `usagePeriods`.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsagePeriod {
    pub from: String,
    pub to: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DueInput<'a> {
    pub impregnation_months: Option<i32>,
    pub inspection_months: Option<i32>,
    pub purchased_on: Option<&'a str>,
    pub created_on: &'a str,
    pub last_impregnated_on: Option<&'a str>,
    pub last_inspected_on: Option<&'a str>,
    pub usage: &'a [UsagePeriod],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueDates {
    pub impregnation_due_on: Option<String>,
    pub inspection_due_on: Option<String>,
}

/// Adds months to a `YYYY-MM-DD` date, clamped to the end of shorter months.
pub fn add_months(value: &str, months: i32) -> Option<String> {
    let parts: Vec<&str> = value.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let y: i32 = parts[0].parse().ok()?;
    let m: i32 = parts[1].parse().ok()?;
    let d: u32 = parts[2].parse().ok()?;
    let total = y * 12 + (m - 1) + months;
    let ty = total.div_euclid(12);
    let tm = total.rem_euclid(12) + 1;
    let last = days_in_month(ty, tm as u32)?;
    Some(format!("{ty:04}-{tm:02}-{:02}", d.min(last)))
}

fn days_in_month(year: i32, month: u32) -> Option<u32> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
            29
        } else {
            28
        }),
        _ => None,
    }
}

fn julian_day(y: i32, m: u32, d: u32) -> i64 {
    let (y, m) = if m <= 2 { (y - 1, m + 12) } else { (y, m) };
    let a = y / 100;
    let b = 2 - a + a / 4;
    (36525 * (y + 4716) / 100 + 306 * (m as i32 + 1) / 10 + d as i32 + b - 1524) as i64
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

fn days_between(from: &str, to: &str) -> i64 {
    let parse = |s: &str| -> Option<i64> {
        let p: Vec<&str> = s.split('-').collect();
        if p.len() != 3 {
            return None;
        }
        Some(julian_day(p[0].parse().ok()?, p[1].parse().ok()?, p[2].parse().ok()?))
    };
    match (parse(from), parse(to)) {
        (Some(a), Some(b)) => b - a,
        _ => 0,
    }
}

fn add_days(value: &str, count: i64) -> Option<String> {
    let p: Vec<&str> = value.split('-').collect();
    if p.len() != 3 {
        return None;
    }
    let jd = julian_day(p[0].parse().ok()?, p[1].parse().ok()?, p[2].parse().ok()?) + count;
    Some(from_julian_day(jd))
}

pub fn latest(dates: impl IntoIterator<Item = String>) -> Option<String> {
    dates.into_iter().max()
}

/// Nest `dueDates`.
pub fn due_dates(input: DueInput<'_>) -> DueDates {
    let start = input.purchased_on.unwrap_or(input.created_on);
    let current = input.usage.iter().find(|p| p.to.is_none());
    let impregnation_due_on = match (input.impregnation_months, current) {
        (Some(months), Some(cur)) if months > 0 => {
            let since = input.last_impregnated_on;
            let after = |day: &str| -> String {
                match since {
                    Some(s) if day < s => s.to_string(),
                    _ => day.to_string(),
                }
            };
            let used: i64 = input
                .usage
                .iter()
                .filter(|p| {
                    p.to
                        .as_ref()
                        .is_some_and(|to| since.map(|s| to.as_str() > s).unwrap_or(true))
                })
                .map(|p| {
                    let to = p.to.as_deref().unwrap();
                    days_between(&after(&p.from), to).max(0)
                })
                .sum();
            add_months(&after(&cur.from), months).and_then(|d| add_days(&d, -used))
        }
        _ => None,
    };
    let inspection_due_on = input.inspection_months.and_then(|months| {
        if months <= 0 {
            return None;
        }
        add_months(input.last_inspected_on.unwrap_or(start), months)
    });
    DueDates {
        impregnation_due_on,
        inspection_due_on,
    }
}

/// Nest `usagePeriods`. `records` are `(kind, date)`.
pub fn usage_periods(records: &[(String, String)], issued_on: Option<&str>) -> Vec<UsagePeriod> {
    let mut sorted: Vec<&(String, String)> = records.iter().collect();
    sorted.sort_by(|a, b| {
        a.1.cmp(&b.1).then_with(|| match (a.0.as_str(), b.0.as_str()) {
            ("return", "issue") => std::cmp::Ordering::Less,
            ("issue", "return") => std::cmp::Ordering::Greater,
            _ => std::cmp::Ordering::Equal,
        })
    });

    let mut periods: Vec<UsagePeriod> = Vec::new();
    for (kind, date) in sorted {
        let needs_new = periods.last().map(|p| p.to.is_some()).unwrap_or(true);
        if kind == "issue" && needs_new {
            periods.push(UsagePeriod {
                from: date.clone(),
                to: None,
            });
        } else if kind == "return" {
            if let Some(last) = periods.last_mut() {
                if last.to.is_none() {
                    last.to = Some(date.clone());
                }
            }
        }
    }
    if let Some(issued) = issued_on {
        let needs_open = periods.last().map(|p| p.to.is_some()).unwrap_or(true);
        if needs_open {
            let from = match periods.last() {
                Some(last) if last.to.as_deref().is_some_and(|t| t > issued) => {
                    last.to.clone().unwrap()
                }
                _ => issued.to_string(),
            };
            periods.push(UsagePeriod { from, to: None });
        }
    }
    periods
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspection_from_purchase_without_usage() {
        let due = due_dates(DueInput {
            impregnation_months: Some(12),
            inspection_months: Some(12),
            purchased_on: Some("2024-01-15"),
            created_on: "2024-01-01",
            last_impregnated_on: None,
            last_inspected_on: None,
            usage: &[],
        });
        assert_eq!(due.impregnation_due_on, None);
        assert_eq!(due.inspection_due_on.as_deref(), Some("2025-01-15"));
    }

    #[test]
    fn impregnation_while_issued() {
        let usage = [UsagePeriod {
            from: "2026-02-01".into(),
            to: None,
        }];
        let due = due_dates(DueInput {
            impregnation_months: Some(12),
            inspection_months: Some(12),
            purchased_on: Some("2024-01-15"),
            created_on: "2024-01-01",
            last_impregnated_on: None,
            last_inspected_on: None,
            usage: &usage,
        });
        assert_eq!(due.impregnation_due_on.as_deref(), Some("2027-02-01"));
    }

    #[test]
    fn usage_periods_issue_return() {
        let records = vec![
            ("issue".into(), "2025-01-01".into()),
            ("return".into(), "2025-03-01".into()),
        ];
        let periods = usage_periods(&records, None);
        assert_eq!(periods.len(), 1);
        assert_eq!(periods[0].to.as_deref(), Some("2025-03-01"));
    }
}
