//! Shared helpers of the respiratory-protection import runners (Nest `person-match.ts` and friends).

use axum::http::StatusCode;
use chrono::Utc;
use chrono_tz::Europe::Berlin;
use forga_core::access::can_for_departments;
use forga_core::auth::AuthedUser;
use forga_core::import_normalize::{name_key, unique_by_name};
use forga_core::import_run::ImportRunError;
use serde_json::{json, Value};
use sqlx::{PgConnection, PgPool, Row};

pub fn internal<E: std::fmt::Debug>(error: E) -> ImportRunError {
    tracing::error!(?error, "import step failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal")
}

/// Today in Europe/Berlin as `YYYY-MM-DD` (Nest `berlinDate()`).
pub fn berlin_today() -> String {
    Utc::now()
        .with_timezone(&Berlin)
        .format("%Y-%m-%d")
        .to_string()
}

/// A member of the brigade (not restricted, Art. 18) for matching by name.
pub struct Member {
    id: String,
    key: String,
    /// Has a membership today.
    current: bool,
}

/// Persons with a membership (flagged if it is current today), without restricted ones while privacy is active.
pub async fn members_today(pool: &PgPool, today: &str) -> Result<Vec<Member>, ImportRunError> {
    let not_restricted = forga_core::privacy::not_restricted_sql(pool, "p.id::text").await;
    Ok(sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"select p.id::text as id, p.first_name, p.last_name,
                  bool_or(m."from"::text <= $1 and (m."to" is null or m."to"::text >= $1)) as current
           from masterdata.person p
           join masterdata.membership m on m.person_id = p.id
           where true {not_restricted}
           group by p.id, p.first_name, p.last_name
           order by 1"#,
    )))
    .bind(today)
    .fetch_all(pool)
    .await
    .map_err(internal)?
    .into_iter()
    .map(|r| {
        let first: String = r.get("first_name");
        let last: String = r.get("last_name");
        Member {
            id: r.get("id"),
            key: name_key(&format!("{last} {first}")),
            current: r.get("current"),
        }
    })
    .collect())
}

/// Current department IDs of a person (Nest `PersonSnapshot.departmentIds` for evidence.can).
pub async fn department_ids_of(
    tx: &mut PgConnection,
    person_id: &str,
    today: &str,
) -> Result<Vec<String>, ImportRunError> {
    sqlx::query_scalar(
        r#"select department_id::text from masterdata.membership
           where person_id::text = $1 and "from"::text <= $2 and ("to" is null or "to"::text >= $2)
           order by "from", id"#,
    )
    .bind(person_id)
    .bind(today)
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)
}

/// Nest `EvidenceService.can(user, permission, person)`.
pub fn can_evidence(user: &AuthedUser, permission: &str, department_ids: &[String]) -> bool {
    can_for_departments(user, permission, department_ids)
}

/// Person of an import row: by personnel number, else by name ("Last, First" or "First Last") among the members.
pub async fn match_person(
    tx: &mut PgConnection,
    members: &[Member],
    personnel_number: &str,
    person_name: &str,
) -> Result<Option<String>, ImportRunError> {
    if !personnel_number.is_empty() {
        return sqlx::query_scalar::<_, String>(
            r#"select id::text from masterdata.person where personnel_number = $1"#,
        )
        .bind(personnel_number)
        .fetch_optional(&mut *tx)
        .await
        .map_err(internal);
    }
    let wanted = name_key(person_name);
    // Nobody today: a name that is unique among all persons with a membership still counts.
    Ok(members
        .iter()
        .find(|m| m.current && m.key == wanted)
        .map(|m| m.id.clone())
        .or_else(|| unique_by_name(&wanted, members.iter().map(|m| (m.key.clone(), m.id.clone())))))
}

/// A row result with one error message.
pub fn error_row(row: u32, label: &str, code: &str, params: Value) -> Value {
    json!({ "row": row, "action": "error", "label": label, "messages": [{ "code": code, "params": params }] })
}
