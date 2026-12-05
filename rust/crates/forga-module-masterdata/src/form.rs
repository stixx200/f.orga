//! Request body reader for the write APIs: mirrors the Zod schemas of `masterdata-contracts` (defaults, trimming,
//! nullable fields) and answers `400 validation.failed` with `issues` `[{ path, code, message }]` like Nest `ZodPipe`.

use chrono::NaiveDate;
use forga_core::error::{validation_failed, ApiResult};
use serde_json::{json, Map, Value};
use uuid::Uuid;

pub struct Form<'a> {
    object: &'a Map<String, Value>,
    prefix: String,
    issues: Vec<Value>,
}

fn issue(path: &str, code: &str, message: &str) -> Value {
    json!({ "path": path, "code": code, "message": message })
}

/// Opens a request body; anything but an object is `validation.failed`.
pub fn open(body: &Value) -> ApiResult<Form<'_>> {
    match body.as_object() {
        Some(object) => Ok(Form { object, prefix: String::new(), issues: vec![] }),
        None => Err(validation_failed(json!([issue("", "invalid_type", "Invalid input: expected object")]))),
    }
}

/// Like `open`, with the issue paths below `prefix` (e.g. `attributes.`).
pub fn open_at<'a>(body: &'a Value, prefix: &str) -> ApiResult<Form<'a>> {
    match body.as_object() {
        Some(object) => Ok(Form { object, prefix: prefix.to_string(), issues: vec![] }),
        None => Err(validation_failed(json!([issue(prefix, "invalid_type", "Invalid input: expected object")]))),
    }
}

pub fn is_iso_date(value: &str) -> bool {
    value.len() == 10 && NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
}

/// `a@b.c` shape of `z.email()`.
pub fn is_email(value: &str) -> bool {
    let Some((local, domain)) = value.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !value.contains(char::is_whitespace)
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains("..")
}

impl<'a> Form<'a> {
    fn path(&self, key: &str) -> String {
        if self.prefix.is_empty() {
            key.to_string()
        } else {
            format!("{}.{key}", self.prefix)
        }
    }

    pub fn fail(&mut self, key: &str, code: &str, message: &str) {
        let path = self.path(key);
        self.issues.push(issue(&path, code, message));
    }

    pub fn has_key(&self, key: &str) -> bool {
        self.object.contains_key(key)
    }

