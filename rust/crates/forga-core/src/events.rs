//! In-process domain event bus (Nest `DomainEvents`, `libs/core/core-api/src/lib/events/domain-events.ts`).
//!
//! Publishers call [`publish`] after their transaction has been committed; the handlers registered for the event run
//! one after the other, and a failing handler affects neither the publisher nor the other handlers. A handler that
//! fails twice (one retry, like Nest) is logged and recorded in the audit log as `events.handler-failed` (with event,
//! handler and payload), so derived data never goes missing unnoticed.
//!
//! Modules register their handlers once at startup (`forga_module_*::register_events()`, called from the server's
//! `main`). Handlers run in the process that publishes, whatever `FORGA_RUST_MODULES` says: when this process handles
//! `POST /api/incidents/reports/{id}/release`, Nest never sees the event, so the Rust receivers must act.
//!
//! The payloads are JSON in the shape of the Nest event interfaces (camelCase), see [`names`].
//! Failed handlers become digest tasks via [`crate::core_digest`] (Nest `DomainEvents.failures`).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::AuthState;
use crate::config::Config;
use crate::db::Db;

/// Event names, identical to the Nest `*_EVENTS` constants of the module contracts.
pub mod names {
    /// `INCIDENTS_EVENTS.reportReleased`: `ReportReleasedEvent`.
    pub const INCIDENTS_REPORT_RELEASED: &str = "incidents.report.released";
    /// `INCIDENTS_EVENTS.reportUnlocked`: `ReportUnlockedEvent`; also published when a report is deleted (`reason: "deleted"`).
    pub const INCIDENTS_REPORT_UNLOCKED: &str = "incidents.report.unlocked";
    /// `INCIDENTS_EVENTS.reportSaved`: `ReportSavedEvent`, a report that is not released yet was saved.
    pub const INCIDENTS_REPORT_SAVED: &str = "incidents.report.saved";
    /// `INCIDENTS_EVENTS.incidentCreated`: `IncidentCreatedEvent`.
    pub const INCIDENTS_INCIDENT_CREATED: &str = "incidents.incident.created";
    /// `INCIDENTS_EVENTS.incidentDeleted`: `IncidentDeletedEvent`.
    pub const INCIDENTS_INCIDENT_DELETED: &str = "incidents.incident.deleted";
    /// `INCIDENTS_EVENTS.incidentBillingReleased`: `IncidentBillingReleasedEvent`.
    pub const INCIDENTS_INCIDENT_BILLING_RELEASED: &str = "incidents.incident.billing-released";
    /// `INCIDENTS_EVENTS.incidentBillingUnreleased`: `IncidentBillingUnreleasedEvent`.
    pub const INCIDENTS_INCIDENT_BILLING_UNRELEASED: &str = "incidents.incident.billing-unreleased";
    /// `TRAINING_EVENTS.sessionClosed`: `SessionClosedEvent`.
    pub const TRAINING_SESSION_CLOSED: &str = "training.session.closed";
    /// `TRAINING_EVENTS.sessionReopened`: `SessionReopenedEvent`.
    pub const TRAINING_SESSION_REOPENED: &str = "training.session.reopened";
    /// `RESPIRATORY_PROTECTION_EVENTS.statusChanged`: `StatusChangedEvent` (`personId`, `previous`, `color`).
    pub const RESPIRATORY_STATUS_CHANGED: &str = "respiratory-protection.status.changed";
    /// `EQUIPMENT_EVENTS.statusChanged`.
    pub const EQUIPMENT_ITEM_STATUS_CHANGED: &str = "equipment.item.status-changed";
    /// `EQUIPMENT_EVENTS.defectReported`.
    pub const EQUIPMENT_DEFECT_REPORTED: &str = "equipment.defect.reported";
    /// `COMPENSATION_EVENTS.runClosed`.
    pub const COMPENSATION_RUN_COMPLETED: &str = "compensation.run.completed";
    /// `MASTERDATA_EVENTS.personLeft`.
    pub const MASTERDATA_PERSON_LEFT: &str = "masterdata.person.left";
    /// `MASTERDATA_EVENTS.qualificationChanged`.
    pub const MASTERDATA_QUALIFICATION_CHANGED: &str = "masterdata.person.qualification-changed";
    /// `MASTERDATA_EVENTS.coursePassed`.
    pub const MASTERDATA_COURSE_PASSED: &str = "masterdata.course.passed";
    /// `MASTERDATA_EVENTS.courseRevoked`.
    pub const MASTERDATA_COURSE_REVOKED: &str = "masterdata.course.revoked";
    /// `MASTERDATA_EVENTS.vehicleChanged`: `VehicleChangedEvent` (`vehicleId`, `change`: created, updated, deleted).
    pub const MASTERDATA_VEHICLE_CHANGED: &str = "masterdata.vehicle.changed";
    /// `DUTY_OFFICER_EVENTS.dutyChanged`.
    pub const DUTY_OFFICER_DUTY_CHANGED: &str = "duty-officer.duty.changed";
    /// `PROMOTIONS_EVENTS.executed`.
    pub const PROMOTIONS_LIST_EXECUTED: &str = "promotions.list.executed";
    /// `COST_RECOVERY_EVENTS.noticeIssued`.
    pub const COST_RECOVERY_NOTICE_ISSUED: &str = "cost-recovery.notice.issued";
}

