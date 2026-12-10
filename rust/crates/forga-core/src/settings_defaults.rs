//! Nest `SettingsService.get` / `PUT` Zod schemas:
//!
//! - **GET (`apply`)**: defaults merged into the stored JSON (or into `{}` when the row is missing). Invalid
//!   top-level fields fall back to their default; sections with a required field that stays empty
//!   (e.g. `brigade.name`) yield `null`.
//! - **PUT (`parse`)**: Nest `ZodPipe` — missing fields get defaults, present-but-invalid values yield
//!   `validation.failed` with `issues` (no silent fallback). Output is the normalized object Nest would store.
//!
//! Unknown sections are rejected like Nest `settings.unknownSection`.
//!
//! Intentional divergence: `security.mfaEnabled` defaults to **false** (Nest Zod default is `true`).

use serde_json::{json, Map, Value};
use crate::export_profiles::{self, data, template, verbatim, SourceDef};

const COST_REMINDER_TEXT: &str = "Mit dem Kostenbescheid {number} vom {issuedOn} wurden Kosten von {total} festgesetzt, fällig am {dueOn}. Bis heute ist ein Betrag von {open} offen. Bitte überweisen Sie den offenen Betrag bis zum {newDueOn}. Sollten Sie inzwischen gezahlt haben, betrachten Sie dieses Schreiben bitte als gegenstandslos.";
const DEFAULT_AUTHORITY: &str = "Der Landesbeauftragte für den Datenschutz und die Informationsfreiheit Baden-Württemberg";
const HONOR_TEXT: &str = "wird in Anerkennung der Verdienste um das Feuerwehrwesen ausgezeichnet mit\n{honor}";
const CERT_TEXT: &str = "wird mit Wirkung vom {date} zum/zur {rank} befördert.";
const COST_REASONING: &str =
    "Die Feuerwehr wurde am {date} zu einem Einsatz in {location} gerufen. Der Einsatz ist nach {basis} kostenersatzpflichtig.";

const TEXT_KEYS: &[&str] = &[
    "noticeIntro",
    "noticeProcessing",
    "rights",
    "automatedDecisions",
    "thirdCountry",
    "firstLogin",
    "accessReportIntro",
    "replyAccess",
    "replyRectification",
    "replyErasure",
    "replyRestriction",
    "replyObjection",
    "replyConsentWithdrawal",
    "replyRejection",
    "replyExtension",
];

/// Nest-registered settings sections (core + module `settings` maps). `backup.general` is access-only / dedicated.
pub fn is_known_section(section: &str) -> bool {
    matches!(
        section,
        "brigade"
            | "smtp"
            | "reminders"
            | "retention"
            | "oidc"
            | "directory"
            | "security"
            | "masterdata.membership"
            | "masterdata.certificates"
            | "masterdata.driverLicense"
            | "masterdata.personFields"
            | "incidents.general"
            | "training.general"
            | "equipment.settings"
            | "clothing.settings"
            | "duty-officer.general"
            | "compensation.general"
            | "promotions.general"
            | "cost-recovery.general"
            | "respiratory-protection.rule"
            | "info-terminal.general"
            | "mp-feuer.remembered"
            | "privacy.contacts"
            | "privacy.texts"
            | "privacy.selfServiceAccess"
            | "privacy.activities"
            | "privacy.consents"
    )
}

/// Nest `ZodPipe` on PUT: validate + defaults. `Err` = `validation.failed` issues (Zod-shaped).
pub fn parse(section: &str, body: &Value) -> Result<Value, Vec<Value>> {
    if !body.is_object() {
        return Err(vec![issue(
            "",
            "invalid_type",
            &format!("Expected object, received {}", json_type_name(body)),
        )]);
    }
    let mut issues = Vec::new();
    validate_write(section, body, &mut issues);
    if !issues.is_empty() {
        return Err(issues);
    }
    let Some(mut value) = apply(section, Some(body)) else {
        return Err(vec![issue(
            "name",
            "too_small",
            "String must contain at least 1 character(s)",
        )]);
    };
    // Optional write-only secrets stay in the Zod output when the client sends them.
    if let Some(obj) = value.as_object_mut() {
        for field in secret_fields_of(section) {
            if let Some(v) = body.get(field) {
                obj.insert(field.to_string(), v.clone());
            }
        }
    }
    // GET `apply` clamps info-terminal; PUT must fail the Nest `.refine` instead.
    if section == "info-terminal.general" {
        let open = body
            .get("openEndHours")
            .and_then(Value::as_i64)
            .unwrap_or(6);
        let max = body
            .get("maxAlarmAgeHours")
            .and_then(Value::as_i64)
            .unwrap_or(6);
        if max > open {
            return Err(vec![issue(
                "maxAlarmAgeHours",
                "custom",
                "At most openEndHours",
            )]);
        }
    }
    Ok(value)
}

fn secret_fields_of(section: &str) -> &'static [&'static str] {
    match section {
        "smtp" => &["password"],
        "oidc" => &["clientSecret"],
        "directory" => &["bindPassword"],
        _ => &[],
    }
}

fn issue(path: &str, code: &str, message: &str) -> Value {
    json!({ "path": path, "code": code, "message": message })
}

fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn validate_write(section: &str, raw: &Value, issues: &mut Vec<Value>) {
    match section {
        "brigade" => validate_brigade(raw, issues),
        "smtp" => validate_smtp(raw, issues),
        "reminders" => {
            expect_bool(raw, "enabled", issues);
            expect_i64(raw, "weekday", 1, 7, issues);
            expect_i64(raw, "hour", 0, 23, issues);
        }
        "retention" => validate_retention(raw, issues),
        "oidc" => validate_oidc(raw, issues),
        "directory" => validate_directory(raw, issues),
        "security" => validate_security(raw, issues),
        "masterdata.membership" => validate_membership(raw, issues),
        "masterdata.certificates" => {
            expect_string(raw, "honorText", issues);
            expect_string(raw, "place", issues);
            expect_string(raw, "signer", issues);
        }
        "masterdata.driverLicense" => validate_driver_license(raw, issues),
        "masterdata.personFields" => expect_string_array(raw, "disabled", issues),
        "incidents.general" => validate_incidents(raw, issues),
        "training.general" => validate_training(raw, issues),
        "equipment.settings" => validate_equipment(raw, issues),
        "clothing.settings" => expect_i64(raw, "laundryReminderDays", 0, 365, issues),
        "duty-officer.general" => {
            expect_bool(raw, "reportRequired", issues);
            each_array_object(raw, "dutyKinds", issues, validate_duty_kind);
        }
        "compensation.general" => validate_compensation(raw, issues),
        "promotions.general" => validate_promotions(raw, issues),
        "cost-recovery.general" => validate_cost_recovery(raw, issues),
        "respiratory-protection.rule" => validate_fitness_rule(raw, issues),
        "info-terminal.general" => validate_info_terminal(raw, issues),
        "mp-feuer.remembered" => {
            expect_object(raw, "archives", issues);
            expect_object(raw, "datasets", issues);
        }
        "privacy.contacts" => validate_privacy_contacts(raw, issues),
        "privacy.texts" => expect_object_root_ok(raw, issues),
        "privacy.selfServiceAccess" => {
            expect_enum(raw, "mode", &["request", "instant"], issues);
            expect_string(raw, "contact", issues);
        }
        "privacy.activities" => {
            validate_activity_records(raw, issues);
            match raw.get("general") {
                None => {}
                Some(Value::Array(items)) => {
                    if items.len() > 50 {
                        issues.push(issue(
                            "general",
                            "too_big",
                            "Array must contain at most 50 element(s)",
                        ));
                    }
                    for (i, item) in items.iter().enumerate() {
                        let path = format!("general.{i}");
                        let Some(obj) = item.as_object() else {
                            issues.push(issue(
                                &path,
                                "invalid_type",
                                &format!("Expected object, received {}", json_type_name(item)),
                            ));
                            continue;
                        };
                        validate_register_recipient(obj, &path, issues);
                    }
                }
                Some(v) => issues.push(issue(
                    "general",
                    "invalid_type",
                    &format!("Expected array, received {}", json_type_name(v)),
                )),
            }
        }
        "privacy.consents" => match raw.get("consents") {
            None => {}
            Some(Value::Array(items)) => {
                if items.len() > 50 {
                    issues.push(issue(
                        "consents",
                        "too_big",
                        "Array must contain at most 50 element(s)",
                    ));
                }
                for (i, item) in items.iter().enumerate() {
                    let path = format!("consents.{i}");
                    let Some(obj) = item.as_object() else {
                        issues.push(issue(
                            &path,
                            "invalid_type",
                            &format!("Expected object, received {}", json_type_name(item)),
                        ));
                        continue;
                    };
                    validate_consent_definition(obj, &path, issues);
                }
            }
            Some(v) => issues.push(issue(
                "consents",
                "invalid_type",
                &format!("Expected array, received {}", json_type_name(v)),
            )),
        },
        _ => {}
    }
}

fn expect_object_root_ok(raw: &Value, issues: &mut Vec<Value>) {
    if !raw.is_object() {
        issues.push(issue(
            "",
            "invalid_type",
            &format!("Expected object, received {}", json_type_name(raw)),
        ));
    }
}

fn expect_bool(raw: &Value, key: &str, issues: &mut Vec<Value>) {
    match raw.get(key) {
        None => {}
        Some(Value::Bool(_)) => {}
        Some(v) => issues.push(issue(
            key,
            "invalid_type",
            &format!("Expected boolean, received {}", json_type_name(v)),
        )),
    }
}

fn expect_string(raw: &Value, key: &str, issues: &mut Vec<Value>) {
    match raw.get(key) {
        None => {}
        Some(Value::String(_)) => {}
        Some(v) => issues.push(issue(
            key,
            "invalid_type",
            &format!("Expected string, received {}", json_type_name(v)),
        )),
    }
}

fn expect_i64(raw: &Value, key: &str, min: i64, max: i64, issues: &mut Vec<Value>) {
    match raw.get(key) {
        None => {}
        Some(v) => match v.as_i64() {
            Some(n) if n < min => issues.push(issue(
                key,
                "too_small",
                &format!("Number must be greater than or equal to {min}"),
            )),
            Some(n) if n > max => issues.push(issue(
                key,
                "too_big",
                &format!("Number must be less than or equal to {max}"),
            )),
            Some(_) => {}
            None => issues.push(issue(
                key,
                "invalid_type",
                &format!("Expected number, received {}", json_type_name(v)),
            )),
        },
    }
}

fn expect_f64(raw: &Value, key: &str, min: f64, max: f64, issues: &mut Vec<Value>) {
    match raw.get(key) {
        None => {}
        Some(v) => match v.as_f64().filter(|n| n.is_finite()) {
            Some(n) if n < min => issues.push(issue(
                key,
                "too_small",
                &format!("Number must be greater than or equal to {min}"),
            )),
            Some(n) if n > max => issues.push(issue(
                key,
                "too_big",
                &format!("Number must be less than or equal to {max}"),
            )),
            Some(_) => {}
            None => issues.push(issue(
                key,
                "invalid_type",
                &format!("Expected number, received {}", json_type_name(v)),
            )),
        },
    }
}

fn expect_null_or_f64(raw: &Value, key: &str, min: f64, max: f64, issues: &mut Vec<Value>) {
    match raw.get(key) {
        None | Some(Value::Null) => {}
        Some(_) => expect_f64(raw, key, min, max, issues),
    }
}

fn expect_null_or_i64(raw: &Value, key: &str, min: i64, max: i64, issues: &mut Vec<Value>) {
    match raw.get(key) {
        None | Some(Value::Null) => {}
        Some(_) => expect_i64(raw, key, min, max, issues),
    }
}

fn expect_enum(raw: &Value, key: &str, allowed: &[&str], issues: &mut Vec<Value>) {
    match raw.get(key) {
        None => {}
        Some(Value::String(s)) if allowed.contains(&s.as_str()) => {}
        Some(Value::String(s)) => issues.push(issue(
            key,
            "invalid_enum_value",
            &format!("Invalid enum value. Expected {}, received '{s}'", allowed.join(" | ")),
        )),
        Some(v) => issues.push(issue(
            key,
            "invalid_type",
            &format!("Expected string, received {}", json_type_name(v)),
        )),
    }
}

fn expect_object(raw: &Value, key: &str, issues: &mut Vec<Value>) {
    match raw.get(key) {
        None => {}
        Some(Value::Object(_)) => {}
        Some(v) => issues.push(issue(
            key,
            "invalid_type",
            &format!("Expected object, received {}", json_type_name(v)),
        )),
    }
}

fn expect_string_array(raw: &Value, key: &str, issues: &mut Vec<Value>) {
    expect_string_array_min(raw, key, 0, issues);
}

fn expect_string_array_min(raw: &Value, key: &str, min_len: usize, issues: &mut Vec<Value>) {
    match raw.get(key) {
        None => {}
        Some(Value::Array(items)) => {
            for (i, item) in items.iter().enumerate() {
                match item.as_str().map(str::trim) {
                    Some(s) if s.chars().count() >= min_len => {}
                    Some(_) if min_len > 0 => issues.push(issue(
                        &format!("{key}.{i}"),
                        "too_small",
                        &format!("String must contain at least {min_len} character(s)"),
                    )),
                    Some(_) => {}
                    None => issues.push(issue(
                        &format!("{key}.{i}"),
                        "invalid_type",
                        &format!("Expected string, received {}", json_type_name(item)),
                    )),
                }
            }
        }
        Some(v) => issues.push(issue(
            key,
            "invalid_type",
            &format!("Expected array, received {}", json_type_name(v)),
        )),
    }
}

fn expect_enum_array(raw: &Value, key: &str, allowed: &[&str], issues: &mut Vec<Value>) {
    match raw.get(key) {
        None => {}
        Some(Value::Array(items)) => {
            for (i, item) in items.iter().enumerate() {
                match item.as_str() {
                    Some(s) if allowed.contains(&s) => {}
                    Some(s) => issues.push(issue(
                        &format!("{key}.{i}"),
                        "invalid_enum_value",
                        &format!(
                            "Invalid enum value. Expected {}, received '{s}'",
                            allowed.join(" | ")
                        ),
                    )),
                    None => issues.push(issue(
                        &format!("{key}.{i}"),
                        "invalid_type",
                        &format!("Expected string, received {}", json_type_name(item)),
                    )),
                }
            }
        }
        Some(v) => issues.push(issue(
            key,
            "invalid_type",
            &format!("Expected array, received {}", json_type_name(v)),
        )),
    }
}

fn is_iso_date(value: &str) -> bool {
    value.len() == 10 && chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
}

fn is_slug_key(value: &str) -> bool {
    let mut chars = value.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => chars
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
        _ => false,
    }
}

