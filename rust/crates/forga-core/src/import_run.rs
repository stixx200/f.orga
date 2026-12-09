//! Import preview/apply runner registry (Phase 3).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use sqlx::PgPool;

use crate::auth::AuthedUser;
use crate::events::EventContext;
use crate::import_normalize::mapping_normalized;

/// One mapped row ready for a profile runner.
#[derive(Debug, Clone)]
pub struct ImportRow {
    pub row: u32,
    pub values: HashMap<String, String>,
}

/// Nest `ImportSource`: table import (`core`) or a module run (e.g. `mp-feuer` with its run id).
#[derive(Debug, Clone)]
pub struct ImportSource {
    pub module: String,
    pub run_id: Option<String>,
}

impl ImportSource {
    pub fn core() -> Self {
        Self {
            module: "core".into(),
            run_id: None,
        }
    }

    pub fn mp_feuer(run_id: impl Into<String>) -> Self {
        Self {
            module: "mp-feuer".into(),
            run_id: Some(run_id.into()),
        }
    }

    pub fn is_mp_feuer(&self) -> bool {
        self.module == "mp-feuer"
    }
}

/// Nest `ImportRunInput`: options/dry-run/mappings plus the authenticated user (grants for per-row checks).
#[derive(Clone)]
pub struct ImportRunInput {
    pub dry_run: bool,
    pub options: HashMap<String, bool>,
    pub mappings: HashMap<String, HashMap<String, String>>,
    pub demo_data: bool,
    /// Authenticated caller (Nest `ImportContext.user`); runners use grants for department/person checks.
    pub user: AuthedUser,
    /// Who runs the import (Nest `ImportContext.source`).
    pub source: ImportSource,
    /// When set (e.g. MP-Feuer `mp_feuer.mapping`), use instead of loading `core.import_mapping`.
    /// Keys per kind are already `mapping_normalized` values.
    pub remembered: Option<HashMap<String, HashMap<String, String>>>,
    /// Domain-event context for post-commit announces (Nest handlers after `em.commit`).
    pub events: EventContext,
}

impl ImportRunInput {
    /// Display name of the importing user (e.g. `recordedBy` of imported payments).
    pub fn user_display_name(&self) -> &str {
        &self.user.display_name
    }
}

#[derive(Debug, Clone)]
pub struct UsedMapping {
    pub kind: String,
    pub value: String,
    pub key: String,
    /// Came from the remembered mappings, not from the request.
    pub remembered: bool,
}

/// Request mappings plus remembered ones; tracks `used` like Nest `ImportRegistry.run` / `mapped`.
#[derive(Debug, Default)]
pub struct ValueMappings {
    request: HashMap<String, HashMap<String, String>>,
    remembered: HashMap<String, HashMap<String, String>>,
    unmatched: Vec<(String, String, i64)>,
    /// In the order of first use (a later use of the same value replaces the entry in place).
    used: Vec<(String, UsedMapping)>,
}

impl ValueMappings {
    pub fn new(
        request: HashMap<String, HashMap<String, String>>,
        remembered: HashMap<String, HashMap<String, String>>,
    ) -> Self {
        Self {
            request,
            remembered,
            unmatched: Vec::new(),
            used: Vec::new(),
        }
    }

    /// Resolves a value to a target key and records it as used (Nest `mapped`).
    pub fn mapped(&mut self, kind: &str, value: &str) -> Option<String> {
        let text = value.trim();
        let chosen = self.request.get(kind).and_then(|m| m.get(text));
        let key = chosen
            .cloned()
            .or_else(|| {
                self.remembered
                    .get(kind)
                    .and_then(|m| m.get(&mapping_normalized(text)))
                    .cloned()
            })?;
        let id = format!("{kind}\0{text}");
        let used = UsedMapping {
            kind: kind.to_string(),
            value: text.to_string(),
            key: key.clone(),
            remembered: chosen.is_none(),
        };
        match self.used.iter_mut().find(|(existing, _)| *existing == id) {
            Some(entry) => entry.1 = used,
            None => self.used.push((id, used)),
        }
        Some(key)
    }