/// What a handler gets next to the payload: the pool and the process configuration (e.g. for mail).
#[derive(Clone)]
pub struct EventContext {
    pub db: Db,
    pub config: Arc<Config>,
}

impl EventContext {
    pub fn new(db: Db, config: Arc<Config>) -> Self {
        Self { db, config }
    }

    pub fn pool(&self) -> &PgPool {
        &self.db.pool
    }
}

impl From<&AuthState> for EventContext {
    fn from(auth: &AuthState) -> Self {
        Self { db: auth.db.clone(), config: auth.config.clone() }
    }
}

pub type EventFuture = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>;
type Handler = Arc<dyn Fn(EventContext, Value) -> EventFuture + Send + Sync>;

struct Registered {
    name: String,
    handler: Handler,
}

/// Result of one [`EventBus::publish`], mostly for tests and logging.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Published {
    pub handled: usize,
    /// Names of handlers that failed twice.
    pub failed: Vec<String>,
}

#[derive(Default)]
pub struct EventBus {
    handlers: RwLock<HashMap<String, Vec<Registered>>>,
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `handler` for `event` under a unique `name` (module and purpose, e.g. `compensation.fromIncident`);
    /// registering the same name again for the event is ignored, so `register_events` may be called repeatedly.
    pub fn subscribe<F, Fut>(&self, event: &str, name: &str, handler: F)
    where
        F: Fn(EventContext, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let Ok(mut map) = self.handlers.write() else { return };
        let list = map.entry(event.to_string()).or_default();
        if list.iter().any(|r| r.name == name) {
            return;
        }
        let handler: Handler = Arc::new(move |ctx, payload| Box::pin(handler(ctx, payload)));
        list.push(Registered { name: name.to_string(), handler });
    }

    /// Names of the handlers registered for the event, in call order.
    pub fn handlers_of(&self, event: &str) -> Vec<String> {
        self.handlers
            .read()
            .map(|m| m.get(event).map(|l| l.iter().map(|r| r.name.clone()).collect()).unwrap_or_default())
            .unwrap_or_default()
    }

    /// Nest `publish`: the handlers run one after the other; each failing handler gets one retry, then the failure is
    /// logged and audited (`events.handler-failed`). Never fails.
    pub async fn publish(&self, ctx: &EventContext, event: &str, payload: Value) -> Published {
        record_for_tests(event, &payload);
        let registered: Vec<(String, Handler)> = self
            .handlers
            .read()
            .map(|m| m.get(event).map(|l| l.iter().map(|r| (r.name.clone(), r.handler.clone())).collect()).unwrap_or_default())
            .unwrap_or_default();
        let mut outcome = Published::default();
        for (name, handler) in registered {
            if handler(ctx.clone(), payload.clone()).await.is_ok() {
                outcome.handled += 1;
                continue;
            }
            // One retry for transient problems (e.g. a lock conflict).
            match handler(ctx.clone(), payload.clone()).await {
                Ok(()) => outcome.handled += 1,
                Err(error) => {
                    tracing::error!(event, handler = %name, error = %error, "event handler failed");
                    record_failure(ctx.pool(), event, &name, &error.to_string(), &payload).await;
                    outcome.failed.push(name);
                }
            }
        }
        outcome
    }
}

/// Audit entry `events.handler-failed` (no user: the publisher's request is already answered).
async fn record_failure(pool: &PgPool, event: &str, handler: &str, error: &str, payload: &Value) {
    let result = sqlx::query(
        r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
           values ($1, now(), null, null, 'events.handler-failed', $2)"#,
    )
    .bind(Uuid::now_v7())
    .bind(json!({ "event": event, "handler": handler, "error": error, "payload": payload }))
    .execute(pool)
    .await;
    if let Err(error) = result {
        tracing::error!(%error, "could not record the failed event handler in the audit log");
    }
}