fn is_consent_key(value: &str) -> bool {
    let bytes = value.as_bytes();
    if !(2..=60).contains(&bytes.len()) {
        return false;
    }
    let Some(first) = bytes.first() else {
        return false;
    };
    if !(b'a'..=b'z').contains(first) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

fn is_uuid_str(value: &str) -> bool {
    uuid::Uuid::parse_str(value).is_ok()
}

fn expect_obj_field_string(obj: &Map<String, Value>, path: &str, key: &str, issues: &mut Vec<Value>) {
    match obj.get(key) {
        None => issues.push(issue(&format!("{path}.{key}"), "invalid_type", "Required")),
        Some(Value::String(_)) => {}
        Some(v) => issues.push(issue(
            &format!("{path}.{key}"),
            "invalid_type",
            &format!("Expected string, received {}", json_type_name(v)),
        )),
    }
}

fn expect_obj_field_string_min1(
    obj: &Map<String, Value>,
    path: &str,
    key: &str,
    issues: &mut Vec<Value>,
) {
    match obj.get(key).and_then(Value::as_str) {
        None if obj.get(key).is_some() => issues.push(issue(
            &format!("{path}.{key}"),
            "invalid_type",
            &format!(
                "Expected string, received {}",
                json_type_name(obj.get(key).unwrap())
            ),
        )),
        None => issues.push(issue(&format!("{path}.{key}"), "invalid_type", "Required")),
        Some(s) if s.is_empty() => issues.push(issue(
            &format!("{path}.{key}"),
            "too_small",
            "String must contain at least 1 character(s)",
        )),
        Some(_) => {}
    }
}

fn expect_obj_field_money_min0(
    obj: &Map<String, Value>,
    path: &str,
    key: &str,
    issues: &mut Vec<Value>,
) {
    match obj.get(key) {
        None => issues.push(issue(&format!("{path}.{key}"), "invalid_type", "Required")),
        Some(v) => match v.as_f64().filter(|n| n.is_finite()) {
            Some(n) if n < 0.0 => issues.push(issue(
                &format!("{path}.{key}"),
                "too_small",
                "Number must be greater than or equal to 0",
            )),
            Some(_) => {}
            None => issues.push(issue(
                &format!("{path}.{key}"),
                "invalid_type",
                &format!("Expected number, received {}", json_type_name(v)),
            )),
        },
    }
}

fn expect_obj_field_iso_date(
    obj: &Map<String, Value>,
    path: &str,
    key: &str,
    issues: &mut Vec<Value>,
) {
    match obj.get(key) {
        None => issues.push(issue(&format!("{path}.{key}"), "invalid_type", "Required")),
        Some(Value::String(s)) if is_iso_date(s) => {}
        Some(Value::String(_)) => issues.push(issue(
            &format!("{path}.{key}"),
            "invalid_string",
            "Invalid ISO date",
        )),
        Some(v) => issues.push(issue(
            &format!("{path}.{key}"),
            "invalid_type",
            &format!("Expected string, received {}", json_type_name(v)),
        )),
    }
}

fn expect_obj_field_enum(
    obj: &Map<String, Value>,
    path: &str,
    key: &str,
    allowed: &[&str],
    required: bool,
    issues: &mut Vec<Value>,
) {
    match obj.get(key) {
        None if required => issues.push(issue(&format!("{path}.{key}"), "invalid_type", "Required")),
        None => {}
        Some(Value::String(s)) if allowed.contains(&s.as_str()) => {}
        Some(Value::String(s)) => issues.push(issue(
            &format!("{path}.{key}"),
            "invalid_enum_value",
            &format!(
                "Invalid enum value. Expected {}, received '{s}'",
                allowed.join(" | ")
            ),
        )),
        Some(v) => issues.push(issue(
            &format!("{path}.{key}"),
            "invalid_type",
            &format!("Expected string, received {}", json_type_name(v)),
        )),
    }
}

fn expect_obj_field_bool(
    obj: &Map<String, Value>,
    path: &str,
    key: &str,
    required: bool,
    issues: &mut Vec<Value>,
) {
    match obj.get(key) {
        None if required => issues.push(issue(&format!("{path}.{key}"), "invalid_type", "Required")),
        None | Some(Value::Bool(_)) => {}
        Some(v) => issues.push(issue(
            &format!("{path}.{key}"),
            "invalid_type",
            &format!("Expected boolean, received {}", json_type_name(v)),
        )),
    }
}

fn expect_obj_field_slug_key(
    obj: &Map<String, Value>,
    path: &str,
    key: &str,
    issues: &mut Vec<Value>,
) {
    match obj.get(key) {
        None => issues.push(issue(&format!("{path}.{key}"), "invalid_type", "Required")),
        Some(Value::String(s)) if is_slug_key(s) => {}
        Some(Value::String(_)) => issues.push(issue(
            &format!("{path}.{key}"),
            "invalid_string",
            "Invalid",
        )),
        Some(v) => issues.push(issue(
            &format!("{path}.{key}"),
            "invalid_type",
            &format!("Expected string, received {}", json_type_name(v)),
        )),
    }
}

fn expect_localized_text(item: &Value, path: &str, issues: &mut Vec<Value>) {
    let Some(obj) = item.as_object() else {
        issues.push(issue(
            path,
            "invalid_type",
            &format!("Expected object, received {}", json_type_name(item)),
        ));
        return;
    };
    for lang in ["de", "en"] {
        match obj.get(lang) {
            Some(Value::String(s)) if !s.is_empty() => {}
            Some(Value::String(_)) => issues.push(issue(
                &format!("{path}.{lang}"),
                "too_small",
                "String must contain at least 1 character(s)",
            )),
            Some(v) => issues.push(issue(
                &format!("{path}.{lang}"),
                "invalid_type",
                &format!("Expected string, received {}", json_type_name(v)),
            )),
            None => issues.push(issue(
                &format!("{path}.{lang}"),
                "invalid_type",
                "Required",
            )),
        }
    }
}

fn expect_localized_bounded(
    item: &Value,
    path: &str,
    min: usize,
    max: usize,
    issues: &mut Vec<Value>,
) {
    let Some(obj) = item.as_object() else {
        issues.push(issue(
            path,
            "invalid_type",
            &format!("Expected object, received {}", json_type_name(item)),
        ));
        return;
    };
    for lang in ["de", "en"] {
        match obj.get(lang).and_then(Value::as_str).map(str::trim) {
            Some(s) if (min..=max).contains(&s.chars().count()) => {}
            Some(s) if s.chars().count() < min => issues.push(issue(
                &format!("{path}.{lang}"),
                "too_small",
                &format!("String must contain at least {min} character(s)"),
            )),
            Some(_) => issues.push(issue(
                &format!("{path}.{lang}"),
                "too_big",
                &format!("String must contain at most {max} character(s)"),
            )),
            None if obj.get(lang).is_some() => issues.push(issue(
                &format!("{path}.{lang}"),
                "invalid_type",
                &format!(
                    "Expected string, received {}",
                    json_type_name(obj.get(lang).unwrap())
                ),
            )),
            None => issues.push(issue(
                &format!("{path}.{lang}"),
                "invalid_type",
                "Required",
            )),
        }
    }
}

fn each_array_object(
    raw: &Value,
    key: &str,
    issues: &mut Vec<Value>,
    mut validate_item: impl FnMut(&Map<String, Value>, &str, &mut Vec<Value>),
) {
    match raw.get(key) {
        None => {}
        Some(Value::Array(items)) => {
            for (i, item) in items.iter().enumerate() {
                let path = format!("{key}.{i}");
                let Some(obj) = item.as_object() else {
                    issues.push(issue(
                        &path,
                        "invalid_type",
                        &format!("Expected object, received {}", json_type_name(item)),
                    ));
                    continue;
                };
                validate_item(obj, &path, issues);
            }
        }
        Some(v) => issues.push(issue(
            key,
            "invalid_type",
            &format!("Expected array, received {}", json_type_name(v)),
        )),
    }
}

fn validate_rate_like(
    obj: &Map<String, Value>,
    path: &str,
    kind_key: &str,
    kinds: &[&str],
    amount_key: &str,
    issues: &mut Vec<Value>,
) {
    expect_obj_field_enum(obj, path, kind_key, kinds, true, issues);
    expect_obj_field_money_min0(obj, path, amount_key, issues);
    expect_obj_field_iso_date(obj, path, "validFrom", issues);
}

fn validate_compensation_rate(obj: &Map<String, Value>, path: &str, issues: &mut Vec<Value>) {
    validate_rate_like(
        obj,
        path,
        "kind",
        &["incident", "standby", "fire-watch"],
        "amount",
        issues,
    );
}

fn validate_allowance(obj: &Map<String, Value>, path: &str, issues: &mut Vec<Value>) {
    expect_obj_field_slug_key(obj, path, "key", issues);
    match obj.get("name") {
        None => issues.push(issue(&format!("{path}.name"), "invalid_type", "Required")),
        Some(name) => expect_localized_text(name, &format!("{path}.name"), issues),
    }
    expect_obj_field_money_min0(obj, path, "amount", issues);
}

fn validate_duty_kind(obj: &Map<String, Value>, path: &str, issues: &mut Vec<Value>) {
    expect_obj_field_slug_key(obj, path, "key", issues);
    match obj.get("name") {
        None => issues.push(issue(&format!("{path}.name"), "invalid_type", "Required")),
        Some(name) => expect_localized_text(name, &format!("{path}.name"), issues),
    }
    expect_obj_field_enum(
        obj,
        path,
        "unit",
        &["full-day", "started-day", "midnight"],
        false,
        issues,
    );
    match obj.get("rates") {
        None => {}
        Some(Value::Array(rates)) => {
            for (i, rate) in rates.iter().enumerate() {
                let rpath = format!("{path}.rates.{i}");
                let Some(rate_obj) = rate.as_object() else {
                    issues.push(issue(
                        &rpath,
                        "invalid_type",
                        &format!("Expected object, received {}", json_type_name(rate)),
                    ));
                    continue;
                };
                expect_obj_field_money_min0(rate_obj, &rpath, "amountPerDay", issues);
                expect_obj_field_iso_date(rate_obj, &rpath, "validFrom", issues);
            }
        }
        Some(v) => issues.push(issue(
            &format!("{path}.rates"),
            "invalid_type",
            &format!("Expected array, received {}", json_type_name(v)),
        )),
    }
}

fn validate_training_rate(obj: &Map<String, Value>, path: &str, issues: &mut Vec<Value>) {
    validate_rate_like(
        obj,
        path,
        "kind",
        &["training", "special-service", "fire-watch"],
        "amount",
        issues,
    );
}

fn validate_household_rate(obj: &Map<String, Value>, path: &str, issues: &mut Vec<Value>) {
    expect_obj_field_iso_date(obj, path, "validFrom", issues);
    expect_obj_field_money_min0(obj, path, "amount", issues);
}

fn validate_course_allowance(obj: &Map<String, Value>, path: &str, issues: &mut Vec<Value>) {
    expect_obj_field_string_min1(obj, path, "course", issues);
    expect_obj_field_iso_date(obj, path, "validFrom", issues);
    expect_obj_field_money_min0(obj, path, "amount", issues);
}

fn validate_function_allowance(obj: &Map<String, Value>, path: &str, issues: &mut Vec<Value>) {
    expect_obj_field_slug_key(obj, path, "key", issues);
    match obj.get("name") {
        None => issues.push(issue(&format!("{path}.name"), "invalid_type", "Required")),
        Some(name) => expect_localized_text(name, &format!("{path}.name"), issues),
    }
    expect_obj_field_money_min0(obj, path, "amount", issues);
    match obj.get("maxHolders") {
        None | Some(Value::Null) => {}
        Some(v) => match v.as_i64() {
            Some(n) if n < 1 => issues.push(issue(
                &format!("{path}.maxHolders"),
                "too_small",
                "Number must be greater than or equal to 1",
            )),
            Some(_) => {}
            None => issues.push(issue(
                &format!("{path}.maxHolders"),
                "invalid_type",
                &format!("Expected number, received {}", json_type_name(v)),
            )),
        },
    }
    match obj.get("office") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if !s.is_empty() => {}
        Some(Value::String(_)) => issues.push(issue(
            &format!("{path}.office"),
            "too_small",
            "String must contain at least 1 character(s)",
        )),
        Some(v) => issues.push(issue(
            &format!("{path}.office"),
            "invalid_type",
            &format!("Expected string, received {}", json_type_name(v)),
        )),
    }
    match obj.get("departmentIds") {
        None => {}
        Some(Value::Array(ids)) => {
            for (i, id) in ids.iter().enumerate() {
                match id.as_str() {
                    Some(s) if is_uuid_str(s) => {}
                    Some(_) => issues.push(issue(
                        &format!("{path}.departmentIds.{i}"),
                        "invalid_string",
                        "Invalid uuid",
                    )),
                    None => issues.push(issue(
                        &format!("{path}.departmentIds.{i}"),
                        "invalid_type",
                        &format!("Expected string, received {}", json_type_name(id)),
                    )),
                }
            }
        }
        Some(v) => issues.push(issue(
            &format!("{path}.departmentIds"),
            "invalid_type",
            &format!("Expected array, received {}", json_type_name(v)),
        )),
    }
}

fn validate_offense(obj: &Map<String, Value>, path: &str, issues: &mut Vec<Value>) {
    expect_obj_field_slug_key(obj, path, "key", issues);
    match obj.get("name") {
        None => issues.push(issue(&format!("{path}.name"), "invalid_type", "Required")),
        Some(name) => expect_localized_text(name, &format!("{path}.name"), issues),
    }
    expect_obj_field_string(obj, path, "legalBasis", issues);
}

fn validate_vehicle_rate(obj: &Map<String, Value>, path: &str, issues: &mut Vec<Value>) {
    expect_obj_field_string_min1(obj, path, "category", issues);
    expect_obj_field_iso_date(obj, path, "validFrom", issues);
    expect_obj_field_money_min0(obj, path, "amount", issues);
}

fn validate_personnel_rate(obj: &Map<String, Value>, path: &str, issues: &mut Vec<Value>) {
    validate_rate_like(
        obj,
        path,
        "kind",
        &[
            "volunteer",
            "fire-watch",
            "career",
            "career-intermediate",
            "career-elevated",
            "career-higher",
        ],
        "amount",
        issues,
    );
}

fn validate_material(obj: &Map<String, Value>, path: &str, issues: &mut Vec<Value>) {
    expect_obj_field_string_min1(obj, path, "key", issues);
    expect_obj_field_string_min1(obj, path, "name", issues);
    match obj.get("unit") {
        None => {}
        Some(Value::String(_)) => {}
        Some(v) => issues.push(issue(
            &format!("{path}.unit"),
            "invalid_type",
            &format!("Expected string, received {}", json_type_name(v)),
        )),
    }
    expect_obj_field_money_min0(obj, path, "price", issues);
}

fn validate_flat_rate(obj: &Map<String, Value>, path: &str, issues: &mut Vec<Value>) {
    expect_obj_field_string_min1(obj, path, "key", issues);
    expect_obj_field_string_min1(obj, path, "name", issues);
    expect_obj_field_money_min0(obj, path, "amount", issues);
    match obj.get("basis") {
        None => {}
        Some(Value::String(_)) => {}
        Some(v) => issues.push(issue(
            &format!("{path}.basis"),
            "invalid_type",
            &format!("Expected string, received {}", json_type_name(v)),
        )),
    }
}

fn expect_trimmed_string_len(
    obj: &Map<String, Value>,
    path: &str,
    key: &str,
    min: usize,
    max: usize,
    required: bool,
    issues: &mut Vec<Value>,
) {
    match obj.get(key) {
        None if required => issues.push(issue(&format!("{path}.{key}"), "invalid_type", "Required")),
        None => {}
        Some(Value::String(s)) => {
            let n = s.trim().chars().count();
            if n < min {
                issues.push(issue(
                    &format!("{path}.{key}"),
                    "too_small",
                    &format!("String must contain at least {min} character(s)"),
                ));
            } else if n > max {
                issues.push(issue(
                    &format!("{path}.{key}"),
                    "too_big",
                    &format!("String must contain at most {max} character(s)"),
                ));
            }
        }
        Some(v) => issues.push(issue(
            &format!("{path}.{key}"),
            "invalid_type",
            &format!("Expected string, received {}", json_type_name(v)),
        )),
    }
}

fn validate_register_recipient(obj: &Map<String, Value>, path: &str, issues: &mut Vec<Value>) {
    expect_trimmed_string_len(obj, path, "id", 1, 100, true, issues);
    expect_trimmed_string_len(obj, path, "name", 1, 200, true, issues);
    expect_trimmed_string_len(obj, path, "note", 0, 500, false, issues);
}

