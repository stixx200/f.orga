//! Domain events of the incidents module (Nest `ReportsService.publishCreated / publishReleased / publishUnlocked /
//! publishDeleted`, contracts `incidents-contracts/src/lib/events.ts`), published on the in-process bus of
//! `forga_core::events` after the change has been committed. The payloads are the camelCase JSON of the Nest event
//! interfaces; publishing never fails the request (handler failures are retried and audited by the bus).

use axum::http::StatusCode;
use chrono::{DateTime, SecondsFormat, Utc};
use forga_core::auth::AuthState;
use forga_core::error::{ApiResult, ForgaError};
use forga_core::events::{self, names, EventContext};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

fn iso(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `INCIDENTS_EVENTS.incidentCreated`; `units` and `requested_by_person_id` are what the creator asked for.
pub async fn publish_created(auth: &AuthState, incident_id: Uuid, via: &str, units: &[String], requested_by_person_id: Option<&str>) {
    publish_created_ctx(&EventContext::from(auth), incident_id, via, units, requested_by_person_id).await;
}

/// Like [`publish_created`], for callers that already hold an [`EventContext`] (e.g. import runners).
pub async fn publish_created_ctx(ctx: &EventContext, incident_id: Uuid, via: &str, units: &[String], requested_by_person_id: Option<&str>) {
    let row = sqlx::query("select dispatch_number, alarm_keyword, alarmed_at from incidents.incident where id = $1")
        .bind(incident_id)
        .fetch_optional(ctx.pool())
        .await;
    let Ok(Some(row)) = row else {
        tracing::warn!(%incident_id, "incident created, but not found for its event");
        return;
    };
    let payload = json!({
        "incidentId": incident_id.to_string(),
        "dispatchNumber": row.get::<String, _>("dispatch_number"),
        "alarmKeyword": row.get::<String, _>("alarm_keyword"),
        "alarmedAt": iso(row.get("alarmed_at")),
        "createdVia": via,
        "units": units,
        "requestedByPersonId": requested_by_person_id,
    });
    events::publish(ctx, names::INCIDENTS_INCIDENT_CREATED, payload).await;
}

/// `INCIDENTS_EVENTS.reportReleased` (`ReportReleasedEvent`): the receivers replace what they took from the report
/// before. Also used to publish again (`republish`).
pub async fn publish_released(auth: &AuthState, report_id: Uuid, level: &str) {
    publish_released_ctx(&EventContext::from(auth), report_id, level).await;
}

/// Like [`publish_released`], for callers that already hold an [`EventContext`] (e.g. import runners).
pub async fn publish_released_ctx(ctx: &EventContext, report_id: Uuid, level: &str) {
    match released_payload(ctx, report_id, level).await {
        Ok(payload) => {
            events::publish(ctx, names::INCIDENTS_REPORT_RELEASED, payload).await;
        }
        Err(error) => tracing::error!(%report_id, code = %error.body.code, "could not build the event of the released report"),
    }
}

/// `INCIDENTS_EVENTS.reportSaved` (`ReportSavedEvent`): the breathing apparatus part of a saved report that is not
/// released (draft or review), published after the commit; persons under breathing apparatus count at once, the
/// release replaces it with the full event (Nest `ReportsService.publishSaved`).
pub async fn publish_saved(auth: &AuthState, report_id: Uuid) {
    let ctx = EventContext::from(auth);
    let row = sqlx::query(
        r#"select r.status, r.incident_id, r.alarmed_at, i.dispatch_number, i.alarm_keyword
           from incidents.report r join incidents.incident i on i.id = r.incident_id where r.id = $1"#,
    )
    .bind(report_id)
    .fetch_optional(ctx.pool())
    .await;
    let Ok(Some(row)) = row else { return };
    if row.get::<String, _>("status").starts_with("released") {
        return;
    }
    let people = sqlx::query(
        r#"select person_id, breathing_minutes, chemical_suit, breathing_device
           from incidents.report_personnel
           where report_id = $1 and person_id is not null and breathing_apparatus = true order by id"#,
    )
    .bind(report_id)
    .fetch_all(ctx.pool())
    .await
    .unwrap_or_else(forga_core::error::log_default);
    let personnel: Vec<Value> = people
        .iter()
        .map(|p| {
            json!({
                "personId": p.get::<Option<String>, _>("person_id"),
                "breathingApparatus": true,
                "breathingMinutes": p.get::<Option<i32>, _>("breathing_minutes"),
                "chemicalSuit": p.get::<bool, _>("chemical_suit"),
                "breathingDevice": p.get::<Option<String>, _>("breathing_device"),
            })
        })
        .collect();
    let payload = json!({
        "reportId": report_id.to_string(),
        "incidentId": row.get::<Uuid, _>("incident_id").to_string(),
        "alarmedAt": iso(row.get("alarmed_at")),
        "dispatchNumber": row.get::<String, _>("dispatch_number"),
        "alarmKeyword": row.get::<String, _>("alarm_keyword"),
        "personnel": personnel,
    });
    events::publish(&ctx, names::INCIDENTS_REPORT_SAVED, payload).await;
}

/// `INCIDENTS_EVENTS.reportUnlocked`: receivers withdraw what they took from the report, after unlocking it and after
/// deleting it (`reason: "deleted"`; a deleted draft may have been released before).
pub async fn publish_unlocked(auth: &AuthState, report_id: Uuid, incident_id: Uuid, reason: &str) {
    publish_unlocked_ctx(&EventContext::from(auth), report_id, incident_id, reason).await;
}

/// Like [`publish_unlocked`], for callers that already hold an [`EventContext`].
pub async fn publish_unlocked_ctx(ctx: &EventContext, report_id: Uuid, incident_id: Uuid, reason: &str) {
    let payload = json!({ "reportId": report_id.to_string(), "incidentId": incident_id.to_string(), "reason": reason });
    events::publish(ctx, names::INCIDENTS_REPORT_UNLOCKED, payload).await;
}

/// `INCIDENTS_EVENTS.incidentDeleted`: other modules drop what they kept for the incident.
pub async fn publish_deleted(auth: &AuthState, incident_id: Uuid, dispatch_number: &str) {
    let payload = json!({ "incidentId": incident_id.to_string(), "dispatchNumber": dispatch_number });
    events::publish(&EventContext::from(auth), names::INCIDENTS_INCIDENT_DELETED, payload).await;
}

/// `INCIDENTS_EVENTS.incidentBillingReleased`: the incident is released for billing (cost recovery may issue notices).
pub async fn publish_billing_released(auth: &AuthState, incident_id: Uuid, dispatch_number: &str) {
    publish_billing_released_ctx(&EventContext::from(auth), incident_id, dispatch_number).await;
}

/// Like [`publish_billing_released`], for callers that already hold an [`EventContext`] (import runners).
pub async fn publish_billing_released_ctx(ctx: &EventContext, incident_id: Uuid, dispatch_number: &str) {
    let payload = json!({ "incidentId": incident_id.to_string(), "dispatchNumber": dispatch_number });
    events::publish(ctx, names::INCIDENTS_INCIDENT_BILLING_RELEASED, payload).await;
}

/// `INCIDENTS_EVENTS.incidentBillingUnreleased`: the release for billing was taken back.
pub async fn publish_billing_unreleased(auth: &AuthState, incident_id: Uuid, dispatch_number: &str, reason: &str) {
    publish_billing_unreleased_ctx(&EventContext::from(auth), incident_id, dispatch_number, reason).await;
}

/// Like [`publish_billing_unreleased`], for callers that already hold an [`EventContext`].
pub async fn publish_billing_unreleased_ctx(ctx: &EventContext, incident_id: Uuid, dispatch_number: &str, reason: &str) {
    let payload = json!({ "incidentId": incident_id.to_string(), "dispatchNumber": dispatch_number, "reason": reason });
    events::publish(ctx, names::INCIDENTS_INCIDENT_BILLING_UNRELEASED, payload).await;
}

/// `ReportReleasedEvent` from the stored report: the personnel with the computed compensation (the same numbers the
/// report editor shows), the vehicles and the compensation kind of the keyword.
async fn released_payload(ctx: &EventContext, report_id: Uuid, level: &str) -> ApiResult<Value> {
    let auth = AuthState {
        db: ctx.db.clone(),
        config: ctx.config.clone(),
    };
    let row = sqlx::query(
        r#"select r.incident_id, r.department_id, r.unit, r.number, r.alarmed_at, i.dispatch_number, i.alarm_keyword,
                  coalesce(k.compensation_kind, 'incident') as compensation_kind
           from incidents.report r
           join incidents.incident i on i.id = r.incident_id
           left join incidents.alarm_keyword k on k.key = i.alarm_keyword
           where r.id = $1"#,
    )
    .bind(report_id)
    .fetch_optional(ctx.pool())
    .await?
    .ok_or_else(|| ForgaError::new(StatusCode::NOT_FOUND, "incidents.unknownReport"))?;
    let report = crate::report_value(&auth, report_id, None).await?;
    let personnel: Vec<Value> = report
        .get("personnel")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(personnel_entry).collect())
        .unwrap_or_default();
    let vehicle_ids: Vec<Value> = report
        .get("vehicles")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(|v| v.get("vehicleId").cloned()).collect())
        .unwrap_or_default();
    Ok(json!({
        "reportId": report_id.to_string(),
        "incidentId": row.get::<Uuid, _>("incident_id").to_string(),
        "departmentId": row.get::<Option<String>, _>("department_id"),
        "unit": row.get::<Option<String>, _>("unit"),
        "level": level,
        "alarmedAt": iso(row.get("alarmed_at")),
        "dispatchNumber": row.get::<String, _>("dispatch_number"),
        "reportNumber": row.get::<String, _>("number"),
        "alarmKeyword": row.get::<String, _>("alarm_keyword"),
        "compensationKind": row.get::<String, _>("compensation_kind"),
        "personnel": personnel,
        "vehicleIds": vehicle_ids,
    }))
}

