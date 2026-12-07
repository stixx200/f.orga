//! Third-party data sources (Nest `ThirdPartyRegistry`): search, describe and erase for Art. 15/17 of persons
//! who are not masterdata persons (L14), e.g. involved parties of incidents or debtors of cost notices.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use serde_json::{json, Value};
use sqlx::PgPool;

use crate::error::{ApiResult, ForgaError};
use crate::person_data::{DescribeContext, Language, PersonDataSection};
use axum::http::StatusCode;

const MAX_HITS: usize = 100;

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

type SearchFn = Arc<dyn Fn(PgPool, String, Language) -> BoxFut<'static, Result<Vec<Value>, sqlx::Error>> + Send + Sync>;
type DescribeFn = Arc<
    dyn Fn(PgPool, Vec<String>, DescribeContext) -> BoxFut<'static, Result<Vec<PersonDataSection>, sqlx::Error>>
        + Send
        + Sync,
>;
type EraseFn = Arc<
    dyn Fn(PgPool, Vec<String>) -> BoxFut<'static, Result<HashMap<String, EraseOutcome>, sqlx::Error>> + Send + Sync,
>;

#[derive(Debug, Clone)]
pub struct EraseOutcome {
    pub outcome: &'static str,
    pub code: Option<String>,
}

struct Source {
    key: &'static str,
    search: SearchFn,
    describe: DescribeFn,
    erase: EraseFn,
}

fn sources() -> &'static RwLock<BTreeMap<&'static str, Source>> {
    static SOURCES: OnceLock<RwLock<BTreeMap<&'static str, Source>>> = OnceLock::new();
    SOURCES.get_or_init(Default::default)
}

/// Registration builder (Nest `ThirdPartyRegistry.register`).
pub struct SourceRegistration {
    key: &'static str,
    module: &'static str,
    search: Option<SearchFn>,
    describe: Option<DescribeFn>,
    erase: Option<EraseFn>,
}

impl SourceRegistration {
    pub fn new(key: &'static str, module: &'static str) -> Self {
        assert!(
            key.starts_with(&format!("{module}.")),
            "Third-party source \"{key}\" must start with \"{module}.\""
        );
        Self { key, module, search: None, describe: None, erase: None }
    }

    pub fn search<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(PgPool, String, Language) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<Value>, sqlx::Error>> + Send + 'static,
    {
        self.search = Some(Arc::new(move |pool, q, lang| Box::pin(f(pool, q, lang))));
        self
    }

    pub fn describe<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(PgPool, Vec<String>, DescribeContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<PersonDataSection>, sqlx::Error>> + Send + 'static,
    {
        self.describe = Some(Arc::new(move |pool, ids, ctx| Box::pin(f(pool, ids, ctx))));
        self
    }

    pub fn erase<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(PgPool, Vec<String>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<HashMap<String, EraseOutcome>, sqlx::Error>> + Send + 'static,
    {
        self.erase = Some(Arc::new(move |pool, ids| Box::pin(f(pool, ids))));
        self
    }

    pub fn register(self) {
        let _ = self.module;
        let source = Source {
            key: self.key,
            search: self.search.expect("search"),
            describe: self.describe.expect("describe"),
            erase: self.erase.expect("erase"),
        };
        sources().write().expect("third_party lock").insert(self.key, source);
    }
}

/// Nest `ThirdPartyRegistry.search`.
pub async fn search(pool: &PgPool, query: &str, language: Language) -> Result<Vec<Value>, sqlx::Error> {
    let q = query.trim().chars().take(100).collect::<String>();
    if q.chars().count() < 2 {
        return Ok(vec![]);
    }
    let keys: Vec<&'static str> = sources().read().expect("third_party lock").keys().copied().collect();
    let mut hits = Vec::new();
    for key in keys {
        let source = {
            let map = sources().read().expect("third_party lock");
            let Some(s) = map.get(key) else { continue };
            (s.search.clone(), s.key)
        };
        let mut found = (source.0)(pool.clone(), q.clone(), language).await?;
        found.truncate(MAX_HITS);
        for hit in found {
            let mut obj = match hit {
                Value::Object(m) => m,
                other => {
                    hits.push(other);
                    continue;
                }
            };
            obj.insert("source".into(), json!(source.1));
            hits.push(Value::Object(obj));
        }
    }
    hits.sort_by(|a, b| {
        let da = a.get("date").and_then(Value::as_str).unwrap_or("");
        let db = b.get("date").and_then(Value::as_str).unwrap_or("");
        db.cmp(da)
    });
    Ok(hits)
}

/// Nest `bySource`: refs grouped by source; unknown → `privacy.thirdPartySourceUnknown`.
pub fn by_source(refs: &[(String, String)]) -> ApiResult<Vec<(&'static str, Vec<String>)>> {
    let map = sources().read().expect("third_party lock");
    let mut groups: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    for (source_key, id) in refs {
        let Some(source) = map.get(source_key.as_str()) else {
            return Err(ForgaError::new(StatusCode::BAD_REQUEST, "privacy.thirdPartySourceUnknown"));
        };
        let entry = groups.entry(source.key).or_default();
        if !entry.iter().any(|e| e == id) {
            entry.push(id.clone());
        }
    }
    Ok(groups.into_iter().collect())
}

/// Nest `ThirdPartyRegistry.describe`.
pub async fn describe(
    pool: &PgPool,
    refs: &[(String, String)],
    ctx: &DescribeContext,
) -> ApiResult<Vec<PersonDataSection>> {
    let groups = by_source(refs)?;
    let mut sections = Vec::new();
    for (key, ids) in groups {
        let describe = {
            let map = sources().read().expect("third_party lock");
            map.get(key).map(|s| s.describe.clone())
        };
        let Some(describe) = describe else { continue };
        let part = describe(pool.clone(), ids, ctx.clone()).await?;
        sections.extend(part.into_iter().filter(|s| !s.blocks.is_empty()));
    }
    Ok(sections)
}

/// Erase at the chosen places; returns Nest-shaped result rows.
pub async fn erase(pool: &PgPool, refs: &[(String, String)]) -> ApiResult<Vec<Value>> {
    let mut groups: Vec<_> = by_source(refs)?.into_iter().collect();
    // Nest asks the sources in the load order of the modules, not alphabetically.
    const ORDER: [&str; 16] = [
        "core", "masterdata", "incidents", "training", "respiratory-protection", "compensation", "equipment",
        "cost-recovery", "promotions", "clothing", "duty-officer", "info-terminal", "mp-feuer", "backup", "privacy",
        "personal",
    ];
    groups.sort_by_key(|(key, _)| {
        let module = key.split('.').next().unwrap_or("");
        ORDER.iter().position(|m| *m == module).unwrap_or(ORDER.len())
    });
    let mut results = Vec::new();
    for (key, ids) in groups {
        let erase = {
            let map = sources().read().expect("third_party lock");
            map.get(key).map(|s| s.erase.clone())
        };
        let Some(erase) = erase else { continue };
        let outcomes = erase(pool.clone(), ids.clone()).await?;
        for id in ids {
            let outcome = outcomes.get(&id).cloned().unwrap_or(EraseOutcome {
                outcome: "kept",
                code: Some("privacy.thirdPartyNotFound".into()),
            });
            results.push(json!({
                "source": key,
                "id": id,
                "outcome": outcome.outcome,
                "code": outcome.code,
            }));
        }
    }
    Ok(results)
}