    pub fn unmatch(&mut self, kind: &str, value: &str) {
        let text = value.trim();
        if let Some(entry) = self.unmatched.iter_mut().find(|(k, v, _)| k == kind && v == text) {
            entry.2 += 1;
        } else {
            self.unmatched.push((kind.to_string(), text.to_string(), 1));
        }
    }

    pub fn into_unmatched_and_used(self) -> (Vec<Value>, Vec<UsedMapping>) {
        let unmatched = self
            .unmatched
            .into_iter()
            .map(|(kind, value, count)| json!({ "kind": kind, "value": value, "count": count }))
            .collect();
        let used = self.used.into_iter().map(|(_, used)| used).collect();
        (unmatched, used)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ImportRunResult {
    pub dry_run: bool,
    pub counts: HashMap<String, i64>,
    pub rows: Vec<Value>,
    pub unmatched: Vec<Value>,
    /// Mappings resolved during the run (for remembering after an apply).
    pub used: Vec<UsedMapping>,
}

impl ImportRunResult {
    pub fn to_json(&self) -> Value {
        let mut counts = json!({
            "create": 0,
            "update": 0,
            "unchanged": 0,
            "error": 0,
        });
        if let Some(obj) = counts.as_object_mut() {
            for (k, v) in &self.counts {
                obj.insert(k.clone(), json!(*v));
            }
        }
        json!({
            "dryRun": self.dry_run,
            "counts": counts,
            "rows": self.rows,
            "unmatched": self.unmatched,
        })
    }

    pub fn from_row_actions(dry_run: bool, rows: Vec<Value>) -> Self {
        let mut counts = HashMap::from([
            ("create".into(), 0i64),
            ("update".into(), 0),
            ("unchanged".into(), 0),
            ("error".into(), 0),
        ]);
        for r in &rows {
            if let Some(action) = r.get("action").and_then(|v| v.as_str()) {
                *counts.entry(action.to_string()).or_insert(0) += 1;
            }
        }
        Self {
            dry_run,
            counts,
            rows,
            unmatched: vec![],
            used: vec![],
        }
    }
}

pub type ImportRunError = (StatusCode, &'static str);
pub type ImportRunFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ImportRunResult, ImportRunError>> + Send + 'a>>;

/// An entry a saved import delivered earlier and that still exists (for the deletion of entries removed from the calendar).
#[derive(Debug, Clone)]
pub struct SyncEntry {
    pub uid: String,
    /// Begin of the entry.
    pub from: chrono::DateTime<chrono::Utc>,
    /// Human-readable identification (shown in the preview, never stored in the audit log).
    pub label: String,
    /// Version of the entry; an entry changed in f.orga after the import has another one.
    pub version: i32,
}

pub type SyncFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ImportRunError>> + Send + 'a>>;

pub trait ImportProfileRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        pool: &'a PgPool,
        rows: Vec<ImportRow>,
        input: ImportRunInput,
    ) -> ImportRunFuture<'a>;

    /// The profile can delete entries that disappeared from the calendar. Needs the fields `uid` and `from` and entries
    /// that carry the external UID (entries created by hand have none and are never touched).
    fn supports_sync(&self) -> bool {
        false
    }

    /// The entries with these external UIDs that exist.
    fn sync_entries<'a>(&'a self, _pool: &'a PgPool, _uids: Vec<String>) -> SyncFuture<'a, Vec<SyncEntry>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Deletes the entries (UID and the version expected; an entry that has another version now is kept) in one
    /// transaction with history and the change event. Returns the UIDs deleted.
    fn delete_entries<'a>(
        &'a self,
        _pool: &'a PgPool,
        _entries: Vec<(String, i32)>,
        _input: ImportRunInput,
    ) -> SyncFuture<'a, Vec<String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

pub type SharedRunner = Arc<dyn ImportProfileRunner>;

#[derive(Clone, Default)]
pub struct ImportRunners {
    inner: Arc<HashMap<String, SharedRunner>>,
}

impl ImportRunners {
    pub fn new(map: HashMap<String, SharedRunner>) -> Self {
        Self {
            inner: Arc::new(map),
        }
    }