fn validate_consent_definition(obj: &Map<String, Value>, path: &str, issues: &mut Vec<Value>) {
    match obj.get("key") {
        None => issues.push(issue(&format!("{path}.key"), "invalid_type", "Required")),
        Some(Value::String(s)) if is_consent_key(s) => {}
        Some(Value::String(_)) => issues.push(issue(
            &format!("{path}.key"),
            "invalid_string",
            "Invalid",
        )),
        Some(v) => issues.push(issue(
            &format!("{path}.key"),
            "invalid_type",
            &format!("Expected string, received {}", json_type_name(v)),
        )),
    }
    match obj.get("title") {
        None => issues.push(issue(&format!("{path}.title"), "invalid_type", "Required")),
        Some(title) => expect_localized_bounded(title, &format!("{path}.title"), 1, 200, issues),
    }
    match obj.get("text") {
        None => issues.push(issue(&format!("{path}.text"), "invalid_type", "Required")),
        Some(text) => expect_localized_bounded(text, &format!("{path}.text"), 1, 10000, issues),
    }
    match obj.get("purpose") {
        None => {}
        Some(purpose) => {
            if let Some(pobj) = purpose.as_object() {
                for lang in ["de", "en"] {
                    match pobj.get(lang) {
                        None => {}
                        Some(Value::String(s)) if s.trim().chars().count() <= 1000 => {}
                        Some(Value::String(_)) => issues.push(issue(
                            &format!("{path}.purpose.{lang}"),
                            "too_big",
                            "String must contain at most 1000 character(s)",
                        )),
                        Some(v) => issues.push(issue(
                            &format!("{path}.purpose.{lang}"),
                            "invalid_type",
                            &format!("Expected string, received {}", json_type_name(v)),
                        )),
                    }
                }
            } else {
                issues.push(issue(
                    &format!("{path}.purpose"),
                    "invalid_type",
                    &format!("Expected object, received {}", json_type_name(purpose)),
                ));
            }
        }
    }
    expect_obj_field_enum(
        obj,
        path,
        "givenBy",
        &["person", "person-or-guardians"],
        false,
        issues,
    );
    match obj.get("effects") {
        None => {}
        Some(Value::Array(effects)) => {
            for (i, effect) in effects.iter().enumerate() {
                match effect.as_str() {
                    Some("masterdata.phone-list-mobile" | "masterdata.birthdays-posting") => {}
                    Some(s) => issues.push(issue(
                        &format!("{path}.effects.{i}"),
                        "invalid_enum_value",
                        &format!("Invalid enum value. Expected masterdata.phone-list-mobile | masterdata.birthdays-posting, received '{s}'"),
                    )),
                    None => issues.push(issue(
                        &format!("{path}.effects.{i}"),
                        "invalid_type",
                        &format!("Expected string, received {}", json_type_name(effect)),
                    )),
                }
            }
        }
        Some(v) => issues.push(issue(
            &format!("{path}.effects"),
            "invalid_type",
            &format!("Expected array, received {}", json_type_name(v)),
        )),
    }
    expect_obj_field_bool(obj, path, "active", false, issues);
    match obj.get("version") {
        None => {}
        Some(v) => match v.as_i64() {
            Some(n) if n < 1 => issues.push(issue(
                &format!("{path}.version"),
                "too_small",
                "Number must be greater than or equal to 1",
            )),
            Some(_) => {}
            None => issues.push(issue(
                &format!("{path}.version"),
                "invalid_type",
                &format!("Expected number, received {}", json_type_name(v)),
            )),
        },
    }
    for key in ["changedAt", "changedBy", "reviewedAt", "reviewedBy"] {
        match obj.get(key) {
            None | Some(Value::Null) | Some(Value::String(_)) => {}
            Some(v) => issues.push(issue(
                &format!("{path}.{key}"),
                "invalid_type",
                &format!("Expected string, received {}", json_type_name(v)),
            )),
        }
    }
}

fn validate_promotion_condition(item: &Value, path: &str, issues: &mut Vec<Value>) {
    let Some(obj) = item.as_object() else {
        issues.push(issue(
            path,
            "invalid_type",
            &format!("Expected object, received {}", json_type_name(item)),
        ));
        return;
    };
    let Some(type_s) = obj.get("type").and_then(Value::as_str) else {
        issues.push(issue(
            &format!("{path}.type"),
            "invalid_type",
            if obj.get("type").is_none() {
                "Required"
            } else {
                "Expected string"
            },
        ));
        return;
    };
    match type_s {
        "and" | "or" => match obj.get("children") {
            Some(Value::Array(children)) => {
                for (i, child) in children.iter().enumerate() {
                    validate_promotion_condition(child, &format!("{path}.children.{i}"), issues);
                }
            }
            Some(v) => issues.push(issue(
                &format!("{path}.children"),
                "invalid_type",
                &format!("Expected array, received {}", json_type_name(v)),
            )),
            None => issues.push(issue(
                &format!("{path}.children"),
                "invalid_type",
                "Required",
            )),
        },
        "rank" | "qualification" => {
            let field = if type_s == "rank" { "ranks" } else { "keys" };
            match obj.get(field) {
                Some(Value::Array(items)) if !items.is_empty() => {
                    for (i, item) in items.iter().enumerate() {
                        match item.as_str() {
                            Some(s) if !s.is_empty() => {}
                            Some(_) => issues.push(issue(
                                &format!("{path}.{field}.{i}"),
                                "too_small",
                                "String must contain at least 1 character(s)",
                            )),
                            None => issues.push(issue(
                                &format!("{path}.{field}.{i}"),
                                "invalid_type",
                                &format!("Expected string, received {}", json_type_name(item)),
                            )),
                        }
                    }
                }
                Some(Value::Array(_)) => issues.push(issue(
                    &format!("{path}.{field}"),
                    "too_small",
                    "Array must contain at least 1 element(s)",
                )),
                Some(v) => issues.push(issue(
                    &format!("{path}.{field}"),
                    "invalid_type",
                    &format!("Expected array, received {}", json_type_name(v)),
                )),
                None => issues.push(issue(
                    &format!("{path}.{field}"),
                    "invalid_type",
                    "Required",
                )),
            }
        }
        "years-in-rank" | "years-since-joining" => match obj.get("years") {
            Some(v) => match v.as_f64().filter(|n| n.is_finite()) {
                Some(n) if n < 0.0 => issues.push(issue(
                    &format!("{path}.years"),
                    "too_small",
                    "Number must be greater than or equal to 0",
                )),
                Some(n) if n > 50.0 => issues.push(issue(
                    &format!("{path}.years"),
                    "too_big",
                    "Number must be less than or equal to 50",
                )),
                Some(_) => {}
                None => issues.push(issue(
                    &format!("{path}.years"),
                    "invalid_type",
                    &format!("Expected number, received {}", json_type_name(v)),
                )),
            },
            None => issues.push(issue(&format!("{path}.years"), "invalid_type", "Required")),
        },
        "probation-ended" => {}
        "musician" => expect_obj_field_bool(obj, path, "value", true, issues),
        "population" => {
            for key in ["min", "max"] {
                match obj.get(key) {
                    None => issues.push(issue(
                        &format!("{path}.{key}"),
                        "invalid_type",
                        "Required",
                    )),
                    Some(Value::Null) => {}
                    Some(v) => match v.as_i64() {
                        Some(_) => {}
                        None => issues.push(issue(
                            &format!("{path}.{key}"),
                            "invalid_type",
                            &format!("Expected number, received {}", json_type_name(v)),
                        )),
                    },
                }
            }
            expect_obj_field_enum(
                obj,
                path,
                "scope",
                &["municipality", "department"],
                false,
                issues,
            );
        }
        "office" => {
            match obj.get("keys") {
                Some(Value::Array(items)) if !items.is_empty() => {
                    for (i, item) in items.iter().enumerate() {
                        match item.as_str() {
                            Some(s) if !s.is_empty() => {}
                            Some(_) => issues.push(issue(
                                &format!("{path}.keys.{i}"),
                                "too_small",
                                "String must contain at least 1 character(s)",
                            )),
                            None => issues.push(issue(
                                &format!("{path}.keys.{i}"),
                                "invalid_type",
                                &format!("Expected string, received {}", json_type_name(item)),
                            )),
                        }
                    }
                }
                Some(Value::Array(_)) => issues.push(issue(
                    &format!("{path}.keys"),
                    "too_small",
                    "Array must contain at least 1 element(s)",
                )),
                Some(v) => issues.push(issue(
                    &format!("{path}.keys"),
                    "invalid_type",
                    &format!("Expected array, received {}", json_type_name(v)),
                )),
                None => issues.push(issue(&format!("{path}.keys"), "invalid_type", "Required")),
            }
            expect_obj_field_bool(obj, path, "current", true, issues);
            match obj.get("years") {
                None => {}
                Some(v) => match v.as_f64().filter(|n| n.is_finite()) {
                    Some(n) if !(0.0..=50.0).contains(&n) => issues.push(issue(
                        &format!("{path}.years"),
                        if n < 0.0 { "too_small" } else { "too_big" },
                        "Invalid years",
                    )),
                    Some(_) => {}
                    None => issues.push(issue(
                        &format!("{path}.years"),
                        "invalid_type",
                        &format!("Expected number, received {}", json_type_name(v)),
                    )),
                },
            }
        }
        "min-interval" => match obj.get("years") {
            Some(v) => match v.as_f64().filter(|n| n.is_finite()) {
                Some(n) if n < 0.0 => issues.push(issue(
                    &format!("{path}.years"),
                    "too_small",
                    "Number must be greater than or equal to 0",
                )),
                Some(n) if n > 10.0 => issues.push(issue(
                    &format!("{path}.years"),
                    "too_big",
                    "Number must be less than or equal to 10",
                )),
                Some(_) => {}
                None => issues.push(issue(
                    &format!("{path}.years"),
                    "invalid_type",
                    &format!("Expected number, received {}", json_type_name(v)),
                )),
            },
            None => issues.push(issue(&format!("{path}.years"), "invalid_type", "Required")),
        },
        other => issues.push(issue(
            &format!("{path}.type"),
            "invalid_union_discriminator",
            &format!("Invalid discriminator value. Expected and | or | rank | years-in-rank | years-since-joining | qualification | probation-ended | musician | population | office | min-interval, received '{other}'"),
        )),
    }
}

fn validate_promotion_rule(obj: &Map<String, Value>, path: &str, issues: &mut Vec<Value>) {
    expect_obj_field_slug_key(obj, path, "key", issues);
    expect_obj_field_string_min1(obj, path, "rank", issues);
    match obj.get("description") {
        None => issues.push(issue(
            &format!("{path}.description"),
            "invalid_type",
            "Required",
        )),
        Some(desc) => expect_localized_text(desc, &format!("{path}.description"), issues),
    }
    match obj.get("condition") {
        None => issues.push(issue(
            &format!("{path}.condition"),
            "invalid_type",
            "Required",
        )),
        Some(cond) => validate_promotion_condition(cond, &format!("{path}.condition"), issues),
    }
    expect_obj_field_bool(obj, path, "active", false, issues);
}

fn validate_incident_rules(raw: &Value, issues: &mut Vec<Value>) {
    match raw.get("rules") {
        None => {}
        Some(Value::Object(map)) => {
            for (key, value) in map {
                let path = format!("rules.{key}");
                let Some(obj) = value.as_object() else {
                    issues.push(issue(
                        &path,
                        "invalid_type",
                        &format!("Expected object, received {}", json_type_name(value)),
                    ));
                    continue;
                };
                expect_obj_field_bool(obj, &path, "enabled", false, issues);
                expect_obj_field_enum(obj, &path, "level", &["error", "warning"], false, issues);
            }
        }
        Some(v) => issues.push(issue(
            "rules",
            "invalid_type",
            &format!("Expected object, received {}", json_type_name(v)),
        )),
    }
}

fn validate_activity_records(raw: &Value, issues: &mut Vec<Value>) {
    match raw.get("activities") {
        None => {}
        Some(Value::Object(map)) => {
            for (key, value) in map {
                let path = format!("activities.{key}");
                let Some(obj) = value.as_object() else {
                    issues.push(issue(
                        &path,
                        "invalid_type",
                        &format!("Expected object, received {}", json_type_name(value)),
                    ));
                    continue;
                };
                for (field, max) in [
                    ("legalBasis", 2000usize),
                    ("thirdCountry", 1000),
                    ("remarks", 5000),
                ] {
                    match obj.get(field) {
                        None => {}
                        Some(Value::String(s)) if s.trim().chars().count() <= max => {}
                        Some(Value::String(_)) => issues.push(issue(
                            &format!("{path}.{field}"),
                            "too_big",
                            &format!("String must contain at most {max} character(s)"),
                        )),
                        Some(v) => issues.push(issue(
                            &format!("{path}.{field}"),
                            "invalid_type",
                            &format!("Expected string, received {}", json_type_name(v)),
                        )),
                    }
                }
                match obj.get("recipients") {
                    None => {}
                    Some(Value::Array(items)) => {
                        if items.len() > 50 {
                            issues.push(issue(
                                &format!("{path}.recipients"),
                                "too_big",
                                "Array must contain at most 50 element(s)",
                            ));
                        }
                        for (i, item) in items.iter().enumerate() {
                            let rpath = format!("{path}.recipients.{i}");
                            let Some(robj) = item.as_object() else {
                                issues.push(issue(
                                    &rpath,
                                    "invalid_type",
                                    &format!("Expected object, received {}", json_type_name(item)),
                                ));
                                continue;
                            };
                            validate_register_recipient(robj, &rpath, issues);
                        }
                    }
                    Some(v) => issues.push(issue(
                        &format!("{path}.recipients"),
                        "invalid_type",
                        &format!("Expected array, received {}", json_type_name(v)),
                    )),
                }
                match obj.get("version") {
                    None => {}
                    Some(v) => match v.as_i64() {
                        Some(n) if n < 1 => issues.push(issue(
                            &format!("{path}.version"),
                            "too_small",
                            "Number must be greater than or equal to 1",
                        )),
                        Some(_) => {}
                        None => issues.push(issue(
                            &format!("{path}.version"),
                            "invalid_type",
                            &format!("Expected number, received {}", json_type_name(v)),
                        )),
                    },
                }
                for key in ["changedAt", "changedBy", "reviewedAt", "reviewedBy"] {
                    match obj.get(key) {
                        None | Some(Value::Null) | Some(Value::String(_)) => {}
                        Some(v) => issues.push(issue(
                            &format!("{path}.{key}"),
                            "invalid_type",
                            &format!("Expected string, received {}", json_type_name(v)),
                        )),
                    }
                }
            }
        }
        Some(v) => issues.push(issue(
            "activities",
            "invalid_type",
            &format!("Expected object, received {}", json_type_name(v)),
        )),
    }
}

fn is_public_url(value: &str) -> bool {
    // Nest `isPublicUrl`: https (or http on localhost), no query/hash/userinfo.
    let (scheme, rest) = if let Some(r) = value.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = value.strip_prefix("http://") {
        ("http", r)
    } else {
        return false;
    };
    if rest.contains('@') || rest.contains('?') || rest.contains('#') {
        return false;
    }
    let host = rest.split('/').next().unwrap_or("").split(':').next().unwrap_or("");
    let local = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
    scheme == "https" || (scheme == "http" && local)
}

fn looks_like_email(value: &str) -> bool {
    let Some((user, domain)) = value.split_once('@') else {
        return false;
    };
    !user.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
}

