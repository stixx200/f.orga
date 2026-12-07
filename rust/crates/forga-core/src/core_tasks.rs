//! Nest `TasksController`: `GET /api/core/tasks`, `POST /api/core/tasks/digest`.

use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use serde::Deserialize;
use serde_json::{json, Value};
use crate::auth::AuthState;
use crate::digest::{self, DeadlineInput, Outcome, Stage, UserScope};
use crate::error::{ApiResult, ForgaError};
use crate::guard::{require_csrf_for, require_permission, require_user};
use crate::validate::berlin_today;

const SETTINGS_MANAGE: &str = "core.settings.manage";

#[derive(Debug, Deserialize)]
pub struct TasksQuery {
    #[serde(default, rename = "asOf")]
    as_of: Option<String>,
    #[serde(default)]
    all: Option<String>,
}

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .route("/api/core/tasks", get(list_tasks))
        .route("/api/core/tasks/digest", post(send_digest))
        .with_state(auth)
}

fn stage_str(stage: Stage) -> &'static str {
    match stage {
        Stage::Upcoming => "upcoming",
        Stage::Due => "due",
        Stage::Overdue => "overdue",
    }
}

async fn collect_batches(auth: &AuthState, as_of: &str) -> ApiResult<Vec<(String, Vec<DeadlineInput>)>> {
    let inactive: HashSet<String> =
        sqlx::query_scalar::<_, String>("select id from core.module where active = false")
            .fetch_all(&auth.db.pool)
            .await?
            .into_iter()
            .collect();
    Ok(digest::deadline_batches(&auth.db, as_of, &inactive)
        .await
        .map_err(|e| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("internal.error:{e}")))?)
}

async fn list_tasks(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<TasksQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let as_of = query
        .as_of
        .as_deref()
        .filter(|d| d.len() == 10 && chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok())
        .map(str::to_string)
        .unwrap_or_else(berlin_today);
    let restricted = crate::privacy::restricted_ids(&auth.db.pool, None)
        .await
        .unwrap_or_else(crate::error::log_default);
    let inactive: HashSet<String> =
        sqlx::query_scalar::<_, String>("select id from core.module where active = false")
            .fetch_all(&auth.db.pool)
            .await?
            .into_iter()
            .collect();
    let batches = collect_batches(&auth, &as_of).await?;
    // Nest `can`/`grant` vs `holds`/`heldGrant` when DeadlineInput.held.
    let scope = UserScope::from_session(
        user.permissions.clone(),
        user.locked_permissions.clone(),
        user.person_id.clone(),
    );
    let mut tasks = Vec::new();
    for (module, inputs) in &batches {
        if inactive.contains(module) {
            continue;
        }
        for input in inputs {
            let person_id = input.person_id.clone().or_else(|| {
                if input.subject_type == "masterdata.person" || input.subject_type == "core.me" {
                    Some(input.subject_id.clone())
                } else {
                    None
                }
            });
            if person_id.as_ref().is_some_and(|p| restricted.contains(p)) {
                continue;
            }
            let lead_start = {
                let Ok(d) = chrono::NaiveDate::parse_from_str(&input.due_on, "%Y-%m-%d") else {
                    continue;
                };
                (d - chrono::Duration::days(input.lead_days))
                    .format("%Y-%m-%d")
                    .to_string()
            };
            if lead_start.as_str() > as_of.as_str() {
                continue;
            }
            let permitted = input.permissions.iter().any(|p| {
                let map = if input.held {
                    &scope.held_permissions
                } else {
                    &scope.permissions
                };
                if input.department_ids.is_empty() {
                    matches!(map.get(p), Some(Value::String(s)) if s == "brigade")
                } else {
                    input.department_ids.iter().any(|d| match map.get(p) {
                        Some(Value::String(s)) => s == "brigade",
                        Some(Value::Array(items)) => items.iter().any(|v| v.as_str() == Some(d.as_str())),
                        _ => false,
                    })
                }
            });
            let responsible = permitted
                && input.person_ids.as_ref().map_or(true, |ids| {
                    user.person_id.as_ref().is_some_and(|me| ids.contains(me))
                });
            if !responsible {
                continue;
            }
            let stage = digest::stage_of(&input.due_on, &as_of);
            let mut item = json!({
                "id": format!("{module}.{}", input.id),
                "module": module,
                "kind": input.kind,
                "title": { "de": input.title.de, "en": input.title.en },
                "subject": {
                    "type": input.subject_type,
                    "id": input.subject_id,
                    "label": input.subject_label,
                },
                "dueOn": input.due_on,
                "stage": stage_str(stage),
            });
            if let Some(group) = &input.group {
                item["group"] = json!({ "de": group.de, "en": group.en });
            }
            if let Some(to) = &input.to {
                item["to"] = json!(to);
            }
            if input.health {
                item["health"] = json!(true);
            }
            tasks.push((input.due_on.clone(), item["id"].as_str().unwrap_or("").to_string(), item));
        }
    }
    tasks.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut items: Vec<Value> = tasks.into_iter().map(|(_, _, v)| v).collect();
    if query.all.as_deref() != Some("true") {
        let hidden: Value = sqlx::query_scalar(r#"select hidden_tasks from core."user" where id = $1"#)
            .bind(user.id)
            .fetch_one(&auth.db.pool)
            .await?;
        let hidden: HashSet<String> = hidden
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        if !hidden.is_empty() {
            items.retain(|t| {
                let module = t.get("module").and_then(Value::as_str).unwrap_or("");
                let kind = t.get("kind").and_then(Value::as_str).unwrap_or("");
                !hidden.contains(module) && !hidden.contains(&format!("{module}:{kind}"))
            });
        }
    }
    Ok(Json(Value::Array(items)))
}

async fn send_digest(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, SETTINGS_MANAGE).await?;
    let as_of = berlin_today();
    let outcome = digest::send(&auth.db, &Arc::clone(&auth.config), &as_of, true)
        .await
        .map_err(|e| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("internal.error:{e}")))?;
    let sent = match outcome {
        Outcome::Sent { sent, .. } => sent,
        _ => 0,
    };
    Ok(Json(json!({ "sent": sent })))
}
