//! Nest cost-recovery `ExportRegistry` (module dump only; no person exporter).

use forga_core::data_api::{self, dump_table};
use forga_core::error::ApiResult;
use serde_json::{json, Value};

/// Nest `ExportRegistry.register('cost-recovery', …)`.
pub fn register_export() {
    data_api::register_export_all("cost-recovery", |auth, _user| async move {
        export_all(&auth).await
    });
}

async fn export_all(auth: &forga_core::auth::AuthState) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    Ok(json!({
        "notices": dump_table(pool, "cost_recovery.notice", &[], &[]).await?,
        "addressBook": dump_table(pool, "cost_recovery.address_book", &[], &[]).await?,
        "assessments": dump_table(pool, "cost_recovery.incident_assessment", &[], &[]).await?,
    }))
}