fn validate_brigade(raw: &Value, issues: &mut Vec<Value>) {
    match raw.get("name").and_then(Value::as_str).map(str::trim) {
        None => issues.push(issue("name", "invalid_type", "Required")),
        Some("") => issues.push(issue(
            "name",
            "too_small",
            "String must contain at least 1 character(s)",
        )),
        Some(_) => {}
    }
    for key in [
        "street", "postalCode", "city", "phone", "fax", "website", "municipality", "publicUrl",
    ] {
        expect_string(raw, key, issues);
    }
    match raw.get("email") {
        None => {}
        Some(Value::String(s)) => {
            let s = s.trim();
            if !s.is_empty() && !looks_like_email(s) {
                issues.push(issue("email", "invalid_string", "Invalid email"));
            }
        }
        Some(v) => issues.push(issue(
            "email",
            "invalid_type",
            &format!("Expected string, received {}", json_type_name(v)),
        )),
    }
    match raw.get("population") {
        None | Some(Value::Null) => {}
        Some(v) => match v.as_u64() {
            Some(_) => {}
            None => issues.push(issue(
                "population",
                "invalid_type",
                &format!("Expected number, received {}", json_type_name(v)),
            )),
        },
    }
    if let Some(Value::String(url)) = raw.get("publicUrl") {
        let url = url.trim();
        if !url.is_empty() && !is_public_url(url) {
            issues.push(issue(
                "publicUrl",
                "custom",
                "publicUrl must be an https URL",
            ));
        }
    }
}

fn validate_smtp(raw: &Value, issues: &mut Vec<Value>) {
    expect_string(raw, "host", issues);
    expect_i64(raw, "port", 1, 65535, issues);
    expect_bool(raw, "starttls", issues);
    expect_string(raw, "username", issues);
    expect_string(raw, "password", issues);
    expect_string(raw, "sender", issues);
}

fn validate_oidc(raw: &Value, issues: &mut Vec<Value>) {
    expect_bool(raw, "enabled", issues);
    expect_string(raw, "issuer", issues);
    expect_string(raw, "clientId", issues);
    expect_string(raw, "clientSecret", issues);
    expect_string(raw, "scopes", issues);
    expect_enum(raw, "matchBy", &["email", "username"], issues);
    expect_object(raw, "buttonLabel", issues);
    expect_bool(raw, "stepUpViaProvider", issues);
}

fn validate_directory(raw: &Value, issues: &mut Vec<Value>) {
    expect_bool(raw, "enabled", issues);
    expect_string_array(raw, "urls", issues);
    expect_bool(raw, "startTls", issues);
    expect_bool(raw, "allowInsecure", issues);
    expect_string(raw, "caPem", issues);
    expect_string(raw, "baseDn", issues);
    expect_string(raw, "bindDn", issues);
    expect_string(raw, "bindPassword", issues);
    expect_string(raw, "userFilter", issues);
    expect_string(raw, "domain", issues);
    expect_string(raw, "upnSuffix", issues);
    expect_string(raw, "groupDn", issues);
    expect_bool(raw, "nestedGroups", issues);
    expect_i64(raw, "timeoutSeconds", 2, 60, issues);
    expect_enum(raw, "mode", &["listed", "all"], issues);
    expect_string_array(raw, "users", issues);
    // The filter needs the place for the logon name, otherwise it would match whatever it matches.
    if let Some(filter) = raw.get("userFilter").and_then(Value::as_str).filter(|f| !f.trim().is_empty()) {
        if !filter.contains("{username}") {
            issues.push(issue("userFilter", "custom", "The filter needs the placeholder {username}"));
        }
    }
    // Switched on, the section needs what the directory cannot work without (the page marks the fields).
    if raw.get("enabled").and_then(Value::as_bool) == Some(true) {
        let has_urls = raw.get("urls").and_then(Value::as_array).is_some_and(|u| u.iter().filter_map(Value::as_str).any(|s| !s.trim().is_empty()));
        if !has_urls {
            issues.push(issue("urls", "required", "A domain controller is needed"));
        }
        let text = |key: &str| raw.get(key).and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !text("bindDn").is_empty() && text("baseDn").is_empty() {
            issues.push(issue("baseDn", "required", "The search base is needed with a service account"));
        }
        if text("bindDn").is_empty() && text("domain").is_empty() && text("upnSuffix").is_empty() {
            issues.push(issue("domain", "required", "Without a service account the domain or the UPN suffix is needed"));
        }
    }
    // Plain LDAP without StartTLS only with the explicit switch.
    let insecure = raw.get("urls").and_then(Value::as_array).is_some_and(|urls| {
        urls.iter().filter_map(Value::as_str).any(|u| u.trim().to_ascii_lowercase().starts_with("ldap://"))
    });
    let start_tls = raw.get("startTls").and_then(Value::as_bool).unwrap_or(true);
    let allow = raw.get("allowInsecure").and_then(Value::as_bool).unwrap_or(false);
    if insecure && !start_tls && !allow {
        issues.push(issue("allowInsecure", "custom", "Plain ldap:// needs StartTLS or the switch allowInsecure"));
    }
    if let Some(urls) = raw.get("urls").and_then(Value::as_array) {
        for (i, url) in urls.iter().filter_map(Value::as_str).enumerate() {
            let lower = url.trim().to_ascii_lowercase();
            if !(lower.starts_with("ldaps://") || lower.starts_with("ldap://")) {
                issues.push(issue(&format!("urls.{i}"), "invalid_format", "Expected ldaps:// or ldap://"));
            }
        }
    }
}

fn validate_security(raw: &Value, issues: &mut Vec<Value>) {
    expect_bool(raw, "mfaEnabled", issues);
    expect_bool(raw, "mailHealthWithoutNames", issues);
    expect_bool(raw, "mailAllWithoutNames", issues);
    expect_bool(raw, "notifyImpersonation", issues);
    expect_i64(raw, "idleMinutesPrivileged", 5, 24 * 60, issues);
    expect_i64(raw, "idleMinutesOther", 5, 7 * 24 * 60, issues);
    expect_bool(raw, "allowRemember", issues);
    expect_bool(raw, "personalTokensRequireStepUp", issues);
}

fn validate_membership(raw: &Value, issues: &mut Vec<Value>) {
    expect_i64(raw, "probationMonths", 0, 60, issues);
    expect_string(raw, "admissionDecidedBy", issues);
    expect_i64(raw, "minimumAgeYouth", 6, 18, issues);
    expect_i64(raw, "minimumAgeOperational", 10, 30, issues);
    expect_i64(raw, "minimumAgeIncidents", 10, 30, issues);
    expect_i64(raw, "ageLimitOperational", 40, 99, issues);
    expect_i64(raw, "veteransApplicationAge", 30, 99, issues);
    expect_i64(raw, "youthEndAge", 10, 30, issues);
    expect_string_array(raw, "probationQualifications", issues);
    expect_string_array(raw, "headerQualifications", issues);
    expect_i64(raw, "maxDeputies", 0, 10, issues);
    match raw.get("jubileeYears") {
        None => {}
        Some(Value::Array(items)) => {
            for (i, item) in items.iter().enumerate() {
                match item.as_i64() {
                    Some(n) if (1..=100).contains(&n) => {}
                    Some(n) if n < 1 => issues.push(issue(
                        &format!("jubileeYears.{i}"),
                        "too_small",
                        "Number must be greater than or equal to 1",
                    )),
                    Some(_) => issues.push(issue(
                        &format!("jubileeYears.{i}"),
                        "too_big",
                        "Number must be less than or equal to 100",
                    )),
                    None => issues.push(issue(
                        &format!("jubileeYears.{i}"),
                        "invalid_type",
                        &format!("Expected number, received {}", json_type_name(item)),
                    )),
                }
            }
        }
        Some(v) => issues.push(issue(
            "jubileeYears",
            "invalid_type",
            &format!("Expected array, received {}", json_type_name(v)),
        )),
    }
}

fn validate_driver_license(raw: &Value, issues: &mut Vec<Value>) {
    expect_enum(raw, "mode", &["on-occasion", "periodic"], issues);
    expect_i64(raw, "intervalMonths", 3, 24, issues);
    expect_string_array(raw, "monitoredClasses", issues);
    expect_string_array(raw, "driverQualifications", issues);
    expect_i64(raw, "leadDays", 0, 120, issues);
    expect_bool(raw, "selfCheck", issues);
    expect_i64(raw, "inPersonEveryMonths", 6, 36, issues);
}

fn validate_incidents(raw: &Value, issues: &mut Vec<Value>) {
    expect_string_array_min(raw, "homeMunicipalities", 1, issues);
    each_array_object(raw, "rates", issues, validate_compensation_rate);
    expect_enum(
        raw,
        "rounding",
        &["started-hour", "started-half-hour", "exact-minutes"],
        issues,
    );
    expect_null_or_f64(raw, "minimumHours", 0.0, 24.0, issues);
    expect_bool(raw, "statisticsRequired", issues);
    expect_bool(raw, "compensateDuringWorkingHours", issues);
    expect_f64(raw, "longDurationHours", 1.0, 240.0, issues);
    expect_f64(raw, "standbyHours", 0.0, f64::MAX, issues);
    each_array_object(raw, "allowances", issues, validate_allowance);
    match raw.get("externalLeading") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s == "mp-feuer" => {}
        Some(Value::String(_)) => issues.push(issue(
            "externalLeading",
            "invalid_enum_value",
            "Invalid enum value. Expected 'mp-feuer', received other",
        )),
        Some(v) => issues.push(issue(
            "externalLeading",
            "invalid_type",
            &format!("Expected string, received {}", json_type_name(v)),
        )),
    }
    match raw.get("externalEventsFrom") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if is_iso_date(s) => {}
        Some(Value::String(_)) => issues.push(issue(
            "externalEventsFrom",
            "invalid_string",
            "Invalid ISO date",
        )),
        Some(v) => issues.push(issue(
            "externalEventsFrom",
            "invalid_type",
            &format!("Expected string, received {}", json_type_name(v)),
        )),
    }
    validate_incident_rules(raw, issues);
}

fn validate_chargeable_reasons(raw: &Value, issues: &mut Vec<Value>) {
    if let Some(Value::Array(items)) = raw.get("chargeableReasons") {
        if items.len() > 30 {
            issues.push(issue(
                "chargeableReasons",
                "too_big",
                "Array must contain at most 30 element(s)",
            ));
        }
    }
    each_array_object(raw, "chargeableReasons", issues, |obj, path, issues| {
        expect_localized_bounded(&Value::Object(obj.clone()), path, 1, 200, issues);
    });
}

/// Trimmed `{ de, en }` entries without unknown keys (like the zod schema); the default list when the key is missing.
fn normalize_chargeable_reasons(raw: &Value) -> Value {
    let Some(Value::Array(items)) = raw.get("chargeableReasons") else {
        return default_chargeable_reasons();
    };
    let text = |item: &Value, lang: &str| {
        item.get(lang)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };
    Value::Array(
        items
            .iter()
            .map(|item| json!({ "de": text(item, "de"), "en": text(item, "en") }))
            .collect(),
    )
}

fn default_chargeable_reasons() -> Value {
    json!([
        {"de": "Täuschungsalarm / unbegründeter Alarm einer Brandmeldeanlage", "en": "Deceptive alarm / unfounded alarm of a fire alarm system"},
        {"de": "Fehlalarm durch technischen Defekt einer Brandmeldeanlage", "en": "False alarm caused by a technical defect of a fire alarm system"},
        {"de": "Verursacher bekannt (z. B. Verkehrsunfall, Ölspur)", "en": "Responsible party known (e.g. traffic accident, oil trace)"},
        {"de": "Fahrzeugbrand durch Verschulden des Halters", "en": "Vehicle fire caused by the fault of the keeper"},
        {"de": "Brandsicherheitswache", "en": "Fire watch"},
        {"de": "Einsatz nach vorsätzlich oder grob fahrlässig verursachter Gefahr", "en": "Operation after a danger caused intentionally or by gross negligence"},
        {"de": "Hilfeleistung im Gefahrgutfall", "en": "Assistance in a hazardous materials incident"},
        {"de": "Missbräuchlich ausgelöster Alarm", "en": "Alarm triggered improperly"},
    ])
}

fn validate_training(raw: &Value, issues: &mut Vec<Value>) {
    expect_i64(raw, "checkInBeforeMinutes", 0, 240, issues);
    expect_string(raw, "feedToken", issues);
    match raw.get("snippets") {
        None => {}
        Some(Value::Array(items)) => {
            if items.len() > 200 {
                issues.push(issue(
                    "snippets",
                    "too_big",
                    "Array must contain at most 200 element(s)",
                ));
            }
            for (i, item) in items.iter().enumerate() {
                let Some(obj) = item.as_object() else {
                    issues.push(issue(
                        &format!("snippets.{i}"),
                        "invalid_type",
                        &format!("Expected object, received {}", json_type_name(item)),
                    ));
                    continue;
                };
                match obj.get("title").and_then(Value::as_str).map(str::trim) {
                    Some(t) if (1..=100).contains(&t.chars().count()) => {}
                    Some("") | None => issues.push(issue(
                        &format!("snippets.{i}.title"),
                        "too_small",
                        "String must contain at least 1 character(s)",
                    )),
                    Some(_) => issues.push(issue(
                        &format!("snippets.{i}.title"),
                        "too_big",
                        "String must contain at most 100 character(s)",
                    )),
                }
                match obj.get("text") {
                    Some(Value::String(t)) if t.chars().count() <= 4000 => {}
                    Some(Value::String(_)) => issues.push(issue(
                        &format!("snippets.{i}.text"),
                        "too_big",
                        "String must contain at most 4000 character(s)",
                    )),
                    Some(v) => issues.push(issue(
                        &format!("snippets.{i}.text"),
                        "invalid_type",
                        &format!("Expected string, received {}", json_type_name(v)),
                    )),
                    None => issues.push(issue(
                        &format!("snippets.{i}.text"),
                        "invalid_type",
                        "Required",
                    )),
                }
            }
        }
        Some(v) => issues.push(issue(
            "snippets",
            "invalid_type",
            &format!("Expected array, received {}", json_type_name(v)),
        )),
    }
}

fn validate_equipment(raw: &Value, issues: &mut Vec<Value>) {
    expect_i64(raw, "inspectionLeadDays", 0, 365, issues);
    expect_i64(raw, "expiryLeadDays", 0, 365, issues);
    expect_i64(raw, "dueSoonDays", 0, 365, issues);
    match raw.get("locations") {
        None => {}
        Some(Value::Array(items)) => {
            if items.len() > 100 {
                issues.push(issue(
                    "locations",
                    "too_big",
                    "Array must contain at most 100 element(s)",
                ));
            }
            for (i, item) in items.iter().enumerate() {
                match item.as_str().map(str::trim) {
                    Some(s) if (1..=120).contains(&s.chars().count()) => {}
                    Some("") => issues.push(issue(
                        &format!("locations.{i}"),
                        "too_small",
                        "String must contain at least 1 character(s)",
                    )),
                    Some(_) => issues.push(issue(
                        &format!("locations.{i}"),
                        "too_big",
                        "String must contain at most 120 character(s)",
                    )),
                    None => issues.push(issue(
                        &format!("locations.{i}"),
                        "invalid_type",
                        &format!("Expected string, received {}", json_type_name(item)),
                    )),
                }
            }
        }
        Some(v) => issues.push(issue(
            "locations",
            "invalid_type",
            &format!("Expected array, received {}", json_type_name(v)),
        )),
    }
}

/// Export sources of the payout export profiles of the compensation module (`compensation.general.exportProfiles`).
/// Data sources come from the payout row, template sources are the `value` of the column.
pub const PAYOUT_EXPORT_SOURCES: &[SourceDef] = &[
    data("firstName"),
    data("lastName"),
    data("fullName"),
    verbatim("personnelNumber"),
    verbatim("contractAccount"),
    verbatim("businessPartner"),
    verbatim("iban"),
    data("amount"),
    verbatim("amountCents"),
    verbatim("dueDate"),
    verbatim("period"),
    verbatim("runNumber"),
    data("kind"),
    data("department"),
    template("description"),
    template("positionText"),
    template("taxCode"),
    template("taxAmount"),
    template("costCenter"),
    template("glAccount"),
    template("order"),
];

