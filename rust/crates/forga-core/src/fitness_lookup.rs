//! Nest `RESPIRATORY_PROTECTION_FITNESS` / `FitnessLookup.colors` — registered by the respiratory
//! module so incidents (and others) can resolve traffic lights without importing that crate.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use sqlx::PgPool;

type ColorsFuture = Pin<Box<dyn Future<Output = anyhow::Result<HashMap<String, String>>> + Send>>;
type ColorsFn = Arc<dyn Fn(PgPool, Vec<String>, String) -> ColorsFuture + Send + Sync>;

fn provider() -> &'static RwLock<Option<ColorsFn>> {
    static P: OnceLock<RwLock<Option<ColorsFn>>> = OnceLock::new();
    P.get_or_init(|| RwLock::new(None))
}

/// Nest `FitnessLookup.colors(personIds, date)` — traffic lights as of a Berlin calendar day.
pub fn register_colors<F, Fut>(f: F)
where
    F: Fn(PgPool, Vec<String>, String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<HashMap<String, String>>> + Send + 'static,
{
    if let Ok(mut slot) = provider().write() {
        *slot = Some(Arc::new(move |pool, ids, date| Box::pin(f(pool, ids, date))));
    }
}

/// Colors for the given person ids as of `date` (`YYYY-MM-DD`). Empty when no provider is registered
/// or `person_ids` is empty (Nest Optional DI / no wearers).
pub async fn colors(pool: &PgPool, person_ids: &[String], date: &str) -> HashMap<String, String> {
    if person_ids.is_empty() {
        return HashMap::new();
    }
    let Some(f) = provider().read().ok().and_then(|g| g.clone()) else {
        return HashMap::new();
    };
    f(pool.clone(), person_ids.to_vec(), date.to_string())
        .await
        .unwrap_or_else(crate::error::log_default)
}

type ViewFuture = Pin<Box<dyn Future<Output = anyhow::Result<Option<serde_json::Value>>> + Send>>;
type ViewFn = Arc<dyn Fn(PgPool, String) -> ViewFuture + Send + Sync>;

fn view_provider() -> &'static RwLock<Option<ViewFn>> {
    static P: OnceLock<RwLock<Option<ViewFn>>> = OnceLock::new();
    P.get_or_init(|| RwLock::new(None))
}

/// Nest `FitnessLookup.personalView(personId)` for the personal kiosk.
pub fn register_personal_view<F, Fut>(f: F)
where
    F: Fn(PgPool, String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<Option<serde_json::Value>>> + Send + 'static,
{
    if let Ok(mut slot) = view_provider().write() {
        *slot = Some(Arc::new(move |pool, id| Box::pin(f(pool, id))));
    }
}

/// Respiratory block of a personal access link; `None` for a non-wearer without records or without a provider.
pub async fn personal_view(pool: &PgPool, person_id: &str) -> Option<serde_json::Value> {
    let f = view_provider().read().ok().and_then(|g| g.clone())?;
    f(pool.clone(), person_id.to_string()).await.ok().flatten()
}
