//! E-mail notifications to the holders of a permission (Nest `Notifications`, `tasks/notifications.ts`).
//!
//! Recipients are the active, non-technical users with an e-mail address whose roles grant `permission` brigade-wide
//! or, with a department, in that department (the grants as the roles define them, no step-up: Nest `recipients`).
//! [`notify`] mails each of them, appends the link to the page in f.orga when a public address is configured, and
//! writes one audit entry (`action`, `details`, `recipients`) if at least one mail went out. Failures are logged and
//! never escape: the caller learns the number of mails sent.

use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::auth::AuthState;
use crate::digest::Language;
use crate::error::ApiResult;
use crate::mail::{self, Mail};

/// A user to notify.
#[derive(Debug, Clone)]
pub struct Recipient {
    pub id: Uuid,
    pub username: String,
    pub display_name: String,
    pub email: String,
    pub language: Language,
}

/// Does a grant (`"brigade"` or a list of department IDs) cover the department? Without a department only a
/// brigade-wide grant does.
pub fn grant_covers(grant: &Value, department_id: Option<&str>) -> bool {
    match grant {
        Value::String(s) => s == "brigade",
        Value::Array(items) => department_id.is_some_and(|d| items.iter().any(|v| v.as_str() == Some(d))),
        _ => false,
    }
}

/// Nest `recipients`.
pub async fn recipients(auth: &AuthState, permission: &str, department_id: Option<&str>) -> ApiResult<Vec<Recipient>> {
    let rows = sqlx::query(
        r#"select id, username, display_name, email, language from core."user"
           where active = true and technical = false and email is not null order by username"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    let mut found = Vec::new();
    for row in rows {
        let id: Uuid = row.get("id");
        let held = auth.held_permissions(id).await?;
        if !held.get(permission).is_some_and(|g| grant_covers(g, department_id)) {
            continue;
        }
        found.push(Recipient {
            id,
            username: row.get("username"),
            display_name: row.get("display_name"),
            email: row.get("email"),
            language: Language::parse(&row.get::<String, _>("language")),
        });
    }
    Ok(found)
}

/// Address of a page in f.orga for e-mails; `None` without a configured public address (setting `brigade.publicUrl`,
/// else `FORGA_PUBLIC_URL`).
pub async fn link(auth: &AuthState, path: &str) -> Option<String> {
    let brigade: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'brigade'")
        .fetch_optional(&auth.db.pool)
        .await
        .ok()
        .flatten();
    let base = brigade
        .as_ref()
        .and_then(|b| b.get("publicUrl"))
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .or_else(|| auth.config.public_url.clone())
        .unwrap_or_default();
    let base = base.trim_end_matches('/');
    (base.starts_with("http://") || base.starts_with("https://")).then(|| format!("{base}{path}"))
}

/// What to send: the holders of `permission` (in `department_id`), the text per language and recipient name.
pub struct Notification<'a> {
    pub permission: &'a str,
    pub department_id: Option<&'a str>,
    /// Audit action written after sending, e.g. `respiratory-protection.red-notified`.
    pub action: &'a str,
    pub details: Value,
    /// Page of the app the mail links to.
    pub path: Option<&'a str>,
    /// `(subject, text)` for a language and the recipient's display name.
    pub compose: &'a (dyn Fn(Language, &str) -> (String, String) + Sync),
}

/// Nest `notify`: returns the number of e-mails sent.
pub async fn notify(auth: &AuthState, notification: &Notification<'_>) -> usize {
    match try_notify(auth, notification).await {
        Ok(sent) => sent,
        Err(error) => {
            tracing::error!(action = notification.action, "notification failed: {error:?}");
            0
        }
    }
}

async fn try_notify(auth: &AuthState, notification: &Notification<'_>) -> ApiResult<usize> {
    let recipients = recipients(auth, notification.permission, notification.department_id).await?;
    if recipients.is_empty() {
        return Ok(0);
    }
    let link = match notification.path {
        Some(path) => link(auth, path).await,
        None => None,
    };
    let mut sent = Vec::new();
    for user in &recipients {
        let (subject, text) = (notification.compose)(user.language, &user.display_name);
        let text = match &link {
            Some(link) => format!("{text}\n\n{link}"),
            None => text,
        };
        match mail::send_mail(&auth.db.pool, &auth.config, &Mail::text(user.email.clone(), subject, text)).await {
            Ok(()) => sent.push(user.username.clone()),
            Err(error) => tracing::warn!(
                action = notification.action,
                user = %user.username,
                "notification to the user failed: {error:?}"
            ),
        }
    }
    if !sent.is_empty() {
        let mut details = notification.details.clone();
        if let Some(object) = details.as_object_mut() {
            object.insert("recipients".into(), json!(sent));
        }
        sqlx::query(
            r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
               values ($1, now(), null, null, $2, $3)"#,
        )
        .bind(Uuid::now_v7())
        .bind(notification.action)
        .bind(details)
        .execute(&auth.db.pool)
        .await?;
    }
    Ok(sent.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_cover_departments() {
        assert!(grant_covers(&json!("brigade"), None));
        assert!(grant_covers(&json!("brigade"), Some("d1")));
        assert!(grant_covers(&json!(["d1", "d2"]), Some("d2")));
        assert!(!grant_covers(&json!(["d1"]), Some("d3")));
        // without a department only a brigade-wide grant counts
        assert!(!grant_covers(&json!(["d1"]), None));
        assert!(!grant_covers(&Value::Null, Some("d1")));
    }
}