/// Names a template of a payout column may use in `{…}`.
pub const PAYOUT_PLACEHOLDERS: &[&str] = &[
    "period", "year", "halfYear", "quarter", "month", "kind", "department", "number", "from", "to", "firstName", "lastName",
    "personnelNumber", "label", "date",
];

/// Keys of the rows a lookup table of a payout column may use.
pub const PAYOUT_LOOKUP_KEYS: &[&str] = &["kind", "department"];

/// Built-in payout export profile for business partner accounts (SAP style posting upload): tab separated, decimal comma.
/// The organisation-specific columns (general ledger account, cost center, order) are empty until configured.
pub fn default_payout_export_profiles() -> Value {
    let col = |header: &str, source: &str, value: &str| json!({ "header": header, "source": source, "value": value, "lookup": null });
    json!([{
        "key": "business-partner",
        "name": "SAP Geschäftspartner",
        "format": {
            "kind": "csv", "delimiter": "tab", "decimalSeparator": ",", "dateFormat": "DD.MM.YYYY",
            "encoding": "utf-8", "bom": false, "header": true, "lineEnding": "crlf"
        },
        "options": { "grouping": "per-person-and-kind", "accountKind": "business-partner", "dueDays": null, "language": "de" },
        "columns": [
            col("Vorname", "firstName", ""),
            col("Name", "lastName", ""),
            col("Vertrag", "contractAccount", ""),
            col("Geschäftspartner", "businessPartner", ""),
            col("Beschreibung", "description", ""),
            col("Betrag", "amount", ""),
            col("Nettofälligkeit", "dueDate", ""),
            col("HV", "empty", ""),
            col("TV", "empty", ""),
            col("Positionstext", "positionText", "Aufwandsentsch. {kind} {period}"),
            col("Z", "empty", ""),
            col("Steuer", "taxCode", ""),
            col("Steuerbetrag", "taxAmount", ""),
            col("SK-BK", "empty", ""),
            col("Sachkonto", "glAccount", ""),
            col("Kostenstelle", "costCenter", ""),
            col("Auftrag", "order", ""),
        ]
    }])
}

fn validate_payout_export_profiles(raw: &Value, issues: &mut Vec<Value>) {
    let Some(list) = raw.get("exportProfiles") else { return };
    let before = issues.len();
    export_profiles::validate_profiles(list, PAYOUT_EXPORT_SOURCES, PAYOUT_LOOKUP_KEYS, PAYOUT_PLACEHOLDERS, "exportProfiles", issues);
    if issues.len() > before {
        return;
    }
    for (i, profile) in list.as_array().into_iter().flatten().enumerate() {
        let Some(options) = profile.get("options").and_then(Value::as_object) else { continue };
        let wrap = Value::Object(options.clone());
        let start = issues.len();
        expect_enum(&wrap, "grouping", &["per-person", "per-person-and-kind", "per-item"], issues);
        expect_enum(&wrap, "accountKind", &["business-partner", "bank", "any"], issues);
        expect_null_or_i64(&wrap, "dueDays", 0, 365, issues);
        expect_enum(&wrap, "language", &["de", "en"], issues);
        prefix_issue_paths(&mut issues[start..], &format!("exportProfiles.{i}.options"));
    }
}

/// Export sources of the handover profiles of the cost recovery (`cost-recovery.general.exportProfiles`): one row per
/// notice (receivable), amendment or cancellation the accounting has to know. Data sources come from the row, template
/// sources are the `value` of the column.
pub const COST_EXPORT_SOURCES: &[SourceDef] = &[
    verbatim("number"),
    verbatim("cashReference"),
    data("debtors"),
    data("address"),
    data("amount"),
    verbatim("amountCents"),
    verbatim("dueDate"),
    verbatim("issuedDate"),
    verbatim("budgetAccount"),
    data("incident"),
    verbatim("dispatchNumber"),
    data("kind"),
    verbatim("reference"),
    data("difference"),
    template("description"),
    template("positionText"),
    template("taxCode"),
    template("costCenter"),
    template("glAccount"),
];

/// Names a template of a handover column may use in `{…}`.
pub const COST_EXPORT_PLACEHOLDERS: &[&str] =
    &["number", "cashReference", "year", "kind", "incident", "dispatchNumber", "debtor", "budgetAccount", "reference"];

/// Keys of the rows a lookup table of a handover column may use: the kind of the entry
/// (`receivable`, `amendment`, `cancellation`).
pub const COST_EXPORT_LOOKUP_KEYS: &[&str] = &["kind"];

/// Built-in handover profile for the treasury: the columns of the former fixed export (CSV with semicolon and BOM,
/// decimal comma). `columns` are the legacy keys of `handover.columns`; `xlsx` replaces the format; `iso` keeps ISO dates.
fn treasury_profile(columns: &[&str], xlsx: bool, iso_dates: bool) -> Value {
    let col = |header: &str, source: &str| json!({ "header": header, "source": source, "value": "", "lookup": null });
    let mut list: Vec<Value> = columns
        .iter()
        .filter_map(|c| match *c {
            "number" => Some(col("Aktenzeichen", "number")),
            "cashReference" => Some(col("Kassenzeichen", "cashReference")),
            "debtors" => Some(col("Kostenschuldner", "debtors")),
            "address" => Some(col("Anschrift", "address")),
            "amount" => Some(col("Betrag (€)", "amount")),
            "dueOn" => Some(col("Fällig am", "dueDate")),
            "issuedOn" => Some(col("Erlassen am", "issuedDate")),
            "budgetAccount" => Some(col("Haushaltsstelle", "budgetAccount")),
            "incident" => Some(col("Einsatz", "incident")),
            _ => None,
        })
        .collect();
    list.push(col("Vorgang", "kind"));
    list.push(col("Bezug", "reference"));
    list.push(col("Differenz (€)", "difference"));
    json!({
        "key": "treasury",
        "name": "Kämmerei",
        "format": {
            "kind": if xlsx { "xlsx" } else { "csv" }, "delimiter": ";", "decimalSeparator": ",",
            "dateFormat": if iso_dates { "YYYY-MM-DD" } else { "DD.MM.YYYY" },
            "encoding": "utf-8", "bom": true, "header": true, "lineEnding": "crlf"
        },
        "options": { "language": "de" },
        "columns": list
    })
}

pub fn default_cost_export_profiles() -> Value {
    json!([treasury_profile(
        &["number", "cashReference", "debtors", "address", "amount", "dueOn", "budgetAccount", "incident"],
        true,
        false
    )])
}

/// The profiles of the saved section: `exportProfiles` as saved, else the former `handover` setting (format and column
/// choice) converted to a profile, else the built-in profile.
pub fn cost_recovery_export_profiles(raw: &Value) -> Value {
    if let Some(list) = raw.get("exportProfiles").filter(|v| v.is_array()) {
        return list.clone();
    }
    let Some(handover) = raw.get("handover").filter(|v| v.is_object()) else { return default_cost_export_profiles() };
    let columns: Vec<&str> = handover
        .get("columns")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let columns = if columns.is_empty() {
        vec!["number", "cashReference", "debtors", "address", "amount", "dueOn", "budgetAccount", "incident"]
    } else {
        columns
    };
    let xlsx = handover.get("format").and_then(Value::as_str) != Some("csv");
    json!([treasury_profile(&columns, xlsx, true)])
}

fn validate_cost_export_profiles(raw: &Value, issues: &mut Vec<Value>) {
    let Some(list) = raw.get("exportProfiles") else { return };
    let before = issues.len();
    export_profiles::validate_profiles(list, COST_EXPORT_SOURCES, COST_EXPORT_LOOKUP_KEYS, COST_EXPORT_PLACEHOLDERS, "exportProfiles", issues);
    if issues.len() > before {
        return;
    }
    for (i, profile) in list.as_array().into_iter().flatten().enumerate() {
        let Some(options) = profile.get("options").and_then(Value::as_object) else { continue };
        let wrap = Value::Object(options.clone());
        let start = issues.len();
        expect_enum(&wrap, "language", &["de", "en"], issues);
        prefix_issue_paths(&mut issues[start..], &format!("exportProfiles.{i}.options"));
    }
}

fn validate_compensation(raw: &Value, issues: &mut Vec<Value>) {
    validate_payout_export_profiles(raw, issues);
    each_array_object(raw, "trainingRates", issues, validate_training_rate);
    expect_enum(
        raw,
        "trainingRounding",
        &["started-hour", "started-half-hour", "exact-minutes"],
        issues,
    );
    expect_enum_array(
        raw,
        "paidStatuses",
        &["probation", "active", "passive", "youth", "veterans"],
        issues,
    );
    each_array_object(raw, "incidentRates", issues, validate_compensation_rate);
    expect_enum(
        raw,
        "incidentRounding",
        &["started-hour", "started-half-hour", "exact-minutes"],
        issues,
    );
    expect_null_or_f64(raw, "incidentMinimumHours", 0.0, 24.0, issues);
    if let Some(refreshment) = raw.get("refreshment") {
        if let Some(obj) = refreshment.as_object() {
            let wrap = Value::Object(obj.clone());
            let before = issues.len();
            expect_f64(&wrap, "afterHours", 0.0, f64::MAX, issues);
            expect_null_or_f64(&wrap, "amount", 0.0, f64::MAX, issues);
            prefix_issue_paths(&mut issues[before..], "refreshment");
        } else {
            issues.push(issue(
                "refreshment",
                "invalid_type",
                &format!("Expected object, received {}", json_type_name(refreshment)),
            ));
        }
    }
    expect_i64(raw, "multiDayAfterDays", 1, i64::MAX, issues);
    each_array_object(raw, "householdRates", issues, validate_household_rate);
    each_array_object(raw, "courseAllowances", issues, validate_course_allowance);
    expect_bool(raw, "dutyOfficerReportPaid", issues);
    expect_null_or_f64(raw, "maxPerService", 0.0, f64::MAX, issues);
    expect_null_or_f64(raw, "maxPerDay", 0.0, f64::MAX, issues);
    each_array_object(raw, "functionAllowances", issues, validate_function_allowance);
    expect_bool(raw, "factualApproval", issues);
    expect_enum(raw, "functionSplit", &["holder-at-year-end", "by-months"], issues);
    expect_f64(raw, "taxFreePerYear", 0.0, f64::MAX, issues);
    expect_f64(raw, "taxFreePerMonth", 0.0, f64::MAX, issues);
    expect_string(raw, "transferPurpose", issues);
    expect_object(raw, "payer", issues);
}

fn validate_promotions(raw: &Value, issues: &mut Vec<Value>) {
    each_array_object(raw, "rules", issues, validate_promotion_rule);
    expect_i64(raw, "previewMonths", 0, 24, issues);
    match raw.get("eligibleStatuses") {
        None => {}
        Some(Value::Array(items)) if items.is_empty() => issues.push(issue(
            "eligibleStatuses",
            "too_small",
            "Array must contain at least 1 element(s)",
        )),
        Some(_) => expect_enum_array(
            raw,
            "eligibleStatuses",
            &["active", "probation", "passive", "youth", "veterans"],
            issues,
        ),
    }
    expect_string(raw, "certificateText", issues);
    expect_string(raw, "certificatePlace", issues);
    expect_string(raw, "certificateSigner", issues);
}

fn validate_cost_recovery(raw: &Value, issues: &mut Vec<Value>) {
    validate_chargeable_reasons(raw, issues);
    each_array_object(raw, "offenses", issues, validate_offense);
    each_array_object(raw, "vehicleRates", issues, validate_vehicle_rate);
    each_array_object(raw, "personnelRates", issues, validate_personnel_rate);
    each_array_object(raw, "materials", issues, validate_material);
    each_array_object(raw, "flatRates", issues, validate_flat_rate);
    expect_enum(
        raw,
        "rounding",
        &["started-half-hour", "half-then-hour", "started-hour"],
        issues,
    );
    match raw.get("vehicleRounding") {
        None | Some(Value::Null) => {}
        Some(Value::String(s))
            if matches!(
                s.as_str(),
                "started-half-hour" | "half-then-hour" | "started-hour"
            ) => {}
        Some(Value::String(_)) => issues.push(issue(
            "vehicleRounding",
            "invalid_enum_value",
            "Invalid enum value",
        )),
        Some(v) => issues.push(issue(
            "vehicleRounding",
            "invalid_type",
            &format!("Expected string, received {}", json_type_name(v)),
        )),
    }
    expect_bool(raw, "chargeStandby", issues);
    expect_enum(raw, "guests", &["none", "volunteer"], issues);
    for key in [
        "authority",
        "authorityAddress",
        "statute",
        "defaultLegalBasis",
        "regulation",
        "jointLiability",
        "bankAccount",
        "budgetAccount",
        "signer",
        "reasoning",
        "remedy",
    ] {
        expect_string(raw, key, issues);
    }
    expect_i64(raw, "dueDays", 1, 180, issues);
    expect_bool(raw, "cashReferenceRequired", issues);
    expect_bool(raw, "fourEyes", issues);
    validate_cost_export_profiles(raw, issues);
    if let Some(reminder) = raw.get("reminder") {
        if let Some(obj) = reminder.as_object() {
            let wrap = Value::Object(obj.clone());
            let before = issues.len();
            expect_string(&wrap, "title", issues);
            expect_string(&wrap, "text", issues);
            expect_i64(&wrap, "days", 1, 90, issues);
            prefix_issue_paths(&mut issues[before..], "reminder");
        } else {
            issues.push(issue(
                "reminder",
                "invalid_type",
                &format!("Expected object, received {}", json_type_name(reminder)),
            ));
        }
    }
}

fn prefix_issue_paths(issues: &mut [Value], prefix: &str) {
    for issue in issues {
        let Some(path) = issue.get("path").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        issue
            .as_object_mut()
            .unwrap()
            .insert("path".into(), json!(format!("{prefix}.{path}")));
    }
}

fn validate_fitness_rule(raw: &Value, issues: &mut Vec<Value>) {
    for key in [
        "examination",
        "briefing",
        "stressExercise",
        "exercise",
        "chemicalSuit",
        "incidentReplacesExercise",
    ] {
        expect_bool(raw, key, issues);
    }
    expect_enum(raw, "window", &["twelve-months", "calendar-year"], issues);
    expect_i64(raw, "minKilojoules", 0, i64::MAX, issues);
    expect_i64(raw, "minKilojoulesFrom50", 0, i64::MAX, issues);
    expect_i64(raw, "minimumAge", 0, 99, issues);
    expect_i64(raw, "olderFromAge", 0, 99, issues);
    expect_i64(raw, "examinationMonths", 1, 120, issues);
    expect_i64(raw, "examinationMonthsOlder", 1, 120, issues);
    expect_i64(raw, "examinationMonthsOlderLight", 1, 120, issues);
    expect_null_or_i64(raw, "trackKilojoules", 0, 1000, issues);
    expect_null_or_i64(raw, "trackMinutes", 0, 1440, issues);
    expect_i64(raw, "leadDays", 0, 365, issues);
    match raw.get("examinationInterval") {
        None => {}
        Some(Value::String(s)) if s == "by-age" => {}
        Some(Value::Number(n)) if matches!(n.as_u64(), Some(1 | 2 | 3)) => {}
        Some(_) => issues.push(issue(
            "examinationInterval",
            "invalid_union",
            "Invalid input",
        )),
    }
}