    /// Raw value; `None` for absent keys (JSON `null` is `Some(Null)`).
    pub fn raw(&self, key: &str) -> Option<&'a Value> {
        self.object.get(key)
    }

    /// Finishes reading: `Err(validation.failed)` if any field was invalid.
    pub fn done(self) -> ApiResult<()> {
        if self.issues.is_empty() {
            Ok(())
        } else {
            Err(validation_failed(Value::Array(self.issues)))
        }
    }

    /// Child object (`employer`, `bank`); `Ok(None)` if absent, issue if not an object.
    pub fn child(&mut self, key: &str) -> Option<Form<'a>> {
        match self.object.get(key) {
            None => None,
            Some(Value::Object(object)) => Some(Form { object, prefix: self.path(key), issues: vec![] }),
            Some(_) => {
                self.fail(key, "invalid_type", "Invalid input: expected object");
                None
            }
        }
    }

    /// Like [`Form::child`] for `z.object(...).nullable()`: `null` and a missing key both mean "none".
    pub fn nullable_child(&mut self, key: &str) -> Option<Form<'a>> {
        if matches!(self.object.get(key), Some(Value::Null)) {
            return None;
        }
        self.child(key)
    }

    /// Takes the issues of a child form.
    pub fn absorb(&mut self, child: Form<'_>) {
        self.issues.extend(child.issues);
    }

    /// `z.string().trim()` with a default; `min1` = `.min(1)`.
    pub fn string(&mut self, key: &str, default: Option<&str>, min1: bool) -> String {
        match self.object.get(key) {
            None => match default {
                Some(d) => d.to_string(),
                None => {
                    self.fail(key, "invalid_type", "Invalid input: expected string, received undefined");
                    String::new()
                }
            },
            Some(Value::String(s)) => {
                let s = s.trim().to_string();
                if min1 && s.is_empty() {
                    self.fail(key, "too_small", "Too small: expected string to have >=1 characters");
                }
                s
            }
            Some(_) => {
                self.fail(key, "invalid_type", "Invalid input: expected string");
                String::new()
            }
        }
    }

    /// `z.string().min(1)` without trimming (required).
    pub fn string_raw(&mut self, key: &str) -> String {
        match self.object.get(key) {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(Value::String(_)) => {
                self.fail(key, "too_small", "Too small: expected string to have >=1 characters");
                String::new()
            }
            None => {
                self.fail(key, "invalid_type", "Invalid input: expected string, received undefined");
                String::new()
            }
            Some(_) => {
                self.fail(key, "invalid_type", "Invalid input: expected string");
                String::new()
            }
        }
    }

    /// `z.string().nullable().default(null)` without trimming.
    pub fn opt_string_raw(&mut self, key: &str) -> Option<String> {
        match self.object.get(key) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => {
                self.fail(key, "invalid_type", "Invalid input: expected string");
                None
            }
        }
    }

    /// `z.string()` without trimming (free text).
    pub fn text(&mut self, key: &str, default: &str) -> String {
        match self.object.get(key) {
            None => default.to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => {
                self.fail(key, "invalid_type", "Invalid input: expected string");
                String::new()
            }
        }
    }

    /// `z.string().trim().nullable().default(null)`.
    pub fn opt_string(&mut self, key: &str) -> Option<String> {
        match self.object.get(key) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.trim().to_string()),
            Some(_) => {
                self.fail(key, "invalid_type", "Invalid input: expected string");
                None
            }
        }
    }

    pub fn boolean(&mut self, key: &str, default: bool) -> bool {
        match self.object.get(key) {
            None => default,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                self.fail(key, "invalid_type", "Invalid input: expected boolean");
                default
            }
        }
    }

    /// `z.boolean().nullable().default(null)`.
    pub fn opt_boolean(&mut self, key: &str) -> Option<bool> {
        match self.object.get(key) {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => {
                self.fail(key, "invalid_type", "Invalid input: expected boolean");
                None
            }
        }
    }

    /// `z.number().int().min(min).max(max).nullable().default(null)`.
    pub fn opt_int(&mut self, key: &str, min: i64, max: i64) -> Option<i32> {
        match self.object.get(key) {
            None | Some(Value::Null) => None,
            Some(value) => self.int_value(key, value, min, max),
        }
    }

    /// `z.number().int().min(min).max(max).default(default)`.
    pub fn int(&mut self, key: &str, default: i32, min: i64, max: i64) -> i32 {
        match self.object.get(key) {
            None => default,
            Some(value) => self.int_value(key, value, min, max).unwrap_or(default),
        }
    }

    fn int_value(&mut self, key: &str, value: &Value, min: i64, max: i64) -> Option<i32> {
        let Some(n) = value.as_i64() else {
            self.fail(key, "invalid_type", "Invalid input: expected int");
            return None;
        };
        if n < min {
            self.fail(key, "too_small", &format!("Too small: expected number to be >={min}"));
            return None;
        }
        if n > max {
            self.fail(key, "too_big", &format!("Too big: expected number to be <={max}"));
            return None;
        }
        Some(n as i32)
    }

    /// `z.uuid()` (required).
    pub fn uuid(&mut self, key: &str) -> Option<Uuid> {
        match self.object.get(key) {
            Some(Value::String(s)) => match Uuid::parse_str(s) {
                Ok(id) => Some(id),
                Err(_) => {
                    self.fail(key, "invalid_format", "Invalid UUID");
                    None
                }
            },
            None => {
                self.fail(key, "invalid_type", "Invalid input: expected string, received undefined");
                None
            }
            Some(_) => {
                self.fail(key, "invalid_type", "Invalid input: expected string");
                None
            }
        }
    }

    /// `z.uuid().nullable().default(null)`.
    pub fn opt_uuid(&mut self, key: &str) -> Option<Uuid> {
        match self.object.get(key) {
            None | Some(Value::Null) => None,
            _ => self.uuid(key),
        }
    }

    /// `z.array(z.uuid()).max(max).default([])`.
    pub fn uuid_array(&mut self, key: &str, max: usize) -> Vec<Uuid> {
        let Some(value) = self.object.get(key) else {
            return vec![];
        };
        let Some(items) = value.as_array() else {
            self.fail(key, "invalid_type", "Invalid input: expected array");
            return vec![];
        };
        if items.len() > max {
            self.fail(key, "too_big", &format!("Too big: expected array to have <={max} items"));
        }
        let mut out = vec![];
        for (index, item) in items.iter().enumerate() {
            match item.as_str().and_then(|s| Uuid::parse_str(s).ok()) {
                Some(id) => out.push(id),
                None => self.fail(&format!("{key}.{index}"), "invalid_format", "Invalid UUID"),
            }
        }
        out
    }

    /// `z.iso.date()` (required).
    pub fn date(&mut self, key: &str) -> Option<String> {
        match self.object.get(key) {
            Some(Value::String(s)) if is_iso_date(s) => Some(s.clone()),
            Some(Value::String(_)) => {
                self.fail(key, "invalid_format", "Invalid ISO date");
                None
            }
            None => {
                self.fail(key, "invalid_type", "Invalid input: expected string, received undefined");
                None
            }
            Some(_) => {
                self.fail(key, "invalid_type", "Invalid input: expected string");
                None
            }
        }
    }

    /// `z.iso.date().nullable()` (absent = `null`).
    pub fn opt_date(&mut self, key: &str) -> Option<String> {
        match self.object.get(key) {
            None | Some(Value::Null) => None,
            _ => self.date(key),
        }
    }

    /// `z.enum([...])`, optionally with a default.
    pub fn choice(&mut self, key: &str, allowed: &[&str], default: Option<&str>) -> String {
        match self.object.get(key) {
            None => match default {
                Some(d) => d.to_string(),
                None => {
                    self.fail(key, "invalid_type", "Invalid input: expected string, received undefined");
                    String::new()
                }
            },
            Some(Value::String(s)) if allowed.contains(&s.as_str()) => s.clone(),
            Some(Value::String(_)) => {
                self.fail(key, "invalid_value", &format!("Invalid option: expected one of {}", allowed.join("|")));
                String::new()
            }
            Some(_) => {
                self.fail(key, "invalid_type", "Invalid input: expected string");
                String::new()
            }
        }
    }

    /// `z.array(z.enum([...])).default([])`.
    pub fn choices(&mut self, key: &str, allowed: &[&str]) -> Vec<String> {
        let Some(value) = self.object.get(key) else {
            return vec![];
        };
        let Some(items) = value.as_array() else {
            self.fail(key, "invalid_type", "Invalid input: expected array");
            return vec![];
        };
        let mut out = vec![];
        for (index, item) in items.iter().enumerate() {
            match item.as_str() {
                Some(s) if allowed.contains(&s) => out.push(s.to_string()),
                _ => self.fail(&format!("{key}.{index}"), "invalid_value", "Invalid option"),
            }
        }
        out
    }
}
