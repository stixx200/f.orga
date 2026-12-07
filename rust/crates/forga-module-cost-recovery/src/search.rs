//! Global search for cost notices (Nest `NoticesService.search` → `SearchRegistry`).

use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::data_api;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::reads::{fetch_notices, notice_matches, NoticeFilter};
use crate::write::READ;

fn german_date(iso_day: &str) -> String {
    let parts: Vec<&str> = iso_day.split('-').collect();
    if parts.len() == 3 {
        format!("{}.{}.{}", parts[2], parts[1], parts[0])
    } else {
        iso_day.to_string()
    }
}

fn berlin_date(at: DateTime<Utc>) -> String {
    at.with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

fn berlin_today() -> String {
    Utc::now().with_timezone(&Berlin).format("%Y-%m-%d").to_string()
}

/// Nest `SearchRegistry.register('cost-recovery', …)`.
pub fn register_search() {
    data_api::register_search("cost-recovery", |auth, user, query| async move {
        search_notices(&auth, &user, &query).await
    });
}

async fn search_notices(auth: &AuthState, user: &AuthedUser, query: &str) -> Vec<Value> {
    if !AuthState::can(user, READ) {
        return vec![];
    }
    // Nest `words(query)` (no 8-cap) before `find({ q })`.
    if crate::reads::notice_words(query).is_empty() {
        return vec![];
    }
    let today = berlin_today();
    // Nest `find({ q })`: SQL status/year/ids (none here) + in-memory join-style `q` on debtors JSON.
    // Soft ILIKE prefilter in `fetch_notices` narrows rows; `notice_matches` keeps Nest join-style fidelity.
    let filter = NoticeFilter {
        q: Some(query.to_string()),
        ..Default::default()
    };
    let Ok(rows) = fetch_notices(&auth.db.pool, &filter).await else {
        return vec![];
    };
    rows.iter()
        .filter(|r| notice_matches(r, &filter, &today))
        .filter(|r| r.get::<String, _>("status") != "discarded")
        .take(6)
        .map(|r| {
            let id = r.get::<Uuid, _>("id").to_string();
            let number: String = r.get("number");
            let debtors: Value = r.get("debtors");
            let debtor_names = debtors
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|d| d.get("name").and_then(Value::as_str))
                        .filter(|n| !n.is_empty())
                        .collect::<Vec<_>>()
                        .join("; ")
                })
                .unwrap_or_default();
            let title = [number.as_str(), debtor_names.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            let alarmed: DateTime<Utc> = r.get("alarmed_at");
            let description = format!(
                "{} {} · {}",
                r.get::<String, _>("dispatch_number"),
                r.get::<String, _>("alarm_keyword"),
                german_date(&berlin_date(alarmed))
            );
            json!({
                "id": id,
                "group": { "de": "Kostenbescheide", "en": "Cost notices" },
                "title": title,
                "description": description,
                "to": format!("/cost-recovery/notices/{id}"),
            })
        })
        .collect()
}