fn validate_info_terminal(raw: &Value, issues: &mut Vec<Value>) {
    expect_i64(raw, "afterEndMinutes", 0, 24 * 60, issues);
    expect_i64(raw, "openEndHours", 1, 48, issues);
    expect_i64(raw, "maxAlarmAgeHours", 1, 48, issues);
    expect_i64(raw, "idleSeconds", 15, 600, issues);
    expect_i64(raw, "notSeenWarningDays", 1, 365, issues);
}

fn validate_privacy_contacts(raw: &Value, issues: &mut Vec<Value>) {
    for key in ["controller", "dpo", "authority"] {
        expect_object(raw, key, issues);
    }
    // Nest: `dpo.email` is empty or an e-mail address.
    if let Some(email) = raw.get("dpo").and_then(|d| d.get("email")).and_then(Value::as_str) {
        let email = email.trim();
        let valid = email.is_empty()
            || email.split_once('@').is_some_and(|(local, domain)| {
                !local.is_empty() && !email.contains(' ') && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
            });
        if !valid {
            issues.push(issue("dpo.email", "invalid_format", "Invalid email address"));
        }
    }
}

/// Apply schema defaults like Nest `safeParse` on the stored value (or `{}`). `None` = incomplete section.
pub fn apply(section: &str, stored: Option<&Value>) -> Option<Value> {
    let empty = Value::Object(Map::new());
    let raw = stored.filter(|v| v.is_object()).unwrap_or(&empty);
    match section {
        "brigade" => brigade(raw),
        "smtp" => Some(smtp(raw)),
        "reminders" => Some(reminders(raw)),
        "retention" => Some(json!({ "retention": obj_or(raw, "retention", json!({})) })),
        "oidc" => Some(oidc(raw)),
        "directory" => Some(directory(raw)),
        "security" => Some(security(raw)),
        "masterdata.membership" => Some(membership(raw)),
        "masterdata.certificates" => Some(certificates(raw)),
        "masterdata.driverLicense" => Some(driver_license(raw)),
        "masterdata.personFields" => Some(json!({ "disabled": arr_or(raw, "disabled", json!([])) })),
        "incidents.general" => Some(incidents(raw)),
        "training.general" => Some(training(raw)),
        "equipment.settings" => Some(equipment(raw)),
        "clothing.settings" => Some(json!({
            "laundryReminderDays": i64_in(raw, "laundryReminderDays", 14, 0, 365),
        })),
        "duty-officer.general" => Some(json!({
            "reportRequired": bool_or(raw, "reportRequired", true),
            "dutyKinds": arr_or(raw, "dutyKinds", json!([])),
        })),
        "compensation.general" => Some(compensation(raw)),
        "promotions.general" => Some(promotions(raw)),
        "cost-recovery.general" => Some(cost_recovery(raw)),
        "respiratory-protection.rule" => Some(fitness_rule(raw)),
        "info-terminal.general" => Some(info_terminal(raw)),
        "mp-feuer.remembered" => Some(json!({
            "archives": obj_or(raw, "archives", json!({})),
            "datasets": obj_or(raw, "datasets", json!({})),
        })),
        "privacy.contacts" => Some(privacy_contacts(raw)),
        "privacy.texts" => Some(privacy_texts(raw)),
        "privacy.selfServiceAccess" => Some(json!({
            "mode": enum_or(raw, "mode", &["request", "instant"], "request"),
            "contact": str_or(raw, "contact", ""),
        })),
        "privacy.activities" => Some(json!({
            "activities": obj_or(raw, "activities", json!({})),
            "general": arr_or(raw, "general", json!([])),
        })),
        "privacy.consents" => Some(json!({ "consents": arr_or(raw, "consents", json!([])) })),
        _ => None,
    }
}

fn brigade(raw: &Value) -> Option<Value> {
    let name = raw.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if name.is_empty() {
        return None;
    }
    Some(json!({
        "name": name,
        "street": str_or(raw, "street", ""),
        "postalCode": str_or(raw, "postalCode", ""),
        "city": str_or(raw, "city", ""),
        "phone": str_or(raw, "phone", ""),
        "fax": str_or(raw, "fax", ""),
        "website": str_or(raw, "website", ""),
        "email": str_or(raw, "email", ""),
        "municipality": str_or(raw, "municipality", ""),
        "population": null_or_u64(raw, "population"),
        "publicUrl": str_or(raw, "publicUrl", ""),
    }))
}

fn smtp(raw: &Value) -> Value {
    json!({
        "host": str_or(raw, "host", ""),
        "port": i64_in(raw, "port", 587, 1, 65535),
        "starttls": bool_or(raw, "starttls", true),
        "username": raw.get("username").and_then(Value::as_str).unwrap_or("").to_string(),
        "sender": str_or(raw, "sender", ""),
    })
}

fn reminders(raw: &Value) -> Value {
    json!({
        "enabled": bool_or(raw, "enabled", true),
        "weekday": i64_in(raw, "weekday", 1, 1, 7),
        "hour": i64_in(raw, "hour", 7, 0, 23),
    })
}

fn oidc(raw: &Value) -> Value {
    let button = raw.get("buttonLabel").cloned().unwrap_or(json!({}));
    let mut scopes = str_or(raw, "scopes", "openid email profile");
    if scopes.is_empty() {
        scopes = "openid email profile".into();
    }
    json!({
        "enabled": bool_or(raw, "enabled", false),
        "issuer": str_or(raw, "issuer", ""),
        "clientId": str_or(raw, "clientId", ""),
        "scopes": scopes,
        "matchBy": enum_or(raw, "matchBy", &["email", "username"], "email"),
        "buttonLabel": {
            "de": button.get("de").and_then(Value::as_str).unwrap_or("Mit Konto der Gemeinde anmelden"),
            "en": button.get("en").and_then(Value::as_str).unwrap_or("Sign in with the municipal account"),
        },
        "stepUpViaProvider": bool_or(raw, "stepUpViaProvider", false),
    })
}

fn directory(raw: &Value) -> Value {
    let filter = str_or(raw, "userFilter", "");
    json!({
        "enabled": bool_or(raw, "enabled", false),
        "urls": arr_or(raw, "urls", json!([])),
        "startTls": bool_or(raw, "startTls", true),
        "allowInsecure": bool_or(raw, "allowInsecure", false),
        "caPem": str_or(raw, "caPem", ""),
        "baseDn": str_or(raw, "baseDn", ""),
        "bindDn": str_or(raw, "bindDn", ""),
        "userFilter": if filter.trim().is_empty() { crate::directory::DEFAULT_USER_FILTER.to_string() } else { filter },
        "domain": str_or(raw, "domain", ""),
        "upnSuffix": str_or(raw, "upnSuffix", ""),
        "groupDn": str_or(raw, "groupDn", ""),
        "nestedGroups": bool_or(raw, "nestedGroups", false),
        "timeoutSeconds": i64_in(raw, "timeoutSeconds", 10, 2, 60),
        "mode": enum_or(raw, "mode", &["listed", "all"], "listed"),
        "users": arr_or(raw, "users", json!([])),
    })
}

fn security(raw: &Value) -> Value {
    json!({
        // Nest Zod default is true; Rust keeps MFA off by default.
        "mfaEnabled": bool_or(raw, "mfaEnabled", false),
        "mailHealthWithoutNames": bool_or(raw, "mailHealthWithoutNames", true),
        "mailAllWithoutNames": bool_or(raw, "mailAllWithoutNames", false),
        "notifyImpersonation": bool_or(raw, "notifyImpersonation", true),
        "idleMinutesPrivileged": i64_in(raw, "idleMinutesPrivileged", 60, 5, 24 * 60),
        "idleMinutesOther": i64_in(raw, "idleMinutesOther", 8 * 60, 5, 7 * 24 * 60),
        "allowRemember": bool_or(raw, "allowRemember", true),
        "personalTokensRequireStepUp": bool_or(raw, "personalTokensRequireStepUp", false),
    })
}

fn membership(raw: &Value) -> Value {
    json!({
        "probationMonths": i64_in(raw, "probationMonths", 12, 0, 60),
        "admissionDecidedBy": str_or(raw, "admissionDecidedBy", ""),
        "minimumAgeYouth": i64_in(raw, "minimumAgeYouth", 10, 6, 18),
        "minimumAgeOperational": i64_in(raw, "minimumAgeOperational", 17, 10, 30),
        "minimumAgeIncidents": i64_in(raw, "minimumAgeIncidents", 18, 10, 30),
        "ageLimitOperational": i64_in(raw, "ageLimitOperational", 65, 40, 99),
        "veteransApplicationAge": i64_in(raw, "veteransApplicationAge", 55, 30, 99),
        "youthEndAge": i64_in(raw, "youthEndAge", 18, 10, 30),
        "probationQualifications": arr_or(raw, "probationQualifications", json!([])),
        "headerQualifications": arr_or(raw, "headerQualifications", json!([])),
        "jubileeYears": arr_or(raw, "jubileeYears", json!([10, 15, 20, 25, 30, 35, 40, 45, 50, 60, 70])),
        "maxDeputies": i64_in(raw, "maxDeputies", 3, 0, 10),
    })
}

fn certificates(raw: &Value) -> Value {
    let honor_text = raw
        .get("honorText")
        .and_then(Value::as_str)
        .unwrap_or(HONOR_TEXT)
        .to_string();
    json!({
        "honorText": honor_text,
        "place": str_or(raw, "place", ""),
        "signer": str_or(raw, "signer", ""),
    })
}

fn driver_license(raw: &Value) -> Value {
    json!({
        "mode": enum_or(raw, "mode", &["on-occasion", "periodic"], "on-occasion"),
        "intervalMonths": i64_in(raw, "intervalMonths", 6, 3, 24),
        "monitoredClasses": arr_or(raw, "monitoredClasses", json!(["C1", "C1E", "C", "CE"])),
        "driverQualifications": arr_or(raw, "driverQualifications", json!(["machinist"])),
        "leadDays": i64_in(raw, "leadDays", 30, 0, 120),
        "selfCheck": bool_or(raw, "selfCheck", false),
        "inPersonEveryMonths": i64_in(raw, "inPersonEveryMonths", 12, 6, 36),
    })
}

fn incidents(raw: &Value) -> Value {
    let rules = raw
        .get("rules")
        .and_then(Value::as_object)
        .map(|map| {
            let mut out = Map::new();
            for (k, v) in map {
                let mut entry = Map::new();
                entry.insert(
                    "enabled".into(),
                    json!(v.get("enabled").and_then(Value::as_bool).unwrap_or(true)),
                );
                if let Some(level) = v.get("level") {
                    entry.insert("level".into(), level.clone());
                }
                out.insert(k.clone(), Value::Object(entry));
            }
            Value::Object(out)
        })
        .unwrap_or_else(|| json!({}));
    let external_leading = match raw.get("externalLeading").and_then(Value::as_str) {
        Some("mp-feuer") => json!("mp-feuer"),
        _ => Value::Null,
    };
    let external_events_from = raw
        .get("externalEventsFrom")
        .cloned()
        .filter(|v| v.is_string() || v.is_null())
        .unwrap_or(Value::Null);
    json!({
        "homeMunicipalities": arr_or(raw, "homeMunicipalities", json!([])),
        "rates": arr_or(raw, "rates", json!([])),
        "rounding": enum_or(raw, "rounding", &["started-hour", "started-half-hour", "exact-minutes"], "started-hour"),
        "minimumHours": null_or_f64(raw, "minimumHours"),
        "statisticsRequired": bool_or(raw, "statisticsRequired", true),
        "compensateDuringWorkingHours": bool_or(raw, "compensateDuringWorkingHours", false),
        "longDurationHours": f64_in(raw, "longDurationHours", 24.0, 1.0, 240.0),
        "standbyHours": f64_in(raw, "standbyHours", 1.0, 0.0, f64::MAX),
        "allowances": arr_or(raw, "allowances", json!([])),
        "externalLeading": external_leading,
        "externalEventsFrom": external_events_from,
        "rules": rules,
    })
}

fn training(raw: &Value) -> Value {
    json!({
        "checkInBeforeMinutes": i64_in(raw, "checkInBeforeMinutes", 30, 0, 240),
        "feedToken": str_or(raw, "feedToken", ""),
        "snippets": arr_or(raw, "snippets", json!([])),
    })
}

fn equipment(raw: &Value) -> Value {
    json!({
        "inspectionLeadDays": i64_in(raw, "inspectionLeadDays", 30, 0, 365),
        "expiryLeadDays": i64_in(raw, "expiryLeadDays", 60, 0, 365),
        "dueSoonDays": i64_in(raw, "dueSoonDays", 30, 0, 365),
        "locations": arr_or(raw, "locations", json!([])),
    })
}

fn compensation(raw: &Value) -> Value {
    let refreshment = raw.get("refreshment").cloned().unwrap_or(json!({}));
    let payer = raw.get("payer").cloned().unwrap_or(json!({}));
    let transfer_purpose = raw
        .get("transferPurpose")
        .and_then(Value::as_str)
        .unwrap_or("Entschädigung Feuerwehr {period}")
        .to_string();
    json!({
        "trainingRates": arr_or(raw, "trainingRates", json!([])),
        "trainingRounding": enum_or(raw, "trainingRounding", &["started-hour", "started-half-hour", "exact-minutes"], "started-hour"),
        "paidStatuses": arr_or(raw, "paidStatuses", json!(["active", "probation"])),
        "incidentRates": arr_or(raw, "incidentRates", json!([])),
        "incidentRounding": enum_or(raw, "incidentRounding", &["started-hour", "started-half-hour", "exact-minutes"], "started-hour"),
        "incidentMinimumHours": null_or_f64(raw, "incidentMinimumHours"),
        "refreshment": {
            "afterHours": f64_in(&refreshment, "afterHours", 4.0, 0.0, f64::MAX),
            "amount": null_or_f64(&refreshment, "amount"),
        },
        "multiDayAfterDays": i64_in(raw, "multiDayAfterDays", 2, 1, i64::MAX),
        "householdRates": arr_or(raw, "householdRates", json!([])),
        "courseAllowances": arr_or(raw, "courseAllowances", json!([])),
        "dutyOfficerReportPaid": bool_or(raw, "dutyOfficerReportPaid", true),
        "maxPerService": null_or_f64(raw, "maxPerService"),
        "maxPerDay": null_or_f64(raw, "maxPerDay"),
        "functionAllowances": arr_or(raw, "functionAllowances", json!([])),
        "factualApproval": bool_or(raw, "factualApproval", false),
        "functionSplit": enum_or(raw, "functionSplit", &["holder-at-year-end", "by-months"], "by-months"),
        "taxFreePerYear": f64_or(raw, "taxFreePerYear", 3000.0),
        "taxFreePerMonth": f64_or(raw, "taxFreePerMonth", 250.0),
        "transferPurpose": transfer_purpose,
        "exportProfiles": arr_or(raw, "exportProfiles", default_payout_export_profiles()),
        "payer": {
            "name": str_or(&payer, "name", ""),
            "iban": str_or(&payer, "iban", ""),
            "bic": str_or(&payer, "bic", ""),
        },
    })
}

fn promotions(raw: &Value) -> Value {
    let mut eligible = arr_or(raw, "eligibleStatuses", json!(["active", "probation"]));
    if eligible.as_array().map(|a| a.is_empty()).unwrap_or(true) {
        eligible = json!(["active", "probation"]);
    }
    let certificate_text = raw
        .get("certificateText")
        .and_then(Value::as_str)
        .unwrap_or(CERT_TEXT)
        .to_string();
    json!({
        "rules": arr_or(raw, "rules", json!([])),
        "previewMonths": i64_in(raw, "previewMonths", 3, 0, 24),
        "eligibleStatuses": eligible,
        "certificateText": certificate_text,
        "certificatePlace": str_or(raw, "certificatePlace", ""),
        "certificateSigner": str_or(raw, "certificateSigner", ""),
    })
}

