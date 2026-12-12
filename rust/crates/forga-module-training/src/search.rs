//! Global search for training sessions (Nest `TrainingData.search` → `SearchRegistry`).

use chrono::{DateTime, Utc};
use chrono_tz::Europe::Berlin;
use forga_core::access::grant;
use forga_core::access::Grant;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::data_api;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

const READ: &str = "training.read";

/// Nest `SearchRegistry.register('training', …)`.
pub fn register_search() {
    data_api::register_search("training", |auth, user, query| async move {
        search_sessions(&auth, &user, &query).await
    });
}

async fn search_sessions(auth: &AuthState, user: &AuthedUser, query: &str) -> Vec<Value> {
    let depts = match grant(user, READ) {
        Some(Grant::Brigade) => None,
        Some(Grant::Departments(ids)) if !ids.is_empty() => Some(ids),
        _ => return vec![],
    };
    // Nest `wordsWhere(query, ['title', 'topic'])` + `limit: 6` in SQL.
    let Some(words) = data_api::words_where_sql(query, &["title", "topic"], 2) else {
        return vec![];
    };
    let limit_param = words.next_param();
    let sql = format!(
        r#"select id, title, topic, starts_at, department_ids
           from training.session
           where ($1::text[] is null or department_ids && $1)
             and {}
           order by starts_at desc
           limit ${limit_param}"#,
        words.sql
    );
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(depts.as_ref());
    for like in &words.likes {
        q = q.bind(like);
    }
    q = q.bind(6i64);
    let Ok(rows) = q.fetch_all(&auth.db.pool).await else {
        return vec![];
    };
    rows.into_iter()
        .map(|r| {
            let id = r.get::<Uuid, _>("id").to_string();
            let title: String = r.get("title");
            let starts: DateTime<Utc> = r.get("starts_at");
            let description = starts.with_timezone(&Berlin).format("%d.%m.%Y").to_string();
            json!({
                "id": id,
                "group": { "de": "Dienste", "en": "Sessions" },
                "title": title,
                "description": description,
                "to": format!("/training/sessions/{id}"),
            })
        })
        .collect()
}
