//! Nest `CompensationData.exportAll` / `exportPerson` → `ExportRegistry`.
//!
//! Named `data_export` to avoid clashing with run workbook/SEPA `export.rs`.

use forga_core::data_api::{self, dump_by_person, dump_table};
use forga_core::error::ApiResult;
use serde_json::{json, Value};

const RUN: &[(&str, &str)] = &[("runId", "run")];

/// Nest `ExportRegistry.register('compensation', …)`.
pub fn register_export() {
    data_api::register_export_with_person(
        "compensation",
        |auth, _user| async move { export_all(&auth).await },
        |auth, person_id| async move { export_person(&auth, &person_id).await },
    );
}

async fn export_all(auth: &forga_core::auth::AuthState) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    Ok(json!({
        "runs": dump_table(pool, "compensation.run", &[], &[]).await?,
        "items": dump_table(pool, "compensation.item", RUN, &[]).await?,
        "functionHolders": dump_table(pool, "compensation.function_holder", &[], &[]).await?,
    }))
}

async fn export_person(auth: &forga_core::auth::AuthState, person_id: &str) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    Ok(json!({
        "items": dump_by_person(pool, "compensation.item", person_id, RUN, &[]).await?,
        "functions": dump_by_person(pool, "compensation.function_holder", person_id, &[], &[]).await?,
    }))
}
