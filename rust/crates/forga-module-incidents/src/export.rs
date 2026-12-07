//! Nest `IncidentsData.exportAll` / `exportPerson` → `ExportRegistry`.

use forga_core::data_api::{self, dump_by_person, dump_table, dump_where};
use forga_core::error::ApiResult;
use serde_json::{json, Value};

const INCIDENT: &[(&str, &str)] = &[("incidentId", "incident")];
const REPORT: &[(&str, &str)] = &[("reportId", "report")];

/// Nest `ExportRegistry.register('incidents', …)`.
pub fn register_export() {
    data_api::register_export_with_person(
        "incidents",
        |auth, _user| async move { export_all(&auth).await },
        |auth, person_id| async move { export_person(&auth, &person_id).await },
    );
}

async fn export_all(auth: &forga_core::auth::AuthState) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    Ok(json!({
        "keywords": dump_table(pool, "incidents.alarm_keyword", &[], &[]).await?,
        "incidents": dump_table(pool, "incidents.incident", &[], &[]).await?,
        "reports": dump_table(pool, "incidents.report", INCIDENT, &[]).await?,
        "personnel": dump_table(pool, "incidents.report_personnel", REPORT, &[]).await?,
        "vehicles": dump_table(pool, "incidents.report_vehicle", REPORT, &[]).await?,
        "involvedParties": dump_table(pool, "incidents.involved_party", REPORT, &[]).await?,
        "otherAgencies": dump_table(pool, "incidents.other_agency", REPORT, &[]).await?,
        "statisticsYears": dump_table(pool, "incidents.statistics_year", &[], &[]).await?,
    }))
}

async fn export_person(auth: &forga_core::auth::AuthState, person_id: &str) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let authored = dump_where(
        pool,
        "incidents.report",
        "t.author_person_id::text = $1",
        person_id,
        INCIDENT,
        &[],
    )
    .await?;
    let authored: Vec<Value> = authored
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get("id"),
                "number": r.get("number"),
            })
        })
        .collect();
    Ok(json!({
        "assignments": dump_by_person(pool, "incidents.report_personnel", person_id, REPORT, &[]).await?,
        "authoredReports": authored,
    }))
}
