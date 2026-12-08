//! The directory (Active Directory) in the sign-in of f.orga: which accounts it verifies and how the typed
//! name finds the f.orga account. The LDAP part is in `directory`.

use sqlx::Row;
use uuid::Uuid;

use crate::auth::AuthState;
use crate::directory::{self, DirectoryError, DirectorySettings, LoginName};
use crate::error::ApiResult;
use crate::oidc::is_administrator_account;

/// An f.orga account the directory verifies, with the outcome of the check.
pub enum DirectoryCheck {
    /// The directory does not verify this account: the local password counts.
    NotBound,
    /// The directory verified the typed password.
    Accepted,
    /// The directory refused; the key is for the audit log.
    Refused(&'static str),
}

/// Whether the directory verifies the account (see `AuthState::directory_binds`), for callers without an `AuthState`.
pub async fn directory_binds_in(pool: &sqlx::PgPool, settings: &DirectorySettings, user_id: Uuid) -> ApiResult<bool> {
    if !settings.usable() {
        return Ok(false);
    }
    if settings.binds_account(user_id, false) {
        let excluded = is_administrator_account(&crate::auth::load_held_permissions(pool, user_id).await?);
        return Ok(settings.binds_account(user_id, excluded));
    }
    Ok(false)
}

/// The directory entry that verified the password must be the account: its logon name (`sAMAccountName`) or UPN is
/// the user name of the account, or its e-mail address is the one of the account. A typed `name@suffix` that only
/// found the account by e-mail does not make a directory user another f.orga user.
fn identity_matches(identity: &directory::DirectoryIdentity, username: &str, email: Option<&str>) -> bool {
    let same = |a: &str, b: &str| !a.is_empty() && a.eq_ignore_ascii_case(b);
    if same(&identity.sam_account_name, username) || identity.user_principal_name.as_deref().is_some_and(|u| same(u, username)) {
        return true;
    }
    match (identity.mail.as_deref(), email) {
        (Some(m), Some(e)) => same(m, e),
        _ => false,
    }
}

impl AuthState {
    /// Settings of the directory (the service account password decrypted).
    pub async fn directory_settings(&self) -> ApiResult<DirectorySettings> {
        Ok(DirectorySettings::load(&self.db.pool, self.config.secret_key.as_deref()).await?)
    }

    /// Whether the directory verifies the account: listed (or all, in the mode `all`) and not an administrator
    /// account (those stay local).
    pub async fn directory_binds(&self, settings: &DirectorySettings, user_id: Uuid) -> ApiResult<bool> {
        directory_binds_in(&self.db.pool, settings, user_id).await
    }

    /// The f.orga account for a typed name that is not a user name as it is (`DOMAIN\name`, `name@domain`, other
    /// spelling of the logon name): by user name, and for `name@domain` also by e-mail address. Exactly one
    /// active, non-technical account must match.
    pub async fn find_account_for_directory_name(&self, login: &LoginName) -> ApiResult<Option<(Uuid, Option<String>)>> {
        let upn = login.upn.clone().unwrap_or_else(|| login.sam.clone());
        let rows = sqlx::query(
            r#"select id, password_hash from core."user"
               where active = true and technical = false
                 and (lower(username) = lower($1) or lower(username) = lower($2)
                      or ($3 and lower(email) = lower($2)))"#,
        )
        .bind(&login.sam)
        .bind(&upn)
        .bind(login.upn.is_some())
        .fetch_all(&self.db.pool)
        .await?;
        if rows.len() != 1 {
            return Ok(None);
        }
        Ok(Some((rows[0].get::<Uuid, _>("id"), rows[0].get::<Option<String>, _>("password_hash"))))
    }

    /// Verifies the password of an account the directory is responsible for.
    pub async fn check_directory_password(&self, settings: &DirectorySettings, user_id: Uuid, typed_name: &str, password: &str) -> ApiResult<DirectoryCheck> {
        if !self.directory_binds(settings, user_id).await? {
            return Ok(DirectoryCheck::NotBound);
        }
        let Some(login) = directory::parse_login_name(typed_name) else {
            return Ok(DirectoryCheck::Refused(DirectoryError::InvalidCredentials.key()));
        };
        match directory::authenticate(settings, &login, password).await {
            Ok(identity) => {
                let row: Option<(String, Option<String>)> = sqlx::query_as(r#"select username, email from core."user" where id = $1"#)
                    .bind(user_id)
                    .fetch_optional(&self.db.pool)
                    .await?;
                match row {
                    Some((username, email)) if identity_matches(&identity, &username, email.as_deref()) => Ok(DirectoryCheck::Accepted),
                    _ => Ok(DirectoryCheck::Refused("identityMismatch")),
                }
            }
            Err(e) => {
                directory::log_failure(&login, &e);
                Ok(DirectoryCheck::Refused(e.key()))
            }
        }
    }

    /// For places that ask for the current password (e-mail address, second factor): `Some(true/false)` if the
    /// directory is responsible for the account, `None` if the local password counts.
    pub async fn directory_password_matches(&self, user_id: Uuid, username: &str, password: &str) -> ApiResult<Option<bool>> {
        let settings = self.directory_settings().await?;
        Ok(match self.check_directory_password(&settings, user_id, username, password).await? {
            DirectoryCheck::NotBound => None,
            DirectoryCheck::Accepted => Some(true),
            DirectoryCheck::Refused(_) => Some(false),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(sam: &str, upn: Option<&str>, mail: Option<&str>) -> directory::DirectoryIdentity {
        directory::DirectoryIdentity { dn: String::new(), sam_account_name: sam.into(), user_principal_name: upn.map(Into::into), mail: mail.map(Into::into), display_name: None }
    }

    #[test]
    fn the_identity_of_the_directory_must_be_the_account() {
        let ivy = identity("ivy", Some("ivy@example.local"), Some("ivy@example.org"));
        assert!(identity_matches(&ivy, "IVY", None));
        assert!(identity_matches(&ivy, "ivy@example.local", None));
        assert!(identity_matches(&ivy, "eve", Some("Ivy@example.org")));
        // Found by an e-mail address that is not the one of the directory entry.
        assert!(!identity_matches(&ivy, "eve", Some("ivy@example.local")));
        assert!(!identity_matches(&ivy, "eve", None));
        assert!(!identity_matches(&identity("", None, None), "", None));
    }
}