fn cost_recovery(raw: &Value) -> Value {
    let reminder = raw.get("reminder").cloned().unwrap_or(json!({}));
    let vehicle_rounding = match raw.get("vehicleRounding") {
        Some(Value::Null) | None => Value::Null,
        Some(v) => v
            .as_str()
            .filter(|s| matches!(*s, "started-half-hour" | "half-then-hour" | "started-hour"))
            .map(|s| json!(s))
            .unwrap_or(Value::Null),
    };
    let reasoning = raw
        .get("reasoning")
        .and_then(Value::as_str)
        .unwrap_or(COST_REASONING)
        .to_string();
    let mut reminder_title = str_or(&reminder, "title", "Zahlungserinnerung");
    if reminder_title.is_empty() {
        reminder_title = "Zahlungserinnerung".into();
    }
    let reminder_text = reminder
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or(COST_REMINDER_TEXT)
        .to_string();
    json!({
        "offenses": arr_or(raw, "offenses", json!([])),
        "chargeableReasons": normalize_chargeable_reasons(raw),
        "vehicleRates": arr_or(raw, "vehicleRates", json!([])),
        "personnelRates": arr_or(raw, "personnelRates", json!([])),
        "materials": arr_or(raw, "materials", json!([])),
        "flatRates": arr_or(raw, "flatRates", json!([])),
        "rounding": enum_or(raw, "rounding", &["started-half-hour", "half-then-hour", "started-hour"], "half-then-hour"),
        "vehicleRounding": vehicle_rounding,
        "chargeStandby": bool_or(raw, "chargeStandby", false),
        "guests": enum_or(raw, "guests", &["none", "volunteer"], "none"),
        "authority": str_or(raw, "authority", ""),
        "authorityAddress": str_or(raw, "authorityAddress", ""),
        "statute": str_or(raw, "statute", ""),
        "defaultLegalBasis": str_or(raw, "defaultLegalBasis", ""),
        "regulation": str_or(raw, "regulation", ""),
        "jointLiability": str_or(raw, "jointLiability", ""),
        "bankAccount": str_or(raw, "bankAccount", ""),
        "budgetAccount": str_or(raw, "budgetAccount", ""),
        "dueDays": i64_in(raw, "dueDays", 30, 1, 180),
        "cashReferenceRequired": bool_or(raw, "cashReferenceRequired", false),
        "fourEyes": bool_or(raw, "fourEyes", false),
        "exportProfiles": cost_recovery_export_profiles(raw),
        "signer": str_or(raw, "signer", ""),
        "reasoning": reasoning,
        "remedy": str_or(raw, "remedy", ""),
        "reminder": {
            "title": reminder_title,
            "text": reminder_text,
            "days": i64_in(&reminder, "days", 14, 1, 90),
        },
    })
}

fn fitness_rule(raw: &Value) -> Value {
    let examination_interval = match raw.get("examinationInterval") {
        Some(Value::String(s)) if s == "by-age" => json!("by-age"),
        Some(Value::Number(n)) if matches!(n.as_u64(), Some(1 | 2 | 3)) => json!(n.as_u64().unwrap()),
        _ => json!("by-age"),
    };
    json!({
        "examination": bool_or(raw, "examination", true),
        "briefing": bool_or(raw, "briefing", true),
        "stressExercise": bool_or(raw, "stressExercise", true),
        "exercise": bool_or(raw, "exercise", true),
        "chemicalSuit": bool_or(raw, "chemicalSuit", true),
        "window": enum_or(raw, "window", &["twelve-months", "calendar-year"], "twelve-months"),
        "minKilojoules": i64_in(raw, "minKilojoules", 80, 0, i64::MAX),
        "minKilojoulesFrom50": i64_in(raw, "minKilojoulesFrom50", 60, 0, i64::MAX),
        "minimumAge": i64_in(raw, "minimumAge", 18, 0, 99),
        "olderFromAge": i64_in(raw, "olderFromAge", 50, 0, 99),
        "examinationMonths": i64_in(raw, "examinationMonths", 36, 1, 120),
        "examinationMonthsOlder": i64_in(raw, "examinationMonthsOlder", 12, 1, 120),
        "examinationMonthsOlderLight": i64_in(raw, "examinationMonthsOlderLight", 24, 1, 120),
        "trackKilojoules": null_or_i64(raw, "trackKilojoules", 0, 1000),
        "trackMinutes": null_or_i64(raw, "trackMinutes", 0, 1440),
        "examinationInterval": examination_interval,
        "incidentReplacesExercise": bool_or(raw, "incidentReplacesExercise", true),
        "leadDays": i64_in(raw, "leadDays", 60, 0, 365),
    })
}

fn info_terminal(raw: &Value) -> Value {
    let open_end = i64_in(raw, "openEndHours", 6, 1, 48);
    let mut max_alarm = i64_in(raw, "maxAlarmAgeHours", 6, 1, 48);
    if max_alarm > open_end {
        max_alarm = open_end;
    }
    json!({
        "afterEndMinutes": i64_in(raw, "afterEndMinutes", 60, 0, 24 * 60),
        "openEndHours": open_end,
        "maxAlarmAgeHours": max_alarm,
        "idleSeconds": i64_in(raw, "idleSeconds", 60, 15, 600),
        "notSeenWarningDays": i64_in(raw, "notSeenWarningDays", 30, 1, 365),
    })
}

fn privacy_contacts(raw: &Value) -> Value {
    /// One party with exactly the keys of its Zod object (unknown keys are dropped, missing ones get the default).
    fn party(raw: Option<&Value>, fields: &[(&str, &str)]) -> Value {
        let stored = raw.and_then(Value::as_object).cloned().unwrap_or_default();
        let mut map = Map::new();
        for (key, default) in fields {
            let value = match stored.get(*key) {
                Some(Value::String(s)) => s.trim().to_string(),
                _ => (*default).to_string(),
            };
            map.insert((*key).to_string(), json!(value));
        }
        Value::Object(map)
    }
    json!({
        "controller": party(raw.get("controller"), &[("name", ""), ("address", ""), ("representedBy", "")]),
        "dpo": party(raw.get("dpo"), &[("name", ""), ("address", ""), ("email", ""), ("phone", "")]),
        "authority": party(raw.get("authority"), &[("name", DEFAULT_AUTHORITY), ("address", ""), ("website", "")]),
    })
}

fn privacy_texts(raw: &Value) -> Value {
    let mut out = Map::new();
    for key in TEXT_KEYS {
        out.insert((*key).into(), normalize_text_block(raw.get(*key), key));
    }
    Value::Object(out)
}

fn normalize_text_block(raw: Option<&Value>, key: &str) -> Value {
    let mut map = raw.and_then(Value::as_object).cloned().unwrap_or_default();
    let tmpl = privacy_text_template(key);
    if !map.contains_key("text") {
        map.insert("text".to_string(), tmpl);
    } else if let Some(text) = map.get_mut("text").and_then(Value::as_object_mut) {
        text.entry("de".to_string())
            .or_insert_with(|| privacy_text_template(key)["de"].clone());
        text.entry("en".to_string())
            .or_insert_with(|| privacy_text_template(key)["en"].clone());
    }
    map.entry("version".to_string()).or_insert(json!(1));
    for field in ["changedAt", "changedBy", "reviewedAt", "reviewedBy"] {
        map.entry(field.to_string()).or_insert(Value::Null);
    }
    Value::Object(map)
}

fn privacy_text_template(key: &str) -> Value {
    let (de, en) = match key {
        "noticeIntro" => (
            "[Vorlage] Die {brigade} verwaltet mit der Anwendung f.orga die Daten ihrer Mitglieder: Personalakte, Einsätze, Dienste, Ausbildung, Atemschutz, Entschädigung und Ausrüstung. Dieser Hinweis informiert nach Art. 13 und Art. 14 DSGVO (Informationspflicht), wer verantwortlich ist, welche Daten wofür verarbeitet werden, wie lange sie gespeichert bleiben und welche Rechte Sie haben.",
            "[Template] The {brigade} manages the data of its members with the application f.orga: personnel file, incidents, duty sessions, training, breathing protection, compensation and equipment. Following Art. 13 and Art. 14 GDPR (information to be provided), this notice says who is responsible, which data are processed for which purpose, how long they are kept and which rights you have.",
        ),
        "noticeProcessing" => (
            "[Vorlage]\n- Personalverwaltung der Feuerwehr: Stammdaten, Kontakt, Mitgliedschaft, Laufbahn, Qualifikationen\n- Einsatzdokumentation: Einsatzzeiten, Funktion, Fahrzeug, Atemschutz\n- Dienstbetrieb und Ausbildung: Anwesenheit, Entschuldigungen\n- Atemschutzüberwachung: Nachweise und Eignungsuntersuchungen (Gesundheitsdaten)\n- Entschädigung: Posten, Auszahlungen, Bankverbindung\n- Benutzerkonten und Protokolle: Anmeldungen, Änderungen\n\nRechtsgrundlagen: [von der Gemeinde einzutragen]\nEmpfänger: [z. B. Gemeindeverwaltung bzw. Kämmerei für die Entschädigung]\nSpeicherdauer: nach dem Aufbewahrungsplan der Feuerwehr [Fristen einzutragen]",
            "[Template]\n- Personnel administration of the fire brigade: master data, contact, membership, career, qualifications\n- Incident documentation: times, function, vehicle, breathing protection\n- Duty sessions and training: attendance, excuses\n- Breathing protection: records and medical examinations (health data)\n- Compensation: items, payouts, bank account\n- User accounts and logs: sign-ins, changes\n\nLegal bases: [to be entered by the municipality]\nRecipients: [e.g. municipal administration or treasury for the compensation]\nStorage period: according to the retention plan of the fire brigade [periods to be entered]",
        ),
        "rights" => (
            "[Vorlage] Sie haben das Recht auf Auskunft (Art. 15 DSGVO), Berichtigung (Art. 16), Löschung (Art. 17), Einschränkung der Verarbeitung (Art. 18) und Widerspruch (Art. 21) sowie auf Widerruf einer Einwilligung (Art. 7 Abs. 3). Mitglieder mit Benutzerkonto stellen Anfragen in f.orga unter „Mein Bereich“, alle anderen beim Kommandanten oder beim Datenschutzbeauftragten.",
            "[Template] You have the right of access (Art. 15 GDPR), to rectification (Art. 16), to erasure (Art. 17), to restriction of processing (Art. 18) and to object (Art. 21), and to withdraw a consent (Art. 7(3)). Members with a user account make requests in f.orga under “My area”, everybody else with the commander or the data protection officer.",
        ),
        "automatedDecisions" => (
            "[Vorlage] Eine automatisierte Entscheidung im Einzelfall einschließlich Profiling (Art. 22 DSGVO) findet nicht statt. Ampeln, Fristen und Vorschläge in f.orga (z. B. zur Beförderung) sind Entscheidungshilfen; es entscheiden die zuständigen Personen.",
            "[Template] There is no automated individual decision-making, including profiling (Art. 22 GDPR). Traffic lights, deadlines and suggestions in f.orga (e.g. for promotions) support decisions; the responsible persons decide.",
        ),
        "thirdCountry" => (
            "[Vorlage] Die Daten werden nicht in ein Drittland oder an eine internationale Organisation übermittelt.",
            "[Template] The data are not transferred to a third country or to an international organisation.",
        ),
        "firstLogin" => (
            "[Vorlage] f.orga speichert Daten der Mitglieder der {brigade}, darunter Ihre eigenen. Wofür, wie lange und welche Rechte Sie haben, steht im Datenschutzhinweis.\n\n- Nutzen Sie die Daten nur für Ihre Aufgabe in der Feuerwehr.\n- Geben Sie Listen und Ausdrucke nicht weiter und vernichten Sie sie nach Gebrauch.\n- Tragen Sie in Bemerkungen keine Gesundheitsangaben ein.",
            "[Template] f.orga stores data of the members of the {brigade}, including your own. What for, how long and which rights you have is explained in the privacy notice.\n\n- Use the data only for your task in the fire brigade.\n- Do not pass on lists and printouts and destroy them after use.\n- Do not enter health details in notes.",
        ),
        "accessReportIntro" => (
            "[Vorlage] Sie haben am {receivedOn} Auskunft über die zu Ihrer Person gespeicherten Daten verlangt. Auf den folgenden Seiten finden Sie alle Daten, die die {brigade} in f.orga zu Ihnen speichert, und die Angaben nach Art. 15 Abs. 1 DSGVO.",
            "[Template] On {receivedOn} you requested access to the personal data stored about you. The following pages list all data the {brigade} stores about you in f.orga and the information under Art. 15(1) GDPR.",
        ),
        "replyAccess" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nSie haben am {receivedOn} Auskunft nach Art. 15 DSGVO verlangt. Die Auskunft liegt diesem Schreiben bei bzw. steht für Sie in f.orga unter „Mein Bereich“ bereit.\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nOn {receivedOn} you requested access under Art. 15 GDPR. The information is enclosed with this letter or available for you in f.orga under “My area”.\n\nKind regards",
        ),
        "replyRectification" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nSie haben am {receivedOn} die Berichtigung Ihrer Daten verlangt (Art. 16 DSGVO). Wir haben die Angaben berichtigt [bzw.: Begründung, warum nicht]. Empfänger, denen die Daten offengelegt wurden, haben wir unterrichtet (Art. 19 DSGVO).\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nOn {receivedOn} you requested the rectification of your data (Art. 16 GDPR). We have rectified the data [or: reason why not]. We have informed recipients to whom the data were disclosed (Art. 19 GDPR).\n\nKind regards",
        ),
        "replyErasure" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nSie haben am {receivedOn} die Löschung Ihrer Daten verlangt (Art. 17 DSGVO). [Ergebnis der Prüfung: gelöschte Daten; Daten, die aufzubewahren sind, mit Grund und Frist.]\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nOn {receivedOn} you requested the erasure of your data (Art. 17 GDPR). [Result of the review: erased data; data that have to be kept, with reason and period.]\n\nKind regards",
        ),
        "replyRestriction" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nSie haben am {receivedOn} die Einschränkung der Verarbeitung Ihrer Daten verlangt (Art. 18 DSGVO). Die Verarbeitung ist eingeschränkt [bis …]. Wir unterrichten Sie, bevor die Einschränkung aufgehoben wird.\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nOn {receivedOn} you requested the restriction of processing of your data (Art. 18 GDPR). The processing is restricted [until …]. We will inform you before the restriction is lifted.\n\nKind regards",
        ),
        "replyObjection" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nSie haben am {receivedOn} Widerspruch gegen die Verarbeitung Ihrer Daten eingelegt (Art. 21 DSGVO), Bezug: {activity}. [Ergebnis der Abwägung mit Begründung.]\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nOn {receivedOn} you objected to the processing of your data (Art. 21 GDPR), regarding: {activity}. [Result of the assessment with reasons.]\n\nKind regards",
        ),
        "replyConsentWithdrawal" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nSie haben am {receivedOn} Ihre Einwilligung widerrufen (Art. 7 Abs. 3 DSGVO). Die Einwilligung gilt ab diesem Tag nicht mehr.\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nOn {receivedOn} you withdrew your consent (Art. 7(3) GDPR). The consent no longer applies from that day.\n\nKind regards",
        ),
        "replyRejection" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nIhre Anfrage vom {receivedOn} ({kind}) können wir nicht erfüllen. Begründung: {reason}\n\nSie können sich bei der Aufsichtsbehörde beschweren: {authority}.\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nWe cannot comply with your request of {receivedOn} ({kind}). Reason: {reason}\n\nYou can lodge a complaint with the supervisory authority: {authority}.\n\nKind regards",
        ),
        "replyExtension" => (
            "[Vorlage] Sehr geehrte(r) {name},\n\nIhre Anfrage vom {receivedOn} ({kind}) beantworten wir bis zum {extendedUntil}. Die Frist verlängert sich nach Art. 12 Abs. 3 DSGVO. Grund: {reason}\n\nMit freundlichen Grüßen",
            "[Template] Dear {name},\n\nWe will answer your request of {receivedOn} ({kind}) by {extendedUntil}. The period is extended under Art. 12(3) GDPR. Reason: {reason}\n\nKind regards",
        ),
        _ => ("", ""),
    };
    json!({ "de": de, "en": en })
}