    pub fn get(&self, profile: &str) -> Option<SharedRunner> {
        self.inner.get(profile).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import_normalize::BLANK_MAPPING;

    fn rows() -> Vec<&'static str> {
        vec!["red", "Grün", " Grün ", "Gelb", "blue"]
    }

    fn request(pairs: &[(&str, &str)]) -> HashMap<String, HashMap<String, String>> {
        HashMap::from([("color".to_string(), pairs.iter().map(|(v, k)| (v.to_string(), k.to_string())).collect())])
    }

    /// The profile of the Nest spec: known colours pass, others are looked up in the mappings, else unmatched.
    fn run(mut mappings: ValueMappings, values: &[&str]) -> (Vec<String>, Vec<Value>, Vec<UsedMapping>) {
        let mut seen = Vec::new();
        for value in values {
            let color = if ["red", "blue"].contains(value) { Some(value.to_string()) } else { mappings.mapped("color", value) };
            match color {
                Some(color) => seen.push(color),
                None => mappings.unmatch("color", value),
            }
        }
        let (unmatched, used) = mappings.into_unmatched_and_used();
        (seen, unmatched, used)
    }

    #[test]
    fn lists_unmatched_values_once_per_kind_and_value_with_their_count() {
        let (_, unmatched, _) = run(ValueMappings::default(), &rows());
        assert_eq!(unmatched, vec![json!({ "kind": "color", "value": "Grün", "count": 2 }), json!({ "kind": "color", "value": "Gelb", "count": 1 })]);
    }

    #[test]
    fn passes_chosen_entries_to_the_profile_and_reports_the_used_ones() {
        let mappings = ValueMappings::new(request(&[("Grün", "blue"), ("Lila", "red")]), HashMap::new());
        let (seen, unmatched, used) = run(mappings, &rows());
        assert_eq!(seen, vec!["red", "blue", "blue", "blue"]);
        assert_eq!(unmatched, vec![json!({ "kind": "color", "value": "Gelb", "count": 1 })]);
        assert_eq!(used.len(), 1);
        assert_eq!((used[0].value.as_str(), used[0].key.as_str(), used[0].remembered), ("Grün", "blue", false));
    }

    #[test]
    fn consults_remembered_mappings_after_the_request_compared_like_headings() {
        let remembered = HashMap::from([("color".to_string(), HashMap::from([("gelb".to_string(), "red".to_string()), ("gruen".to_string(), "red".to_string())]))]);
        let (seen, unmatched, used) = run(ValueMappings::new(request(&[("Grün", "blue")]), remembered), &rows());
        assert_eq!(seen, vec!["red", "blue", "blue", "red", "blue"]);
        assert!(unmatched.is_empty());
        let used: Vec<(&str, &str, bool)> = used.iter().map(|u| (u.value.as_str(), u.key.as_str(), u.remembered)).collect();
        assert_eq!(used, vec![("Grün", "blue", false), ("Gelb", "red", true)]);
    }

    #[test]
    fn treats_a_blank_cell_as_a_value_that_can_be_mapped_and_remembered() {
        let blank = ["", "   "];
        let (_, unmatched, _) = run(ValueMappings::default(), &blank);
        assert_eq!(unmatched, vec![json!({ "kind": "color", "value": "", "count": 2 })]);

        let (_, unmatched, used) = run(ValueMappings::new(request(&[("", "red")]), HashMap::new()), &blank);
        assert!(unmatched.is_empty());
        assert_eq!(used.len(), 1);
        assert_eq!((used[0].value.as_str(), used[0].key.as_str(), used[0].remembered), ("", "red", false));

        let remembered = HashMap::from([("color".to_string(), HashMap::from([(BLANK_MAPPING.to_string(), "blue".to_string())]))]);
        let (_, unmatched, used) = run(ValueMappings::new(HashMap::new(), remembered), &blank);
        assert!(unmatched.is_empty());
        assert_eq!(used.len(), 1);
        assert_eq!((used[0].value.as_str(), used[0].key.as_str(), used[0].remembered), ("", "blue", true));
    }
}
