//! Database-backed rate limits matching Nest `rate-limits.ts`.

use chrono::{Duration, Utc};
use sqlx::Row;

use crate::db::Db;
use crate::error::ApiResult;
use crate::password::hash_secret;

pub struct RateLimitRule {
    pub limit: i32,
    pub window_ms: i64,
    pub block_ms: Option<i64>,
}

/// Nest login: 5 failures in 15 minutes → block 60 seconds (`limit: 4` means 5th fails).
pub const LOGIN_RULE: RateLimitRule = RateLimitRule {
    limit: 4,
    window_ms: 15 * 60_000,
    block_ms: Some(60_000),
};

fn entry_id(scope: &str, key: &str) -> String {
    hash_secret(&format!("{scope}:{key}"))
}

pub async fn blocked(db: &Db, scope: &str, key: &str) -> ApiResult<bool> {
    let id = entry_id(scope, key);
    let now = Utc::now();
    // `blocked_until` is null until the limit is exceeded. Do not use
    // `query_scalar::<DateTime>().fetch_optional()` — a present row with a null
    // column is an UnexpectedNullError (sqlx treats the Option as "row missing").
    let row = sqlx::query(r#"select blocked_until from core.rate_limit where id = $1"#)
        .bind(&id)
        .fetch_optional(&db.pool)
        .await?;
    let until: Option<chrono::DateTime<Utc>> = match row {
        Some(r) => r.get("blocked_until"),
        None => None,
    };
    Ok(until.map(|t| t > now).unwrap_or(false))
}

/// Returns `true` if the event is allowed; `false` if blocked / over limit.
pub async fn hit(db: &Db, scope: &str, key: &str, rule: &RateLimitRule) -> ApiResult<bool> {
    let id = entry_id(scope, key);
    let now = Utc::now();
    let window_end = now - Duration::milliseconds(rule.window_ms);
    let row = sqlx::query(
        r#"insert into core.rate_limit (id, scope, count, window_start, blocked_until, updated_at)
           values ($1, $2, 1, $3, null, $3)
           on conflict (id) do update set
             count = case when core.rate_limit.window_start <= $4 then 1 else core.rate_limit.count + 1 end,
             window_start = case when core.rate_limit.window_start <= $4 then excluded.window_start else core.rate_limit.window_start end,
             updated_at = excluded.updated_at
           returning count, blocked_until"#,
    )
    .bind(&id)
    .bind(scope)
    .bind(now)
    .bind(window_end)
    .fetch_one(&db.pool)
    .await?;
    let count: i32 = row.get("count");
    let blocked_until: Option<chrono::DateTime<Utc>> = row.get("blocked_until");
    if blocked_until.map(|t| t > now).unwrap_or(false) {
        return Ok(false);
    }
    if count <= rule.limit {
        return Ok(true);
    }
    if let Some(block_ms) = rule.block_ms {
        let until = now + Duration::milliseconds(block_ms);
        sqlx::query(r#"update core.rate_limit set blocked_until = $1 where id = $2"#)
            .bind(until)
            .bind(&id)
            .execute(&db.pool)
            .await?;
    }
    Ok(false)
}

pub async fn reset(db: &Db, scope: &str, key: &str) -> ApiResult<()> {
    let id = entry_id(scope, key);
    sqlx::query(r#"delete from core.rate_limit where id = $1"#)
        .bind(&id)
        .execute(&db.pool)
        .await?;
    Ok(())
}
