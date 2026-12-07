//! Nest `PrivacyData` → `ExportRegistry` (named `data_export` vs register PDF `register_export`).

use forga_core::data_api::{self, dump_by_person, dump_table};
use forga_core::error::ApiResult;
use serde_json::{json, Value};
use sqlx::Row;

/// Nest `ExportRegistry.register('privacy', …)`.
pub fn register_export() {
    data_api::register_export_with_person(
        "privacy",
        |auth, _user| async move { export_all(&auth).await },
        |auth, person_id| async move { export_person(&auth, &person_id).await },
    );
}

async fn export_all(auth: &forga_core::auth::AuthState) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    // Nest excludes document content (binary PDF).
    Ok(json!({
        "requests": dump_table(pool, "privacy.request", &[], &[]).await?,
        "consents": dump_table(pool, "privacy.consent", &[], &[]).await?,
        "restrictions": dump_table(pool, "privacy.restriction", &[], &[]).await?,
        "information": dump_table(pool, "privacy.information", &[], &[]).await?,
        "noticeAcknowledgements": dump_table(pool, "privacy.notice_acknowledgement", &[], &[]).await?,
        "breaches": dump_table(pool, "privacy.breach", &[], &[]).await?,
        "accessReports": dump_table(pool, "privacy.document", &[], &["content"]).await?,
    }))
}

async fn export_person(auth: &forga_core::auth::AuthState, person_id: &str) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let requests = dump_by_person(pool, "privacy.request", person_id, &[], &[]).await?;
    let privacy_requests: Vec<Value> = requests
        .into_iter()
        .map(|r| {
            let rect = r.get("rectification").cloned().unwrap_or(Value::Null);
            let rectification = match rect {
                Value::Null => Value::Null,
                Value::Object(o) => json!({
                    "area": o.get("area"),
                    "wrong": o.get("wrong"),
                    "correct": o.get("correct"),
                    "correctedAt": o.get("correctedAt"),
                }),
                other => other,
            };
            json!({
                "kind": r.get("kind"),
                "receivedOn": r.get("receivedOn"),
                "channel": r.get("channel"),
                "content": r.get("content"),
                "dueOn": r.get("dueOn"),
                "extendedUntil": r.get("extendedUntil"),
                "status": r.get("status"),
                "closedOn": r.get("closedOn"),
                "rejectionReason": r.get("rejectionReason"),
                "rectification": rectification,
            })
        })
        .collect();

    let consents_raw = dump_by_person(pool, "privacy.consent", person_id, &[], &[]).await?;
    let consents: Vec<Value> = consents_raw
        .into_iter()
        .map(|c| {
            json!({
                "key": c.get("key"),
                "version": c.get("definitionVersion").or_else(|| c.get("version")),
                "title": c.get("title"),
                "text": c.get("text"),
                "givenOn": c.get("givenOn"),
                "givenVia": c.get("givenVia"),
                "withdrawnOn": c.get("withdrawnOn"),
                "withdrawnVia": c.get("withdrawnVia"),
                "supersededOn": c.get("supersededOn"),
            })
        })
        .collect();

    let access_log: Vec<Value> = dump_by_person(pool, "privacy.access_log", person_id, &[], &[])
        .await?
        .into_iter()
        .map(|a| {
            json!({
                "userId": a.get("userId"),
                "area": a.get("area"),
                "day": a.get("day"),
                "count": a.get("count"),
            })
        })
        .collect();

    let restriction = dump_by_person(pool, "privacy.restriction", person_id, &[], &[])
        .await?
        .into_iter()
        .next()
        .map(|r| {
            json!({
                "restrictedAt": r.get("restrictedAt"),
                "reason": r.get("reason"),
                "until": r.get("until"),
            })
        });

    let information = dump_by_person(pool, "privacy.information", person_id, &[], &[])
        .await?
        .into_iter()
        .next()
        .map(|i| {
            json!({
                "informedOn": i.get("informedOn"),
                "via": i.get("via"),
            })
        });

    let user_ids: Vec<String> = sqlx::query_scalar(
        r#"select id::text from core."user" where person_id::text = $1"#,
    )
    .bind(person_id)
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default);

    let acknowledgements = if user_ids.is_empty() {
        vec![]
    } else {
        sqlx::query(
            r#"select user_id::text as user_id, version, acknowledged_at
               from privacy.notice_acknowledgement
               where user_id = any($1)"#,
        )
        .bind(&user_ids)
        .fetch_all(pool)
        .await
        .unwrap_or_else(forga_core::error::log_default)
        .into_iter()
        .map(|r| {
            let at: chrono::DateTime<chrono::Utc> = r.get("acknowledged_at");
            json!({
                "userId": r.get::<String, _>("user_id"),
                "version": r.get::<i32, _>("version"),
                "acknowledgedAt": at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            })
        })
        .collect()
    };

    Ok(json!({
        "privacyRequests": privacy_requests,
        "consents": consents,
        "accessLog": access_log,
        "restriction": restriction,
        "information": information,
        "noticeAcknowledgements": acknowledgements,
    }))
}
