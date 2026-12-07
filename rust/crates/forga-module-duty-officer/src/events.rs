//! Event subscribers of the duty-officer module (Nest `EvdReports.onModuleInit`,
//! `modules/duty-officer/duty-officer-api/src/lib/reports/evd-reports.ts`).
//!
//! - `incidents.incident.created` → expected EvD report + unit report (unless import / setting off / exempted).
//! - `incidents.incident.deleted` → drops expected report and exemption.

use anyhow::Context;
use forga_core::events::{self, names};
use uuid::Uuid;

use crate::evd_reports;

/// Registers the subscribers on the process-wide bus; call once at startup (repeated calls are ignored).
pub fn register_events() {
    events::subscribe(names::INCIDENTS_INCIDENT_CREATED, "duty-officer.onIncidentCreated", |ctx, payload| async move {
        evd_reports::on_incident_created(&ctx, &payload).await
    });
    events::subscribe(names::INCIDENTS_INCIDENT_DELETED, "duty-officer.onIncidentDeleted", |ctx, payload| async move {
        let id = payload.get("incidentId").and_then(|v| v.as_str()).context("incidentId missing")?;
        let id = Uuid::parse_str(id)?;
        sqlx::query("delete from duty_officer.expected_report where incident_id = $1")
            .bind(id)
            .execute(ctx.pool())
            .await?;
        sqlx::query("delete from duty_officer.incident_exemption where incident_id = $1")
            .bind(id)
            .execute(ctx.pool())
            .await?;
        Ok(())
    });
}