/// One person of the report for the event; guests (no `personId`) are left out, like in Nest.
fn personnel_entry(p: &Value) -> Option<Value> {
    let person_id = p.get("personId").and_then(Value::as_str)?;
    let compensation = p.get("compensation").cloned().unwrap_or(Value::Null);
    let field = |name: &str| p.get(name).cloned().unwrap_or(Value::Null);
    let of_compensation = |name: &str| compensation.get(name).cloned().unwrap_or(Value::Null);
    Some(json!({
        "personId": person_id,
        "vehicleId": field("vehicleId"),
        "breathingApparatus": p.get("breathingApparatus").and_then(Value::as_bool).unwrap_or(false),
        "breathingMinutes": field("breathingMinutes"),
        "chemicalSuit": p.get("chemicalSuit").and_then(Value::as_bool).unwrap_or(false),
        "breathingDevice": field("breathingDevice"),
        "from": field("from"),
        "to": field("to"),
        "hours": of_compensation("hours"),
        "rate": of_compensation("rate"),
        "amount": of_compensation("amount"),
        "duringWorkingHours": p.get("duringWorkingHours").and_then(Value::as_bool).unwrap_or(false),
        "lossOfEarnings": p.get("lossOfEarnings").and_then(Value::as_bool).unwrap_or(false),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guests_are_not_part_of_the_event() {
        let guest = json!({ "personId": null, "guestName": "Gast" });
        assert!(personnel_entry(&guest).is_none());
    }

    #[test]
    fn the_person_entry_carries_the_computed_compensation() {
        let person = json!({
            "personId": "p1", "vehicleId": "v1", "breathingApparatus": true, "breathingMinutes": 12, "chemicalSuit": false,
            "breathingDevice": "compressed-air", "from": "2026-07-01T08:00:00.000Z", "to": "2026-07-01T10:00:00.000Z",
            "duringWorkingHours": false, "lossOfEarnings": true,
            "compensation": { "hours": 2.0, "rate": 12.5, "amount": 25.0, "allowances": [], "overridden": false },
        });
        let entry = personnel_entry(&person).unwrap();
        assert_eq!(entry["personId"], "p1");
        assert_eq!((entry["hours"].as_f64(), entry["rate"].as_f64(), entry["amount"].as_f64()), (Some(2.0), Some(12.5), Some(25.0)));
        assert_eq!(entry["lossOfEarnings"], true);
        assert_eq!(entry["breathingDevice"], "compressed-air");
    }
}
