//! Nest `RunPersonData` → `ExportRegistry` for mp-feuer.

use forga_core::data_api;
use forga_core::error::ApiResult;
use serde_json::{json, Value};
use sqlx::Row;

/// Nest `ExportRegistry.register('mp-feuer', …)`.
pub fn register_export() {
    data_api::register_export_with_person(
        "mp-feuer",
        |auth, _user| async move { export_all(&auth).await },
        |auth, person_id| async move { export_person(&auth, &person_id).await },
    );
}

async fn export_all(auth: &forga_core::auth::AuthState) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let runs = sqlx::query(
        r#"select id, created_by, status, files, created_at, finished_at
           from mp_feuer.run
           order by created_at"#,
    )
    .fetch_all(pool)
    .await?;
    let datasets = sqlx::query(
        r#"select run_id, profile, row_count, counts, results, position
           from mp_feuer.run_dataset
           order by position"#,
    )
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default);

    let runs: Vec<Value> = runs
        .into_iter()
        .map(|r| {
            let id: uuid::Uuid = r.get("id");
            let created: chrono::DateTime<chrono::Utc> = r.get("created_at");
            let finished: Option<chrono::DateTime<chrono::Utc>> = r.get("finished_at");
            let ds: Vec<Value> = datasets
                .iter()
                .filter(|d| d.get::<uuid::Uuid, _>("run_id") == id)
                .map(|d| {
                    json!({
                        "profile": d.get::<String, _>("profile"),
                        "rowCount": d.get::<i32, _>("row_count"),
                        "counts": d.get::<Option<Value>, _>("counts"),
                        "results": d.get::<Option<Value>, _>("results").unwrap_or(json!([])),
                    })
                })
                .collect();
            json!({
                "id": id.to_string(),
                "createdBy": r.get::<String, _>("created_by"),
                "status": r.get::<String, _>("status"),
                "files": r.get::<Value, _>("files"),
                "createdAt": created.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "finishedAt": finished.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                "datasets": ds,
            })
        })
        .collect();
    Ok(json!({ "runs": runs }))
}

fn name_words(name: &str) -> Vec<String> {
    name.to_lowercase()
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| w.len() > 1)
        .map(str::to_string)
        .collect()
}

fn hits_all(words: &[String], text: &str) -> bool {
    let lower = text.to_lowercase();
    words.iter().all(|w| lower.contains(w))
}

async fn export_person(auth: &forga_core::auth::AuthState, person_id: &str) -> ApiResult<Value> {
    let pool = &auth.db.pool;
    let person = sqlx::query(
        r#"select first_name, last_name from masterdata.person where id::text = $1"#,
    )
    .bind(person_id)
    .fetch_optional(pool)
    .await?;
    let Some(person) = person else {
        return Ok(json!({ "matches": [] }));
    };
    let words = name_words(&format!(
        "{} {}",
        person.get::<String, _>("first_name"),
        person.get::<String, _>("last_name")
    ));
    if words.is_empty() {
        return Ok(json!({ "matches": [] }));
    }

    let datasets = sqlx::query(
        r#"select d.profile, d.results, d.rows, d.run_id, r.created_at
           from mp_feuer.run_dataset d
           join mp_feuer.run r on r.id = d.run_id
           order by d.position"#,
    )
    .fetch_all(pool)
    .await
    .unwrap_or_else(forga_core::error::log_default);

    let mut matches = Vec::new();
    for d in datasets {
        let results = d
            .get::<Option<Value>, _>("results")
            .unwrap_or(json!([]));
        let results = results.as_array().cloned().unwrap_or_default();
        let hit_results: Vec<Value> = results
            .into_iter()
            .filter(|r| {
                r.get("label")
                    .and_then(Value::as_str)
                    .is_some_and(|label| hits_all(&words, label))
            })
            .collect();
        let rows = d.get::<Option<Value>, _>("rows").unwrap_or(json!([]));
        let rows = rows.as_array().cloned().unwrap_or_default();
        let hit_rows: Vec<Value> = rows
            .into_iter()
            .filter(|row| {
                let values = row
                    .get("values")
                    .cloned()
                    .unwrap_or(json!({}));
                let text = match values {
                    Value::Object(map) => map
                        .values()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" "),
                    other => other.to_string(),
                };
                hits_all(&words, &text)
            })
            .collect();
        if hit_results.is_empty() && hit_rows.is_empty() {
            continue;
        }
        let created: chrono::DateTime<chrono::Utc> = d.get("created_at");
        matches.push(json!({
            "runId": d.get::<uuid::Uuid, _>("run_id").to_string(),
            "runCreatedAt": created.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "profile": d.get::<String, _>("profile"),
            "results": hit_results,
            "rows": hit_rows,
        }));
    }
    Ok(json!({ "matches": matches }))
}