fn bool_or(raw: &Value, key: &str, default: bool) -> bool {
    raw.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn str_or(raw: &Value, key: &str, default: &str) -> String {
    raw.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_string)
        .unwrap_or_else(|| default.to_string())
}

fn i64_in(raw: &Value, key: &str, default: i64, min: i64, max: i64) -> i64 {
    raw.get(key)
        .and_then(Value::as_i64)
        .filter(|n| (min..=max).contains(n))
        .unwrap_or(default)
}

fn f64_or(raw: &Value, key: &str, default: f64) -> f64 {
    raw.get(key).and_then(Value::as_f64).filter(|n| n.is_finite() && *n >= 0.0).unwrap_or(default)
}

fn f64_in(raw: &Value, key: &str, default: f64, min: f64, max: f64) -> f64 {
    raw.get(key)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= min && *n <= max)
        .unwrap_or(default)
}

fn null_or_f64(raw: &Value, key: &str) -> Value {
    match raw.get(key) {
        Some(Value::Null) | None => Value::Null,
        Some(v) => v.as_f64().filter(|n| n.is_finite() && *n >= 0.0).map(|n| json!(n)).unwrap_or(Value::Null),
    }
}

fn null_or_u64(raw: &Value, key: &str) -> Value {
    match raw.get(key) {
        Some(Value::Null) | None => Value::Null,
        Some(v) => v.as_u64().map(|n| json!(n)).unwrap_or(Value::Null),
    }
}

fn null_or_i64(raw: &Value, key: &str, min: i64, max: i64) -> Value {
    match raw.get(key) {
        Some(Value::Null) | None => Value::Null,
        Some(v) => v
            .as_i64()
            .filter(|n| (min..=max).contains(n))
            .map(|n| json!(n))
            .unwrap_or(Value::Null),
    }
}

fn arr_or(raw: &Value, key: &str, default: Value) -> Value {
    match raw.get(key) {
        Some(Value::Array(_)) => raw.get(key).cloned().unwrap(),
        _ => default,
    }
}

fn obj_or(raw: &Value, key: &str, default: Value) -> Value {
    match raw.get(key) {
        Some(Value::Object(_)) => raw.get(key).cloned().unwrap(),
        _ => default,
    }
}

fn enum_or(raw: &Value, key: &str, allowed: &[&str], default: &str) -> String {
    raw.get(key)
        .and_then(Value::as_str)
        .filter(|s| allowed.contains(s))
        .unwrap_or(default)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_smtp_gets_defaults() {
        let v = apply("smtp", None).unwrap();
        assert_eq!(v["port"], 587);
        assert_eq!(v["starttls"], true);
        assert_eq!(v["host"], "");
        assert!(v.get("password").is_none());
    }

    #[test]
    fn brigade_without_name_is_null() {
        assert!(apply("brigade", None).is_none());
        assert!(apply("brigade", Some(&json!({ "city": "X" }))).is_none());
        let v = apply("brigade", Some(&json!({ "name": "FF" }))).unwrap();
        assert_eq!(v["name"], "FF");
        assert_eq!(v["street"], "");
        assert_eq!(v["population"], Value::Null);
    }

    #[test]
    fn security_mfa_defaults_false() {
        let v = apply("security", None).unwrap();
        assert_eq!(v["mfaEnabled"], false);
        assert_eq!(v["allowRemember"], true);
        assert_eq!(v["personalTokensRequireStepUp"], false);
        assert_eq!(v["idleMinutesPrivileged"], 60);
        let on = apply("security", Some(&json!({ "mfaEnabled": true }))).unwrap();
        assert_eq!(on["mfaEnabled"], true);
    }

    #[test]
    fn out_of_range_falls_back() {
        let v = apply("reminders", Some(&json!({ "weekday": 9, "hour": 3, "enabled": false }))).unwrap();
        assert_eq!(v["weekday"], 1);
        assert_eq!(v["hour"], 3);
        assert_eq!(v["enabled"], false);
    }

    #[test]
    fn equipment_and_training_defaults() {
        let e = apply("equipment.settings", Some(&json!({ "inspectionLeadDays": 10 }))).unwrap();
        assert_eq!(e["inspectionLeadDays"], 10);
        assert_eq!(e["expiryLeadDays"], 60);
        let t = apply("training.general", None).unwrap();
        assert_eq!(t["checkInBeforeMinutes"], 30);
        assert_eq!(t["feedToken"], "");
    }

    #[test]
    fn privacy_texts_fill_templates() {
        let v = apply("privacy.texts", None).unwrap();
        assert!(v["noticeIntro"]["text"]["de"].as_str().unwrap().contains("Vorlage"));
        assert_eq!(v["noticeIntro"]["version"], 1);
        assert_eq!(v["noticeIntro"]["reviewedAt"], Value::Null);
    }

    #[test]
    fn known_sections_cover_nest_maps() {
        assert!(is_known_section("compensation.general"));
        assert!(is_known_section("respiratory-protection.rule"));
        assert!(!is_known_section("backup.general"));
        assert!(!is_known_section("nope"));
    }

    #[test]
    fn put_parse_rejects_out_of_range_and_fills_defaults() {
        let err = parse("reminders", &json!({ "weekday": 9 })).unwrap_err();
        assert_eq!(err[0]["path"], "weekday");
        let ok = parse("reminders", &json!({ "enabled": false })).unwrap();
        assert_eq!(ok["enabled"], false);
        assert_eq!(ok["weekday"], 1);
        assert_eq!(ok["hour"], 7);
    }

    #[test]
    fn put_parse_security_mfa_defaults_false() {
        let v = parse("security", &json!({})).unwrap();
        assert_eq!(v["mfaEnabled"], false);
        assert_eq!(v["idleMinutesPrivileged"], 60);
    }

    #[test]
    fn put_parse_brigade_requires_name_and_keeps_smtp_password() {
        assert!(parse("brigade", &json!({ "city": "X" })).is_err());
        let smtp = parse("smtp", &json!({ "host": "mail.example", "password": "secret" })).unwrap();
        assert_eq!(smtp["host"], "mail.example");
        assert_eq!(smtp["password"], "secret");
        assert_eq!(smtp["port"], 587);
    }

    #[test]
    fn put_parse_info_terminal_refine() {
        let err = parse(
            "info-terminal.general",
            &json!({ "maxAlarmAgeHours": 12, "openEndHours": 6 }),
        )
        .unwrap_err();
        assert_eq!(err[0]["path"], "maxAlarmAgeHours");
    }

    #[test]
    fn put_parse_rejects_nested_rate_and_allowance_elements() {
        let err = parse(
            "incidents.general",
            &json!({
                "rates": [{ "kind": "nope", "amount": -1, "validFrom": "not-a-date" }],
                "allowances": [{ "key": "BAD", "name": { "de": "" }, "amount": 1 }],
            }),
        )
        .unwrap_err();
        let paths: Vec<_> = err.iter().filter_map(|i| i["path"].as_str()).collect();
        assert!(paths.iter().any(|p| p.starts_with("rates.0.")));
        assert!(paths.iter().any(|p| p.starts_with("allowances.0.")));
    }

    #[test]
    fn cost_recovery_settings_without_chargeable_reasons_get_the_default_list() {
        let v = apply("cost-recovery.general", Some(&json!({ "rounding": "started-hour" }))).unwrap();
        let list = v["chargeableReasons"].as_array().unwrap();
        assert_eq!(list.len(), 8);
        assert!(list.iter().all(|e| e["de"].is_string() && e["en"].is_string()));
        let own = apply(
            "cost-recovery.general",
            Some(&json!({ "chargeableReasons": [] })),
        )
        .unwrap();
        assert_eq!(own["chargeableReasons"], json!([]));
    }

    #[test]
    fn default_chargeable_reasons_are_pinned() {
        // Pinned in modules/cost-recovery/cost-recovery-contracts/src/lib/cost-recovery.spec.ts as well: both lists must stay equal.
        let expected = [
            ("Täuschungsalarm / unbegründeter Alarm einer Brandmeldeanlage", "Deceptive alarm / unfounded alarm of a fire alarm system"),
            ("Fehlalarm durch technischen Defekt einer Brandmeldeanlage", "False alarm caused by a technical defect of a fire alarm system"),
            ("Verursacher bekannt (z. B. Verkehrsunfall, Ölspur)", "Responsible party known (e.g. traffic accident, oil trace)"),
            ("Fahrzeugbrand durch Verschulden des Halters", "Vehicle fire caused by the fault of the keeper"),
            ("Brandsicherheitswache", "Fire watch"),
            ("Einsatz nach vorsätzlich oder grob fahrlässig verursachter Gefahr", "Operation after a danger caused intentionally or by gross negligence"),
            ("Hilfeleistung im Gefahrgutfall", "Assistance in a hazardous materials incident"),
            ("Missbräuchlich ausgelöster Alarm", "Alarm triggered improperly"),
        ];
        let want: Vec<Value> = expected.iter().map(|(de, en)| json!({ "de": de, "en": en })).collect();
        assert_eq!(default_chargeable_reasons(), Value::Array(want));
    }

    #[test]
    fn chargeable_reasons_are_trimmed_and_cleaned() {
        let v = parse(
            "cost-recovery.general",
            &json!({ "chargeableReasons": [{ "de": "  Grund \n", "en": " Reason ", "extra": 1 }] }),
        )
        .unwrap();
        assert_eq!(v["chargeableReasons"], json!([{ "de": "Grund", "en": "Reason" }]));
        let v = apply(
            "cost-recovery.general",
            Some(&json!({ "chargeableReasons": [{ "de": " a ", "en": "b ", "x": true }] })),
        )
        .unwrap();
        assert_eq!(v["chargeableReasons"], json!([{ "de": "a", "en": "b" }]));
    }

    #[test]
    fn chargeable_reason_length_is_checked_after_trimming() {
        let ok = format!("  {}  ", "x".repeat(200));
        assert!(parse("cost-recovery.general", &json!({ "chargeableReasons": [{ "de": ok, "en": "ok" }] })).is_ok());
        let too_long = format!("  {}  ", "x".repeat(201));
        let err = parse("cost-recovery.general", &json!({ "chargeableReasons": [{ "de": too_long, "en": "ok" }] })).unwrap_err();
        assert_eq!(err[0]["path"], "chargeableReasons.0.de");
        let blank = parse("cost-recovery.general", &json!({ "chargeableReasons": [{ "de": "   ", "en": "ok" }] })).unwrap_err();
        assert_eq!(blank[0]["path"], "chargeableReasons.0.de");
    }

    #[test]
    fn chargeable_reasons_are_bounded() {
        let ok = parse(
            "cost-recovery.general",
            &json!({ "chargeableReasons": [{ "de": "Grund", "en": "Reason" }] }),
        )
        .unwrap();
        assert_eq!(ok["chargeableReasons"][0]["en"], "Reason");

        let many: Vec<Value> = (0..31).map(|i| json!({ "de": format!("g{i}"), "en": format!("r{i}") })).collect();
        let err = parse("cost-recovery.general", &json!({ "chargeableReasons": many })).unwrap_err();
        assert_eq!(err[0]["path"], "chargeableReasons");

        let long = "x".repeat(201);
        let err = parse(
            "cost-recovery.general",
            &json!({ "chargeableReasons": [{ "de": long, "en": "ok" }, { "de": "", "en": "ok" }] }),
        )
        .unwrap_err();
        let paths: Vec<_> = err.iter().filter_map(|i| i["path"].as_str()).collect();
        assert!(paths.contains(&"chargeableReasons.0.de"));
        assert!(paths.contains(&"chargeableReasons.1.de"));
    }

    #[test]
    fn put_parse_accepts_valid_nested_rate_and_duty_kind() {
        let ok = parse(
            "incidents.general",
            &json!({
                "rates": [{ "kind": "incident", "amount": 15, "validFrom": "2026-01-01" }],
                "allowances": [{
                    "key": "dirt",
                    "name": { "de": "Schmutzzulage", "en": "Dirt allowance" },
                    "amount": 5
                }],
            }),
        )
        .unwrap();
        assert_eq!(ok["rates"][0]["kind"], "incident");

        let duty = parse(
            "duty-officer.general",
            &json!({
                "dutyKinds": [{
                    "key": "duty-officer",
                    "name": { "de": "EvD", "en": "Duty officer" },
                    "unit": "full-day",
                    "rates": [{ "amountPerDay": 10, "validFrom": "2026-01-01" }]
                }]
            }),
        )
        .unwrap();
        assert_eq!(duty["dutyKinds"][0]["key"], "duty-officer");
    }

    #[test]
    fn put_parse_rejects_bad_duty_kind_and_cost_recovery_elements() {
        let err = parse(
            "duty-officer.general",
            &json!({ "dutyKinds": [{ "key": "!", "name": "x" }] }),
        )
        .unwrap_err();
        assert!(err.iter().any(|i| i["path"] == "dutyKinds.0.key"));

        let err = parse(
            "cost-recovery.general",
            &json!({
                "offenses": [{ "key": "intent", "name": { "de": "A", "en": "B" } }],
                "vehicleRates": [{ "category": "", "validFrom": "2024-01-01", "amount": 1 }],
            }),
        )
        .unwrap_err();
        let paths: Vec<_> = err.iter().filter_map(|i| i["path"].as_str()).collect();
        assert!(paths.iter().any(|p| *p == "offenses.0.legalBasis"));
        assert!(paths.iter().any(|p| p.starts_with("vehicleRates.0.")));
    }
}

/// Nest `RetentionRule`: years 1–100 or null, a known action, `offer-archive` needs `afterDecision`.
fn validate_retention(raw: &Value, issues: &mut Vec<Value>) {
    expect_object(raw, "retention", issues);
    let Some(rules) = raw.get("retention").and_then(Value::as_object) else { return };
    for (key, rule) in rules {
        let path = format!("retention.{key}");
        let Some(rule) = rule.as_object() else {
            issues.push(issue(&path, "invalid_type", "Invalid input: expected object"));
            continue;
        };
        if let Some(years) = rule.get("years").filter(|v| !v.is_null()) {
            match years.as_i64() {
                Some(y) if (1..=100).contains(&y) => {}
                _ => issues.push(issue(&format!("{path}.years"), "invalid_value", "Expected a whole number between 1 and 100")),
            }
        }
        let action = rule.get("action").and_then(Value::as_str).unwrap_or("none");
        if !["offer-archive", "anonymize", "delete", "none"].contains(&action) {
            issues.push(issue(&format!("{path}.action"), "invalid_value", "Invalid option"));
        }
        let after = rule.get("afterDecision").filter(|v| !v.is_null());
        if let Some(after) = after {
            if !after.as_str().is_some_and(|a| ["anonymize", "delete"].contains(&a)) {
                issues.push(issue(&format!("{path}.afterDecision"), "invalid_value", "Invalid option"));
            }
        }
        if action == "offer-archive" && after.is_none() {
            issues.push(issue(&format!("{path}.afterDecision"), "custom", "After the decision required"));
        }
    }
}
