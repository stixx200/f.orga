//! The deadlines of a person's driving licence checks (Nest `LicenseSelfCheckView.next` / `after.dues[0]`), provided
//! by the master data module so the info terminal can show them without importing that crate.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use serde_json::Value;
use sqlx::PgPool;

type DuesFuture = Pin<Box<dyn Future<Output = anyhow::Result<Vec<Value>>> + Send>>;
type DuesFn = Arc<dyn Fn(PgPool, String) -> DuesFuture + Send + Sync>;

fn slot() -> &'static RwLock<Option<DuesFn>> {
    static S: OnceLock<RwLock<Option<DuesFn>>> = OnceLock::new();
    S.get_or_init(|| RwLock::new(None))
}

pub fn register_dues<F, Fut>(f: F)
where
    F: Fn(PgPool, String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<Vec<Value>>> + Send + 'static,
{
    if let Ok(mut s) = slot().write() {
        *s = Some(Arc::new(move |pool, id| Box::pin(f(pool, id))));
    }
}

/// The dues of the person, earliest first (`{ kind, dueOn, classes, inPerson }`); empty without a provider.
pub async fn dues(pool: &PgPool, person_id: &str) -> Vec<Value> {
    let Some(f) = slot().read().ok().and_then(|g| g.clone()) else { return Vec::new() };
    f(pool.clone(), person_id.to_string()).await.unwrap_or_default()
}

type SelfCheckFuture = Pin<Box<dyn Future<Output = anyhow::Result<Option<(String, Option<String>)>>> + Send>>;
type SelfCheckFn = Arc<dyn Fn(PgPool, String) -> SelfCheckFuture + Send + Sync>;

fn self_check_slot() -> &'static RwLock<Option<SelfCheckFn>> {
    static S: OnceLock<RwLock<Option<SelfCheckFn>>> = OnceLock::new();
    S.get_or_init(|| RwLock::new(None))
}

pub fn register_self_check<F, Fut>(f: F)
where
    F: Fn(PgPool, String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<Option<(String, Option<String>)>>> + Send + 'static,
{
    if let Ok(mut s) = self_check_slot().write() {
        *s = Some(Arc::new(move |pool, id| Box::pin(f(pool, id))));
    }
}

/// Self-check state of the person (Nest `licenseStatus().selfCheck` / `inPersonDueOn`): `off`, `allowed` or
/// `in-person`, and the latest date for the original; `None` without a provider or for an unknown person.
pub async fn self_check(pool: &PgPool, person_id: &str) -> Option<(String, Option<String>)> {
    let f = self_check_slot().read().ok().and_then(|g| g.clone())?;
    f(pool.clone(), person_id.to_string()).await.ok().flatten()
}
