//! Publisher for `duty-officer.duty.changed` (Nest `DutyEvents.changed` / `republish`).

use forga_core::auth::AuthState;
use forga_core::db::Db;
use forga_core::events::{self, names, EventContext};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use std::sync::Arc;
use uuid::Uuid;

use crate::compensation::{duty_compensation, DutyKind};

/// German name of a duty kind from settings (`name.de`), else the key (Nest `DutyEvents.changed`).
pub fn kind_name_de(kinds_json: &[Value], key: &str) -> String {
    kinds_json
        .iter()
        .find(|k| k.get("key").and_then(Value::as_str) == Some(key))
        .and_then(|k| k.get("name"))
        .and_then(|name| name.get("de").and_then(Value::as_str).or_else(|| name.get("en").and_then(Value::as_str)))
        .unwrap_or(key)
        .to_string()
}

pub fn kinds_from_settings(value: &Value) -> (Vec<DutyKind>, Vec<Value>) {
    let raw = value
        .get("dutyKinds")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let kinds = raw
        .iter()
        .filter_map(|k| {
            let key = k.get("key")?.as_str()?.to_string();
            let unit = k.get("unit").and_then(|v| v.as_str()).unwrap_or("full-day").to_string();
            let rates = k
                .get("rates")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|r| Some((r.get("validFrom")?.as_str()?.to_string(), r.get("amountPerDay")?.as_f64()?)))
                .collect();
            Some(DutyKind { key, unit, rates })
        })
        .collect();
    (kinds, raw)
}

async fn settings(pool: &PgPool) -> anyhow::Result<Value> {
    let value: Option<Value> =
        sqlx::query_scalar(r#"select value from core.setting where section = 'duty-officer.general'"#)
            .fetch_optional(pool)
            .await?;
    Ok(value.unwrap_or_else(|| json!({})))
}

/// Nest `DutyChangedEvent` payload for one duty row.
pub fn changed_payload(row: &sqlx::postgres::PgRow, kinds: &[DutyKind], kinds_json: &[Value], deleted: bool) -> Value {
    let from: chrono::DateTime<chrono::Utc> = row.get("from");
    let to: chrono::DateTime<chrono::Utc> = row.get("to");
    let from_iso = from.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let to_iso = to.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let kind: String = row.get("kind");
    let comp = duty_compensation(&from_iso, &to_iso, &kind, kinds);
    json!({
        "dutyId": row.get::<Uuid, _>("id").to_string(),
        "personId": row.get::<String, _>("person_id"),
        "kindName": kind_name_de(kinds_json, &kind),
        "from": from_iso,
        "to": to_iso,
        "days": comp.days,
        "rate": comp.rate,
        "amount": comp.amount,
        "deleted": deleted,
    })
}

async fn publish_rows(ctx: &EventContext, rows: &[sqlx::postgres::PgRow], deleted: bool) -> anyhow::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let settings = settings(ctx.pool()).await?;
    let (kinds, kinds_json) = kinds_from_settings(&settings);
    for row in rows {
        let payload = changed_payload(row, &kinds, &kinds_json, deleted);
        events::publish(ctx, names::DUTY_OFFICER_DUTY_CHANGED, payload).await;
    }
    Ok(())
}

/// Publishes deleted duties with an existing event context (deletion of entries removed from an imported calendar).
pub async fn publish_deleted_rows(ctx: &EventContext, rows: &[sqlx::postgres::PgRow]) {
    if let Err(error) = publish_rows(ctx, rows, true).await {
        tracing::error!(%error, "publishing duty-officer.duty.changed (deleted) failed");
    }
}

/// Publishes after create / update / import (Nest `DutyEvents.changed(duties)`).
pub async fn publish_changed(auth: &AuthState, rows: &[sqlx::postgres::PgRow]) {
    let ctx = EventContext::from(auth);
    if let Err(error) = publish_rows(&ctx, rows, false).await {
        tracing::error!(%error, "publishing duty-officer.duty.changed failed");
    }
}

/// Publishes a deleted duty (Nest `DutyEvents.changed([duty], true)`).
pub async fn publish_deleted(auth: &AuthState, row: &sqlx::postgres::PgRow) {
    let ctx = EventContext::from(auth);
    if let Err(error) = publish_rows(&ctx, std::slice::from_ref(row), true).await {
        tracing::error!(%error, "publishing duty-officer.duty.changed (deleted) failed");
    }
}

/// Publishes the duties of a period again (Nest `DutyEvents.republish`).
pub async fn republish(auth: &AuthState, from: &str, to: &str) -> Result<usize, sqlx::Error> {
    let rows = sqlx::query(
        r#"select id, person_id, kind, "from", "to", notes, external_uid, version
           from duty_officer.duty_assignment
           where "to" > ($1::date)::timestamptz
             and "from" < (($2::date) + 1)::timestamptz
           order by "from" asc"#,
    )
    .bind(from)
    .bind(to)
    .fetch_all(&auth.db.pool)
    .await?;
    let count = rows.len();
    publish_changed(auth, &rows).await;
    Ok(count)
}

/// Publishes after a roster import (no `AuthState`; Nest still fires `duty.changed`).
pub async fn publish_changed_for_pool(pool: &PgPool, rows: &[sqlx::postgres::PgRow]) {
    let config = match forga_core::config::Config::from_env() {
        Ok(c) => Arc::new(c),
        Err(_) => Arc::new(forga_core::config::Config {
            database_url: String::new(),
            stage: "production".into(),
            public_url: None,
            trust_proxy: None,
            secure_cookies: false,
            secret_key: None,
            setup_token: None,
            listen: String::new(),
            rust_modules: Default::default(),
            login_lock: false,
        }),
    };
    let ctx = EventContext::new(Db { pool: pool.clone() }, config);
    if let Err(error) = publish_rows(&ctx, rows, false).await {
        tracing::error!(%error, "publishing duty-officer.duty.changed after import failed");
    }
}
