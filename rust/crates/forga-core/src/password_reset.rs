//! One-time links for password reset, invitation and e-mail confirmation (Nest `PasswordResetService`).

use chrono::{Duration, Utc};
use serde_json::json;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::config::Config;
use crate::error::{ApiResult, ForgaError};
use crate::history::{self, HistoryActor};
use crate::mail::{self, Mail};
use crate::db::Db;
use crate::password::{generate_secret, hash_password, hash_secret};
use crate::password_policy::assert_password_allowed;
use crate::rate_limits::{self, RateLimitRule};
use sqlx::Row;

const USER: &str = "core.user";
/// Nest HistorySubscriber hides `passwordHash` on `User` (never shown in account history).
const USER_HIDDEN: &[&str] = &["passwordHash"];

const RESET_VALID_MS: i64 = 60 * 60_000;
const INVITATION_VALID_DAYS: i64 = 7;
const EMAIL_VALID_MS: i64 = 24 * 60 * 60_000;
const WINDOW_MS: i64 = 15 * 60_000;
const PER_ADDRESS: RateLimitRule = RateLimitRule {
    limit: 20,
    window_ms: WINDOW_MS,
    block_ms: None,
};
const PER_ACCOUNT: RateLimitRule = RateLimitRule {
    limit: 3,
    window_ms: WINDOW_MS,
    block_ms: None,
};

/// Public URL base for links; Nest refuses forged Origin headers.
pub async fn base_url(pool: &PgPool, config: &Config) -> ApiResult<String> {
    let brigade: Option<serde_json::Value> =
        sqlx::query_scalar("select value from core.setting where section = 'brigade'")
            .fetch_optional(pool)
            .await?;
    let base = brigade
        .as_ref()
        .and_then(|v| v.get("publicUrl"))
        .and_then(|v| v.as_str())
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .or_else(|| config.public_url.clone())
        .unwrap_or_default()
        .trim_end_matches('/')
        .to_string();
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err(ForgaError::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "auth.resetNotConfigured",
        ));
    }
    Ok(base)
}

pub async fn assert_configured(pool: &PgPool, config: &Config) -> ApiResult<String> {
    let base = base_url(pool, config).await?;
    mail::assert_configured(pool, config).await?;
    Ok(base)
}

