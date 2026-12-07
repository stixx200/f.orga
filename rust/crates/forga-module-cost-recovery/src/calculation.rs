//! Notice calculation helpers – mirror of `cost-recovery-contracts` `calculation.ts`.

use serde_json::Value;

/// Statuses in which a notice is open (Nest `OPEN_STATUSES`).
pub const OPEN_STATUSES: &[&str] = &["issued", "handed-over", "objection"];

/// Nest `round2`: `Math.round(value * 100) / 100` (halves round up).
pub fn round2(value: f64) -> f64 {
    ((value * 100.0) + 0.5).floor() / 100.0
}

/// Total of the positions.
pub fn total_of(positions: &Value) -> f64 {
    positions
        .as_array()
        .map(|a| {
            round2(
                a.iter()
                    .filter_map(|p| p.get("amount").and_then(|v| v.as_f64()))
                    .sum(),
            )
        })
        .unwrap_or(0.0)
}

/// A payment counts unless it carries a reversal (object, not `null`).
pub fn is_active_payment(payment: &Value) -> bool {
    payment.get("reversal").map_or(true, Value::is_null)
}

/// Sum of the payments not reversed.
pub fn paid_of(payments: &Value) -> f64 {
    payments
        .as_array()
        .map(|a| {
            round2(
                a.iter()
                    .filter(|p| is_active_payment(p))
                    .filter_map(|p| p.get("amount").and_then(|v| v.as_f64()))
                    .sum(),
            )
        })
        .unwrap_or(0.0)
}

fn is_thousands_grouped(text: &str) -> bool {
    let text = text.strip_prefix('-').unwrap_or(text);
    let mut parts = text.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    if first.is_empty() || first.len() > 3 || !first.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let rest: Vec<&str> = parts.collect();
    !rest.is_empty()
        && rest
            .iter()
            .all(|p| p.len() == 3 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Amount in German or international notation (Nest `parseAmount`); `None` when it is no number.
pub fn parse_amount(text: &str) -> Option<f64> {
    let mut cleaned: String = text
        .chars()
        .filter(|c| *c != '€' && !c.is_whitespace() && *c != '\u{a0}')
        .collect();
    if cleaned.len() >= 3 && cleaned[cleaned.len() - 3..].eq_ignore_ascii_case("EUR") {
        cleaned.truncate(cleaned.len() - 3);
    }
    let body = cleaned.strip_prefix('-').unwrap_or(&cleaned);
    if body.is_empty() && cleaned.is_empty() {
        return None;
    }
    if !body.chars().all(|c| c.is_ascii_digit() || c == '.' || c == ',') {
        return None;
    }
    let comma = cleaned.rfind(',');
    let dot = cleaned.rfind('.');
    let normalized = match (comma, dot) {
        (Some(c), d) if d.map_or(true, |d| c > d) => {
            cleaned.replace('.', "").replacen(',', ".", 1)
        }
        (c, Some(d)) if c.map_or(true, |c| d > c) && is_thousands_grouped(&cleaned) => {
            cleaned.replace('.', "")
        }
        _ => cleaned.replace(',', ""),
    };
    if normalized.matches('.').count() > 1 {
        return None;
    }
    let value = if normalized.is_empty() {
        0.0
    } else {
        normalized.parse::<f64>().ok()?
    };
    value.is_finite().then(|| round2(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_amounts() {
        assert_eq!(parse_amount("1.234,50"), Some(1234.5));
        assert_eq!(parse_amount("1234,5"), Some(1234.5));
        assert_eq!(parse_amount("1.000"), Some(1000.0));
        assert_eq!(parse_amount("1234.50"), Some(1234.5));
        assert_eq!(parse_amount("1,234.50"), Some(1234.5));
        assert_eq!(parse_amount("12,50 €"), Some(12.5));
        assert_eq!(parse_amount("12.50 EUR"), Some(12.5));
        assert_eq!(parse_amount("abc"), None);
        assert_eq!(parse_amount("1.2.3"), None);
    }

    #[test]
    fn paid_ignores_reversed() {
        let payments = json!([
            { "amount": 10.0, "reversal": null },
            { "amount": 5.0, "reversal": { "date": "2026-01-01", "reason": "x", "by": "y" } }
        ]);
        assert_eq!(paid_of(&payments), 10.0);
    }
}
