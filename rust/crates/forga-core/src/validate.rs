//! Request body validation helpers (Nest `ZodPipe` → `400 validation.failed` with `issues`).

use chrono::{NaiveDate, Utc};
use chrono_tz::Europe::Berlin;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::error::{validation_failed, ApiResult, ForgaError};

/// One issue `{ path, code, message }` as the UI expects it.
pub fn issue(path: &str, code: &str, message: &str) -> Value {
    json!({ "path": path, "code": code, "message": message })
}

/// `400 validation.failed` for one field.
pub fn invalid(path: &str, message: &str) -> ForgaError {
    validation_failed(json!([issue(path, "invalid_value", message)]))
}

/// Deserializes a request body; type errors become `validation.failed` instead of an axum rejection.
pub fn parse_body<T: DeserializeOwned>(body: Value) -> ApiResult<T> {
    serde_json::from_value(body).map_err(|err| {
        validation_failed(json!([issue("", "invalid_type", &err.to_string())]))
    })
}

/// `YYYY-MM-DD` (a real calendar day).
pub fn check_date(path: &str, value: &str) -> ApiResult<()> {
    let ok = value.len() == 10 && NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok();
    if ok {
        Ok(())
    } else {
        Err(invalid(path, "Invalid ISO date"))
    }
}

pub fn parse_uuid(path: &str, value: &str) -> ApiResult<Uuid> {
    Uuid::parse_str(value).map_err(|_| invalid(path, "Invalid UUID"))
}

/// Trimmed string with a maximum length (characters).
pub fn text(path: &str, value: &str, max: usize) -> ApiResult<String> {
    let value = value.trim();
    if value.chars().count() > max {
        return Err(invalid(path, &format!("Too big: expected string to have <={max} characters")));
    }
    Ok(value.to_string())
}

/// Today in Europe/Berlin as `YYYY-MM-DD` (Nest `berlinDate()`).
pub fn berlin_today() -> String {
    Utc::now()
        .with_timezone(&Berlin)
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

/// Calendar date of an instant in Europe/Berlin (Nest `berlinDate(instant)`).
pub fn berlin_date(at: chrono::DateTime<Utc>) -> String {
    at.with_timezone(&Berlin)
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

/// Start of a calendar day (`YYYY-MM-DD`) in Europe/Berlin (Nest `berlinDayStart`).
pub fn berlin_day_start(date: &str) -> ApiResult<chrono::DateTime<Utc>> {
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| invalid("date", "Invalid ISO date"))?;
    let start = day
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| invalid("date", "Invalid ISO date"))?;
    let berlin = start
        .and_local_timezone(Berlin)
        .single()
        .ok_or_else(|| invalid("date", "Invalid ISO date"))?;
    Ok(berlin.to_utc())
}

/// Last millisecond of a calendar day in Europe/Berlin (Nest `berlinDayEnd`).
pub fn berlin_day_end(date: &str) -> ApiResult<chrono::DateTime<Utc>> {
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| invalid("expiresOn", "Invalid ISO date"))?;
    let next = day
        .succ_opt()
        .ok_or_else(|| invalid("expiresOn", "Invalid ISO date"))?;
    Ok(berlin_day_start(&next.format("%Y-%m-%d").to_string())? - chrono::Duration::milliseconds(1))
}

/// Nest `addBerlinDays`: wall-clock time in Europe/Berlin `days` later (date part only for token expiry).
pub fn add_berlin_days_date(days: i64) -> String {
    let today = Utc::now().with_timezone(&Berlin).date_naive();
    (today + chrono::Duration::days(days))
        .format("%Y-%m-%d")
        .to_string()
}

/// Barcode / RFID of an item (`ItemCode` / `RfidCode`): trimmed, at most 100 characters, empty → `None`; the RFID chip
/// ID is normalized (`04:a2-1f` → `04A21F`).
pub fn item_code(path: &str, value: &Option<String>, rfid: bool) -> ApiResult<Option<String>> {
    let Some(value) = value else { return Ok(None) };
    let value = text(path, value, 100)?;
    if value.is_empty() {
        return Ok(None);
    }
    if rfid {
        let normalized: String = value
            .chars()
            .filter(|c| !c.is_whitespace() && *c != ':' && *c != '-')
            .collect::<String>()
            .to_uppercase();
        return Ok(if normalized.is_empty() { None } else { Some(normalized) });
    }
    Ok(Some(value))
}

/// Catalog key: `^[a-z0-9][a-z0-9-]*$`.
pub fn check_key(path: &str, value: &str) -> ApiResult<()> {
    let ok = value.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && value.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok {
        Ok(())
    } else {
        Err(invalid(path, "Invalid string: must match pattern /^[a-z0-9][a-z0-9-]*$/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iso(at: chrono::DateTime<Utc>) -> String {
        at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    #[test]
    fn berlin_days_start_and_end_in_german_time_also_across_daylight_saving_changes() {
        assert_eq!(iso(berlin_day_start("2026-07-01").unwrap()), "2026-06-30T22:00:00.000Z");
        assert_eq!(iso(berlin_day_start("2026-01-01").unwrap()), "2025-12-31T23:00:00.000Z");
        assert_eq!(iso(berlin_day_end("2026-12-31").unwrap()), "2026-12-31T22:59:59.999Z");
        // The day before and the day of the change to winter time (2026-10-25): the end of the 24th is 22:00 UTC.
        assert_eq!(iso(berlin_day_end("2026-10-24").unwrap()), "2026-10-24T21:59:59.999Z");
        assert_eq!(iso(berlin_day_end("2026-10-25").unwrap()), "2026-10-25T22:59:59.999Z");
    }
}
