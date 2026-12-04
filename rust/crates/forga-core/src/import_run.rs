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
    used: HashMap<String, UsedMapping>,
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
            used: HashMap::new(),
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
        self.used.insert(
            format!("{kind}\0{text}"),
            UsedMapping {
                kind: kind.to_string(),
                value: text.to_string(),
                key: key.clone(),
                remembered: chosen.is_none(),
            },
        );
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
        let used = self.used.into_values().collect();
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

pub trait ImportProfileRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        pool: &'a PgPool,
        rows: Vec<ImportRow>,
        input: ImportRunInput,
    ) -> ImportRunFuture<'a>;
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