pub async fn invalidate_links(tx: &mut Transaction<'_, Postgres>, user_id: Uuid) -> ApiResult<()> {
    sqlx::query(
        r#"update core.password_reset set used_at = now()
           where user_id = $1 and used_at is null"#,
    )
    .bind(user_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn invalidate_links_pool(pool: &PgPool, user_id: Uuid) -> ApiResult<()> {
    sqlx::query(
        r#"update core.password_reset set used_at = now()
           where user_id = $1 and used_at is null"#,
    )
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn create_link(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    base: &str,
    valid_ms: i64,
    purpose: &str,
    email: Option<&str>,
    page: &str,
) -> ApiResult<String> {
    let token = generate_secret();
    let now = Utc::now();
    sqlx::query(
        r#"insert into core.password_reset
           (id, user_id, purpose, email, hash, created_at, expires_at, used_at)
           values ($1, $2, $3, $4, $5, $6, $7, null)"#,
    )
    .bind(Uuid::now_v7())
    .bind(user_id)
    .bind(purpose)
    .bind(email)
    .bind(hash_secret(&token))
    .bind(now)
    .bind(now + Duration::milliseconds(valid_ms))
    .execute(&mut **tx)
    .await?;
    Ok(format!("{base}/{page}?token={token}"))
}

/// Invitation mail inside an open transaction (rolls back with the user if SMTP fails).
pub async fn invite(
    tx: &mut Transaction<'_, Postgres>,
    pool: &PgPool,
    config: &Config,
    user_id: Uuid,
    username: &str,
    display_name: &str,
    email: &str,
    language: &str,
) -> ApiResult<()> {
    if email.trim().is_empty() {
        return Err(ForgaError::bad_request("mail.noRecipient"));
    }
    let base = base_url(pool, config).await?;
    invalidate_links(tx, user_id).await?;
    let link = create_link(
        tx,
        user_id,
        &base,
        INVITATION_VALID_DAYS * 24 * 60 * 60_000,
        "invitation",
        None,
        "reset-password",
    )
    .await?;
    let german = language != "en";
    let text = if german {
        format!(
            "Hallo {display_name},\n\nfür Sie wurde ein Zugang zu f.orga angelegt. Ihr Benutzername: {username}\nMit diesem Link legen Sie Ihr Passwort fest ({INVITATION_VALID_DAYS} Tage gültig):\n{link}"
        )
    } else {
        format!(
            "Hello {display_name},\n\nan f.orga account has been created for you. Your username: {username}\nUse this link to set your password (valid for {INVITATION_VALID_DAYS} days):\n{link}"
        )
    };
    mail::send_mail(
        pool,
        config,
        &Mail::text(
            email,
            if german {
                "f.orga: Einladung"
            } else {
                "f.orga: invitation"
            },
            text,
        ),
    )
    .await?;
    Ok(())
}

/// Resend invitation for a user without password (outside a create transaction).
pub async fn invite_existing(
    pool: &PgPool,
    config: &Config,
    user_id: Uuid,
    username: &str,
    display_name: &str,
    email: &str,
    language: &str,
) -> ApiResult<()> {
    let mut tx = pool.begin().await?;
    invite(
        &mut tx, pool, config, user_id, username, display_name, email, language,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn request_email_change(
    pool: &PgPool,
    config: &Config,
    user_id: Uuid,
    display_name: &str,
    language: &str,
    email: &str,
) -> ApiResult<()> {
    let base = assert_configured(pool, config).await?;
    assert_email_free(pool, email, Some(user_id), "auth.emailTaken").await?;
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"update core.password_reset set used_at = now()
           where user_id = $1 and purpose = 'email' and used_at is null"#,
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    let link = create_link(
        &mut tx,
        user_id,
        &base,
        EMAIL_VALID_MS,
        "email",
        Some(email),
        "confirm-email",
    )
    .await?;
    let german = language != "en";
    let text = if german {
        format!(
            "Hallo {display_name},\n\nmit diesem Link bestätigen Sie Ihre neue E-Mail-Adresse für f.orga (24 Stunden gültig):\n{link}\n\nWenn Sie das nicht angefordert haben, ignorieren Sie diese E-Mail."
        )
    } else {
        format!(
            "Hello {display_name},\n\nuse this link to confirm your new e-mail address for f.orga (valid for 24 hours):\n{link}\n\nIf you did not ask for it, ignore this e-mail."
        )
    };
    mail::send_mail(
        pool,
        config,
        &Mail::text(
            email,
            if german {
                "f.orga: E-Mail-Adresse bestätigen"
            } else {
                "f.orga: confirm e-mail address"
            },
            text,
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn pending_email(pool: &PgPool, user_id: Uuid) -> ApiResult<Option<String>> {
    Ok(sqlx::query_scalar(
        r#"select email from core.password_reset
           where user_id = $1 and purpose = 'email' and used_at is null and expires_at > now()
           order by created_at desc limit 1"#,
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?)
}

/// Active non-technical users with this e-mail (case-insensitive).
pub async fn users_with_email(
    pool: &PgPool,
    email: &str,
    except: Option<Uuid>,
) -> ApiResult<Vec<Uuid>> {
    let wanted = email.trim().to_lowercase();
    let rows = sqlx::query(
        r#"select id, email from core."user"
           where active = true and technical = false and email is not null
             and ($1::uuid is null or id <> $1)"#,
    )
    .bind(except)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|r| {
            r.get::<Option<String>, _>("email")
                .map(|e| e.trim().to_lowercase() == wanted)
                .unwrap_or(false)
        })
        .map(|r| r.get("id"))
        .collect())
}

pub async fn assert_email_free(
    pool: &PgPool,
    email: &str,
    except: Option<Uuid>,
    code: &str,
) -> ApiResult<()> {
    if email.trim().is_empty() {
        return Ok(());
    }
    if !users_with_email(pool, email, except).await?.is_empty() {
        return Err(ForgaError::conflict(code));
    }
    Ok(())
}

pub fn same_email(a: Option<&str>, b: Option<&str>) -> bool {
    a.unwrap_or("").trim().to_lowercase() == b.unwrap_or("").trim().to_lowercase()
}

/// Nest `POST /api/core/password-reset` (always `{ ok: true }`; work is best-effort after response shape).
pub async fn request_reset(db: &Db, config: &Config, login: &str, address: &str) -> ApiResult<()> {
    if !rate_limits::hit(db, "password-reset.address", address, &PER_ADDRESS).await? {
        return Err(ForgaError::new(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            "auth.resetRateLimited",
        ));
    }
    // Without a configured public address no link is sent, whatever the Origin header says (503).
    let base = base_url(&db.pool, config).await?;
    let pool = &db.pool;
    let by_name: Option<(Uuid, String, Option<String>, String)> = sqlx::query_as(
        r#"select id, display_name, email, language from core."user"
           where username = $1 and active = true and technical = false"#,
    )
    .bind(login.trim())
    .fetch_optional(pool)
    .await?;
    let candidates = if let Some(row) = by_name {
        vec![row]
    } else {
        let ids = users_with_email(pool, login, None).await?;
        let mut out = Vec::new();
        for id in ids {
            if let Some(row) = sqlx::query_as::<_, (Uuid, String, Option<String>, String)>(
                r#"select id, display_name, email, language from core."user" where id = $1"#,
            )
            .bind(id)
            .fetch_optional(pool)
            .await?
            {
                out.push(row);
            }
        }
        out
    };
    if candidates.len() != 1 || candidates[0].2.as_ref().map_or(true, |e| e.is_empty()) {
        let action = if candidates.len() > 1 {
            "auth.password-reset-ambiguous"
        } else {
            "auth.password-reset-unknown"
        };
        let _ = sqlx::query(
            r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
               values ($1, now(), null, null, $2, $3)"#,
        )
        .bind(Uuid::now_v7())
        .bind(action)
        .bind(json!({ "login": login, "accounts": candidates.len() }))
        .execute(pool)
        .await;
        return Ok(());
    }
    let (user_id, display_name, email, language) = &candidates[0];
    // The password of an account the directory verifies is not set here but in the directory.
    let directory = crate::directory::DirectorySettings::load(pool, config.secret_key.as_deref()).await?;
    if crate::auth_directory::directory_binds_in(pool, &directory, *user_id).await? {
        let _ = sqlx::query(
            r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
               values ($1, now(), $2, null, 'auth.password-reset-directory', '{}'::jsonb)"#,
        )
        .bind(Uuid::now_v7())
        .bind(user_id.to_string())
        .execute(pool)
        .await;
        return Ok(());
    }
    if !rate_limits::hit(db, "password-reset.account", &user_id.to_string(), &PER_ACCOUNT).await? {
        let _ = sqlx::query(
            r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
               values ($1, now(), $2, null, 'auth.password-reset-limited', '{}'::jsonb)"#,
        )
        .bind(Uuid::now_v7())
        .bind(user_id.to_string())
        .execute(pool)
        .await;
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    let link = create_link(&mut tx, *user_id, &base, RESET_VALID_MS, "reset", None, "reset-password").await?;
    tx.commit().await?;
    let german = language.as_str() != "en";
    let text = if german {
        format!(
            "Hallo {display_name},\n\nmit diesem Link setzen Sie ein neues Passwort (eine Stunde gültig):\n{link}\n\nWenn Sie das nicht angefordert haben, ignorieren Sie diese E-Mail."
        )
    } else {
        format!(
            "Hello {display_name},\n\nuse this link to set a new password (valid for one hour):\n{link}\n\nIf you did not ask for it, ignore this e-mail."
        )
    };
    if let Some(to) = email {
        let _ = mail::send_mail(
            pool,
            config,
            &Mail::text(
                to,
                if german {
                    "f.orga: Passwort zurücksetzen"
                } else {
                    "f.orga: reset password"
                },
                text,
            ),
        )
        .await;
    }
    let _ = sqlx::query(
        r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
           values ($1, now(), $2, null, 'auth.password-reset-requested', '{}'::jsonb)"#,
    )
    .bind(Uuid::now_v7())
    .bind(user_id.to_string())
    .execute(pool)
    .await;
    Ok(())
}

pub async fn confirm_reset(pool: &PgPool, token: &str, password: &str) -> ApiResult<()> {
    let row = sqlx::query(
        r#"select r.id as reset_id, r.used_at, r.expires_at, u.id as user_id, u.username, u.display_name, u.email, u.active
           from core.password_reset r
           join core."user" u on u.id = r.user_id
           where r.hash = $1 and r.purpose in ('reset', 'invitation')"#,
    )
    .bind(hash_secret(token))
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| ForgaError::bad_request("auth.resetInvalid"))?;
    let used_at: Option<chrono::DateTime<Utc>> = row.get("used_at");
    let expires_at: chrono::DateTime<Utc> = row.get("expires_at");
    let active: bool = row.get("active");
    if used_at.is_some() || expires_at < Utc::now() || !active {
        return Err(ForgaError::bad_request("auth.resetInvalid"));
    }
    let user_id: Uuid = row.get("user_id");
    let username: String = row.get("username");
    let display_name: String = row.get("display_name");
    let email: Option<String> = row.get("email");
    assert_password_allowed(
        password,
        &[
            username.as_str(),
            display_name.as_str(),
            email.as_deref().unwrap_or(""),
        ],
    )?;
    let hash = hash_password(password)?;
    let mut tx = pool.begin().await?;
    sqlx::query(r#"update core."user" set password_hash = $1, version = version + 1 where id = $2"#)
        .bind(&hash)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(r#"update core.password_reset set used_at = now() where id = $1"#)
        .bind(row.get::<Uuid, _>("reset_id"))
        .execute(&mut *tx)
        .await?;
    sqlx::query(r#"delete from core.session where user_id = $1"#)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    invalidate_links(&mut tx, user_id).await?;
    // The password reset by e-mail ends the personal access tokens, like every change of the credentials.
    crate::personal_tokens::revoke_all_in(&mut tx, user_id).await?;
    tx.commit().await?;
    sqlx::query(
        r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
           values ($1, now(), $2, null, 'auth.password-reset', '{}'::jsonb)"#,
    )
    .bind(Uuid::now_v7())
    .bind(user_id.to_string())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn confirm_email(pool: &PgPool, config: &Config, token: &str) -> ApiResult<()> {
    let row = sqlx::query(
        r#"select r.id as reset_id, r.email as new_email, r.used_at, r.expires_at,
                  u.id as user_id, u.email as old_email, u.display_name, u.language, u.active
           from core.password_reset r
           join core."user" u on u.id = r.user_id
           where r.hash = $1 and r.purpose = 'email'"#,
    )
    .bind(hash_secret(token))
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| ForgaError::bad_request("auth.emailLinkInvalid"))?;
    let new_email: Option<String> = row.get("new_email");
    let used_at: Option<chrono::DateTime<Utc>> = row.get("used_at");
    let expires_at: chrono::DateTime<Utc> = row.get("expires_at");
    let active: bool = row.get("active");
    let Some(new_email) = new_email.filter(|e| !e.is_empty()) else {
        return Err(ForgaError::bad_request("auth.emailLinkInvalid"));
    };
    if used_at.is_some() || expires_at < Utc::now() || !active {
        return Err(ForgaError::bad_request("auth.emailLinkInvalid"));
    }
    let user_id: Uuid = row.get("user_id");
    let previous: Option<String> = row.get("old_email");
    let display_name: String = row.get("display_name");
    let language: String = row.get("language");
    assert_email_free(pool, &new_email, Some(user_id), "auth.emailTaken").await?;
    // Nest `confirmEmail` assigns `user.email` + `em.flush()` → HistorySubscriber on `core.user`.
    let actor = HistoryActor::user(user_id.to_string());
    let mut tx = pool.begin().await?;
    let before = history::load_fields(&mut *tx, USER, user_id, &[], USER_HIDDEN)
        .await?
        .unwrap_or_default();
    sqlx::query(r#"update core."user" set email = $1, version = version + 1 where id = $2"#)
        .bind(&new_email)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    history::record_updated_skipping(&mut *tx, &actor, USER, user_id, None, &before, &[], USER_HIDDEN)
        .await?;
    sqlx::query(r#"update core.password_reset set used_at = now() where id = $1"#)
        .bind(row.get::<Uuid, _>("reset_id"))
        .execute(&mut *tx)
        .await?;
    invalidate_links(&mut tx, user_id).await?;
    // A new address is a new way to reset the password: personal access tokens end.
    crate::personal_tokens::revoke_all_in(&mut tx, user_id).await?;
    tx.commit().await?;
    sqlx::query(
        r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
           values ($1, now(), $2, null, 'auth.email-changed', '{}'::jsonb)"#,
    )
    .bind(Uuid::now_v7())
    .bind(user_id.to_string())
    .execute(pool)
    .await?;
    if let Some(prev) = previous {
        let german = language != "en";
        let text = if german {
            format!(
                "Hallo {display_name},\n\ndie E-Mail-Adresse Ihres f.orga-Zugangs wurde in {new_email} geändert.\nWenn Sie das nicht waren, wenden Sie sich bitte an die Verwaltung Ihrer Feuerwehr."
            )
        } else {
            format!(
                "Hello {display_name},\n\nthe e-mail address of your f.orga account was changed to {new_email}.\nIf this was not you, please contact the administration of your fire brigade."
            )
        };
        let _ = mail::send_mail(
            pool,
            config,
            &Mail::text(
                &prev,
                if german {
                    "f.orga: E-Mail-Adresse geändert"
                } else {
                    "f.orga: e-mail address changed"
                },
                text,
            ),
        )
        .await;
    }
    Ok(())
}
