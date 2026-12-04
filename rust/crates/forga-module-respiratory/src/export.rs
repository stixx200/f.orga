//! Nest respiratory-protection export → `ExportRegistry`.

use forga_core::data_api::{self, dump_by_person, dump_table};
use forga_core::error::ApiResult;
use serde_json::{json, Value};

/// Nest `ExportRegistry.register('respiratory-protection', …)`.
pub fn register_export() {
    data_api::register_export_with_person(
        "respiratory-protection",
        |auth, _user| async move { export_all(&auth).await },
        |auth, person_id| async move { export_person(&auth, &person_id).await },
    );
}

async fn export_all(auth: &forga_core::auth::AuthState) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    Ok(json!({
        "evidence": dump_table(pool, "respiratory_protection.evidence", &[], &[]).await?,
        "status": dump_table(pool, "respiratory_protection.status", &[], &[]).await?,
    }))
}

async fn export_person(auth: &forga_core::auth::AuthState, person_id: &str) -> ApiResult<Value> {
    Ok(json!({
        "evidence": dump_by_person(
            &auth.db.pool,
            "respiratory_protection.evidence",
            person_id,
            &[],
            &[],
        )
        .await?,
    }))
}