/// The process-wide bus.
pub fn bus() -> &'static EventBus {
    static BUS: OnceLock<EventBus> = OnceLock::new();
    BUS.get_or_init(EventBus::new)
}

/// `bus().subscribe(…)`.
pub fn subscribe<F, Fut>(event: &str, name: &str, handler: F)
where
    F: Fn(EventContext, Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    bus().subscribe(event, name, handler);
}

/// `bus().publish(…)`: call after the publisher's transaction has been committed.
/// Events published since the start, kept only with the memory mail transport (integration tests read them through
/// `GET /api/core/test-events`).
static TEST_LOG: std::sync::Mutex<Vec<(String, Value)>> = std::sync::Mutex::new(Vec::new());

fn record_for_tests(event: &str, payload: &Value) {
    if std::env::var("FORGA_MAIL_TRANSPORT").is_ok_and(|v| v == "memory") {
        if let Ok(mut log) = TEST_LOG.lock() {
            log.push((event.to_string(), payload.clone()));
        }
    }
}

pub fn test_events() -> Vec<(String, Value)> {
    TEST_LOG.lock().map(|l| l.clone()).unwrap_or_default()
}

pub async fn publish(ctx: &EventContext, event: &str, payload: Value) -> Published {
    bus().publish(ctx, event, payload).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn context() -> EventContext {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://forga:forga@127.0.0.1:1/forga")
            .expect("lazy pool");
        EventContext::new(
            Db { pool },
            Arc::new(Config {
                database_url: String::new(),
                stage: "test".into(),
                public_url: None,
                trust_proxy: None,
                secure_cookies: false,
                secret_key: None,
                setup_token: None,
                listen: String::new(),
                rust_modules: Default::default(),
                login_lock: false,
            }),
        )
    }

    #[tokio::test]
    async fn handlers_run_in_order_with_the_payload() {
        let bus = EventBus::new();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        for name in ["a", "b"] {
            let seen = seen.clone();
            bus.subscribe("x.happened", name, move |_, payload| {
                let seen = seen.clone();
                async move {
                    seen.lock().unwrap().push(format!("{name}:{}", payload["id"]));
                    Ok(())
                }
            });
        }
        // The same name twice is registered once.
        bus.subscribe("x.happened", "a", |_, _| async { Ok(()) });
        assert_eq!(bus.handlers_of("x.happened"), ["a", "b"]);
        let outcome = bus.publish(&context(), "x.happened", json!({ "id": 1 })).await;
        assert_eq!(outcome, Published { handled: 2, failed: vec![] });
        assert_eq!(*seen.lock().unwrap(), ["a:1", "b:1"]);
        assert_eq!(bus.publish(&context(), "nobody.listens", json!({})).await, Published::default());
    }

    #[tokio::test]
    async fn a_failing_handler_is_retried_once_and_does_not_stop_the_others() {
        let bus = EventBus::new();
        let flaky = Arc::new(AtomicUsize::new(0));
        let broken = Arc::new(AtomicUsize::new(0));
        let last = Arc::new(AtomicUsize::new(0));
        {
            let flaky = flaky.clone();
            bus.subscribe("x.happened", "flaky", move |_, _| {
                let flaky = flaky.clone();
                async move {
                    if flaky.fetch_add(1, Ordering::SeqCst) == 0 {
                        anyhow::bail!("lock conflict");
                    }
                    Ok(())
                }
            });
            let broken = broken.clone();
            bus.subscribe("x.happened", "broken", move |_, _| {
                let broken = broken.clone();
                async move {
                    broken.fetch_add(1, Ordering::SeqCst);
                    anyhow::bail!("always")
                }
            });
            let last = last.clone();
            bus.subscribe("x.happened", "last", move |_, _| {
                let last = last.clone();
                async move {
                    last.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            });
        }
        // The audit insert fails here (no database) and is only logged.
        let outcome = bus.publish(&context(), "x.happened", json!({})).await;
        assert_eq!(outcome, Published { handled: 2, failed: vec!["broken".into()] });
        assert_eq!((flaky.load(Ordering::SeqCst), broken.load(Ordering::SeqCst), last.load(Ordering::SeqCst)), (2, 2, 1));
    }
}
