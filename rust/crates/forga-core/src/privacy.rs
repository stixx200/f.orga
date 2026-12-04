//! Nest `ProcessingRestrictions` (Art. 18 GDPR).
//!
//! Restricted persons disappear from lists, search, pickers, deadlines and e-mails. The `privacy`
//! module records the restrictions; while it is inactive (or not installed) nobody is restricted.

use std::collections::HashSet;

use sqlx::PgPool;

use crate::error::ApiResult;
use crate::modules_api;

const MODULE: &str = "privacy";
const TABLE: &str = "privacy.restriction";

async fn table_exists(pool: &PgPool, table: &str) -> bool {
    sqlx::query_scalar::<_, bool>(r#"select to_regclass($1) is not null"#)
        .bind(table)
        .fetch_one(pool)
        .await
        .unwrap_or(false)
}

/// Nest `ProcessingRestrictions.active()`: apply Art. 18 filters only while `privacy` is active
/// and `privacy.restriction` exists.
pub async fn restrictions_apply(pool: &PgPool) -> bool {
    let inactive = modules_api::inactive_ids(pool).await.unwrap_or_default();
    if inactive.contains(MODULE) {
        return false;
    }
    table_exists(pool, TABLE).await
}

/// Nest `ProcessingRestrictions.restrictedIds`: restricted persons among `ids`, or all when `ids`
/// is `None`. Empty while privacy is inactive, the table is missing, or `ids` is an empty slice.
pub async fn restricted_ids(pool: &PgPool, ids: Option<&[String]>) -> ApiResult<HashSet<String>> {
    if let Some(ids) = ids {
        if ids.is_empty() {
            return Ok(HashSet::new());
        }
    }
    if !restrictions_apply(pool).await {
        return Ok(HashSet::new());
    }
    let rows: Vec<String> = match ids {
        None => {
            sqlx::query_scalar("select person_id from privacy.restriction")
                .fetch_all(pool)
                .await?
        }
        Some(ids) => {
            sqlx::query_scalar("select person_id from privacy.restriction where person_id = any($1)")
                .bind(ids)
                .fetch_all(pool)
                .await?
        }
    };
    Ok(rows.into_iter().collect())
}

/// Nest `ProcessingRestrictions.isRestricted`.
pub async fn is_restricted(pool: &PgPool, person_id: &str) -> ApiResult<bool> {
    Ok(restricted_ids(pool, Some(&[person_id.to_string()]))
        .await?
        .contains(person_id))
}

/// SQL `AND` fragment excluding Art. 18 restricted persons; empty when restrictions do not apply.
///
/// `person_id_sql` must be a trusted SQL expression (e.g. `p.id::text`, `i.person_id`).
pub async fn not_restricted_sql(pool: &PgPool, person_id_sql: &str) -> String {
    if restrictions_apply(pool).await {
        format!(
            "and not exists (select 1 from privacy.restriction x where x.person_id = {person_id_sql})"
        )
    } else {
        String::new()
    }
}
