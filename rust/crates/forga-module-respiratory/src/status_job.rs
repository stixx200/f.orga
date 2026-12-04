//! Daily check of the traffic lights (Nest `EvidenceService.refresh()` without person IDs, `sendPending`, `notifyRed`),
//! body of the job `respiratory-status-daily` (04:00 Europe/Berlin and a minute after the start, gate
//! `FORGA_STATUS_SCHEDULER`; the schedule itself is in `forga_core::jobs`).
//!
//! Evidence expires without any change, so every wearer is evaluated again:
//!
//! 1. Wearers are the members of today (membership today, processing not restricted) with the status `active` /
//!    `probation` and the breathing apparatus qualification (`write::wearer_ids`).
//! 2. [`write::refresh`] compares the colors with the stored ones in `respiratory_protection.status`; a change to red
//!    sets `notify_pending`, the first status of a person (or a first grey) sends nothing.
//! 3. `respiratory-protection.status.changed` is published for every change (Nest publishes after the flush; no
//!    subscriber exists in Nest or Rust yet).
//! 4. Pending mails of all red wearers go to the holders of `respiratory-protection.notify` in the primary
//!    department of the person (brigade-wide holders always), without the name by default
//!    (`security.mailHealthWithoutNames`). `notify_pending` is cleared once a mail went out, or when there is nobody
//!    to tell; if the mail server fails it stays and the next run tries again. No mails for persons whose processing
//!    is restricted (Art. 18).

use forga_core::auth::AuthState;
use forga_core::error::ForgaError;
use forga_core::jobs::{register_job_body, JobContext};
use forga_core::validate::berlin_today;

use crate::write;

/// Registers the job body and digest deadlines (Nest: `onApplicationBootstrap` of the evidence service); call once at startup.
pub fn register_jobs() {
    register_job_body("respiratory-status-daily", |ctx| async move { run(ctx).await });
    crate::digest::register();
}

fn api_error(error: ForgaError) -> anyhow::Error {
    anyhow::anyhow!("{}", error.body.code)
}

/// Checks all wearers, publishes the changes and sends the pending mails; returns the line for the job state.
pub async fn run(ctx: JobContext) -> anyhow::Result<String> {
    let pool = &ctx.db.pool;
    let wearers = write::wearer_ids(pool, &berlin_today()).await.map_err(api_error)?;
    let auth = AuthState {
        db: ctx.db.clone(),
        config: ctx.config.clone(),
    };
    // Nest daily `refresh()` without IDs: evaluate all wearers, then `sendPending()` for every pending red.
    let changes = write::refresh(pool, &wearers).await.map_err(api_error)?;
    write::publish_status_changes(&auth, &changes).await;
    let (pending, sent) = write::send_pending(&auth, None).await?;
    Ok(format!(
        "traffic lights: {} wearers checked, {} changed, {sent} of {pending} pending mails sent",
        wearers.len(),
        changes.len()
    ))
}
