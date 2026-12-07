//! Nest duty-officer `ExportRegistry` (duties + EvD expected/exemptions).

use forga_core::data_api::{self, dump_by_person, dump_table};
use forga_core::error::ApiResult;
use serde_json::{json, Value};

/// Nest `ExportRegistry.register('duty-officer', …)`.
pub fn register_export() {
    data_api::register_export_with_person(
        "duty-officer",
        |auth, _user| async move { export_all(&auth).await },
        |auth, person_id| async move { export_person(&auth, &person_id).await },
    );
}

async fn export_all(auth: &forga_core::auth::AuthState) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let expected = dump_table(pool, "duty_officer.expected_report", &[], &[]).await?;
    let expected: Vec<Value> = expected
        .into_iter()
        .map(|e| {
            json!({
                "incidentId": e.get("incidentId"),
                "createdAt": e.get("createdAt"),
            })
        })
        .collect();
    let exemptions = dump_table(pool, "duty_officer.incident_exemption", &[], &[]).await?;
    let exemptions: Vec<Value> = exemptions
        .into_iter()
        .map(|e| {
            json!({
                "incidentId": e.get("incidentId"),
                "reason": e.get("reason"),
                "by": e.get("by"),
                "at": e.get("at"),
            })
        })
        .collect();
    Ok(json!({
        "duties": dump_table(pool, "duty_officer.duty_assignment", &[], &[]).await?,
        "expectedReports": expected,
        "exemptions": exemptions,
    }))
}

async fn export_person(auth: &forga_core::auth::AuthState, person_id: &str) -> ApiResult<Value> {
    Ok(json!({
        "duties": dump_by_person(
            &auth.db.pool,
            "duty_officer.duty_assignment",
            person_id,
            &[],
            &[],
        )
        .await?,
    }))
}
