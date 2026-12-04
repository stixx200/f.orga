//! Domain events of the training module (Nest `SessionsService.publishClosed` / reopen,
//! contracts `training-contracts` `TRAINING_EVENTS` / `SessionClosedEvent`).
//!
//! Published on the in-process bus of `forga_core::events` after the change has been committed.
//! Payloads are the camelCase JSON of the Nest event interfaces. Equipment (`afterSession`),
//! compensation and respiratory protection subscribe to these names.

use forga_core::auth::AuthState;
use forga_core::events::{self, names, EventContext};
use forga_core::validate::berlin_date;
use serde_json::{json, Value};
use uuid::Uuid;

use chrono::{DateTime, Utc};

/// One present attendance row for [`SessionClosedEvent`].
pub struct ClosedAttendance<'a> {
    pub person_id: &'a str,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub breathing_apparatus: bool,
    pub injured: bool,
    pub kilojoules: Option<i32>,
    pub passed: Option<bool>,
}

/// Nest `SessionClosedEvent` JSON (equipment needs at least `sessionId` + `startsAt`).
pub fn closed_payload(
    session_id: Uuid,
    kind: &str,
    title: &str,
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
    department_ids: &[String],
    category: &str,
    compensation: &str,
    record: Option<&str>,
    present: &[ClosedAttendance<'_>],
) -> Value {
    let date = berlin_date(starts_at);
    let attendances: Vec<Value> = present
        .iter()
        .map(|a| {
            let minutes = (a.to - a.from).num_minutes().max(0);
            json!({
                "personId": a.person_id,
                "from": iso(a.from),
                "to": iso(a.to),
                "minutes": minutes,
                "breathingApparatus": a.breathing_apparatus,
                "injured": a.injured,
            })
        })
        .collect();
    let records: Vec<Value> = match record {
        None => vec![],
        Some(kind) => present
            .iter()
            // Runs that did not pass are no evidence (Nest `publishClosed`).
            .filter(|a| (kind != "stress-exercise" && kind != "training-track") || a.passed != Some(false))
            .map(|a| {
                json!({
                    "personId": a.person_id,
                    "kind": kind,
                    "date": date,
                    "kilojoules": a.kilojoules,
                    "passed": a.passed,
                })
            })
            .collect(),
    };
    json!({
        "sessionId": session_id.to_string(),
        "type": kind,
        "title": title,
        "startsAt": iso(starts_at),
        "endsAt": iso(ends_at),
        "departmentIds": department_ids,
        "category": category,
        "compensation": compensation,
        "attendances": attendances,
        "records": records,
    })
}

/// `TRAINING_EVENTS.sessionClosed` after a session was closed (or republished).
pub async fn publish_closed(auth: &AuthState, payload: Value) {
    events::publish(&EventContext::from(auth), names::TRAINING_SESSION_CLOSED, payload).await;
}

/// `TRAINING_EVENTS.sessionReopened`: receivers withdraw what they derived until it is closed again.
pub async fn publish_reopened(auth: &AuthState, session_id: Uuid) {
    let payload = json!({ "sessionId": session_id.to_string() });
    events::publish(&EventContext::from(auth), names::TRAINING_SESSION_REOPENED, payload).await;
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_payload_matches_nest_shape() {
        let starts = DateTime::parse_from_rfc3339("2026-03-15T18:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc);
        let ends = starts + chrono::Duration::hours(2);
        let from = starts;
        let to = ends;
        let present = [ClosedAttendance {
            person_id: "p1",
            from,
            to,
            breathing_apparatus: true,
            injured: false,
            kilojoules: Some(80),
            passed: Some(true),
        }];
        let payload = closed_payload(
            Uuid::nil(),
            "stress",
            "Übung",
            starts,
            ends,
            &["d1".into()],
            "training",
            "training",
            Some("stress-exercise"),
            &present,
        );
        assert_eq!(payload["sessionId"], Uuid::nil().to_string());
        assert_eq!(payload["startsAt"], "2026-03-15T18:00:00.000Z");
        assert_eq!(payload["attendances"][0]["minutes"], 120);
        assert_eq!(payload["attendances"][0]["breathingApparatus"], true);
        assert_eq!(payload["records"][0]["kind"], "stress-exercise");
        assert_eq!(payload["records"][0]["date"], "2026-03-15");
        assert_eq!(payload["records"][0]["kilojoules"], 80);
    }

    #[test]
    fn failed_stress_run_is_not_a_record() {
        let starts = DateTime::parse_from_rfc3339("2026-03-15T18:00:00.000Z")
            .unwrap()
            .with_timezone(&Utc);
        let present = [ClosedAttendance {
            person_id: "p1",
            from: starts,
            to: starts + chrono::Duration::hours(1),
            breathing_apparatus: false,
            injured: false,
            kilojoules: None,
            passed: Some(false),
        }];
        let payload = closed_payload(
            Uuid::nil(),
            "stress",
            "Übung",
            starts,
            starts + chrono::Duration::hours(1),
            &[],
            "training",
            "none",
            Some("stress-exercise"),
            &present,
        );
        assert!(payload["records"].as_array().unwrap().is_empty());
        assert_eq!(payload["attendances"].as_array().unwrap().len(), 1);
    }
}
