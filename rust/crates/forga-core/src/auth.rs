//! Session and login against the shared PostgreSQL schema.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use axum::http::StatusCode;
use chrono::{Duration, Utc};
use forga_contracts::{
    ElevatedResponse, LoginRequest, MfaStatus, OkResponse, SessionCurrent, SessionResponse,
    SessionUser, SetupRequest, SetupState, StepUpRequest,
};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::config::Config;
use crate::crypto::{decrypt_secret, server_key};
use crate::db::Db;
use crate::error::{ApiResult, ForgaError};
use crate::history::{self, HistoryActor, HistoryParent};
use crate::password::{generate_secret, hash_password, hash_secret, verify_password};
use crate::password_policy::assert_password_allowed;
use crate::rate_limits::{self, LOGIN_RULE};
use crate::role_templates;
use crate::settings_change;
use crate::totp::verify_totp;

pub const SESSION_COOKIE: &str = "forga_session";
pub const ORIGINAL_SESSION_COOKIE: &str = "forga_session_original";
/// Nest `API_TOKEN_PREFIX`: plain tokens start with this prefix.
pub const API_TOKEN_PREFIX: &str = "forga_";
/// Personal access tokens (`core.api_token.kind = 'personal'`) start with this prefix. It begins with
/// `API_TOKEN_PREFIX`, so service tokens are generated so that they never start with it (see `new_service_token`).
pub const PERSONAL_TOKEN_PREFIX: &str = "forga_pat_";
/// Requests per minute and personal access token (the MCP module limits tool calls more strictly).
const PERSONAL_TOKEN_REQUESTS_PER_MINUTE: i32 = 300;
const SESSION_DURATION_DAYS: i64 = 14;
const STEP_UP_MINUTES: i64 = 30;

/// Role patterns for Nest `widerThanActor` / `grantsFor`.
#[derive(Debug, Clone)]
pub struct RoleGrantInput {
    pub permissions: Vec<String>,
    pub permissions_all_departments: Vec<String>,
    pub department_id: Option<String>,
}

#[derive(Clone)]
pub struct AuthState {
    pub db: Db,
    pub config: Arc<Config>,
}

#[derive(Debug, Clone)]
pub struct AuthedUser {
    pub id: Uuid,
    pub username: String,
    pub display_name: String,
    pub person_id: Option<String>,
    pub language: String,
    pub email: Option<String>,
    pub receive_digest: bool,
    pub hidden_tasks: Value,
    pub permissions: HashMap<String, Value>,
    pub elevated_until: Option<chrono::DateTime<Utc>>,
    pub session_persistent: bool,
    pub mfa_enrolled: bool,
    pub password_hash_present: bool,
    pub oidc_subject: Option<String>,
    /// Permissions held but locked behind step-up (MFA on, session not elevated); Nest `locked`.
    pub locked_permissions: HashMap<String, Value>,
    /// SHA-256 hex of the session cookie (`core.session.id`).
    pub session_id: Option<String>,
    /// Idle logout in minutes for this session (`None` = no idle logout); Nest `session.idleMinutes`.
    pub idle_minutes: Option<i32>,
    /// Set while an administrator acts as this user (impersonation).
    pub impersonator: Option<Impersonator>,
    /// Nest `AuthenticatedUser.via === 'token'`: CSRF is not required; grants come from token scopes.
    pub via_token: bool,
}

/// The administrator behind an impersonation session (Nest `AuthenticatedUser.impersonator`).
#[derive(Debug, Clone)]
pub struct Impersonator {
    pub id: Uuid,
    pub display_name: String,
    /// End of the impersonation session.
    pub ends_at: chrono::DateTime<Utc>,
}

impl AuthedUser {
    /// Owner of the second factor: the administrator while impersonating, otherwise the user.
    pub fn factor_owner(&self) -> Uuid {
        self.impersonator.as_ref().map(|i| i.id).unwrap_or(self.id)
    }

    /// Id written as `impersonator_id` into audit and history rows.
    pub fn impersonator_id(&self) -> Option<String> {
        self.impersonator.as_ref().map(|i| i.id.to_string())
    }
}

/// Section `security` of `core.setting` with the defaults of Nest `SecuritySettings`.
#[derive(Debug, Clone)]
pub struct SecuritySettings {
    pub mfa_enabled: bool,
    pub allow_remember: bool,
    pub idle_minutes_privileged: i64,
    pub idle_minutes_other: i64,
    pub notify_impersonation: bool,
    /// Creating a personal access token needs a fresh second factor (only effective while `mfa_enabled`).
    pub personal_tokens_require_step_up: bool,
}

impl SecuritySettings {
    pub fn from_value(value: Option<&Value>) -> Self {
        let get_bool = |key: &str, default: bool| {
            value.and_then(|v| v.get(key)).and_then(|v| v.as_bool()).unwrap_or(default)
        };
        let get_num = |key: &str, default: i64, min: i64, max: i64| {
            value
                .and_then(|v| v.get(key))
                .and_then(|v| v.as_i64())
                .filter(|n| (min..=max).contains(n))
                .unwrap_or(default)
        };
        Self {
            // Nest Zod default is `true`; Rust defaults to off so local/strangler smoke works without TOTP.
            // Stored `security.mfaEnabled` still wins when set.
            mfa_enabled: get_bool("mfaEnabled", false),
            allow_remember: get_bool("allowRemember", true),
            idle_minutes_privileged: get_num("idleMinutesPrivileged", 60, 5, 24 * 60),
            idle_minutes_other: get_num("idleMinutesOther", 8 * 60, 5, 7 * 24 * 60),
            notify_impersonation: get_bool("notifyImpersonation", true),
            personal_tokens_require_step_up: get_bool("personalTokensRequireStepUp", false),
        }
    }
}

/// Last activity is written at most this often (Nest `ACTIVITY_INTERVAL_MS`).
const ACTIVITY_INTERVAL_SECONDS: i64 = 60;
/// An impersonation lasts at most an hour (Nest `IMPERSONATION_MS`).
const IMPERSONATION_MINUTES: i64 = 60;
/// Request header of the UI: seconds since the last input in the browser (Nest `IDLE_HEADER`).
pub const IDLE_HEADER: &str = "x-forga-idle";

/// Client origin when opening a session (Nest `SessionOrigin`).
#[derive(Debug, Clone, Copy, Default)]
pub struct SessionOrigin<'a> {
    pub ip: Option<&'a str>,
    pub user_agent: Option<&'a str>,
}

fn generated_setup_token() -> &'static OnceLock<String> {
    static TOKEN: OnceLock<String> = OnceLock::new();
    &TOKEN
}

impl AuthState {
    pub async fn setup_required(&self) -> ApiResult<bool> {
        let count: i64 = sqlx::query_scalar(
            r#"select count(*)::bigint from core."user" where technical = false"#,
        )
        .fetch_one(&self.db.pool)
        .await?;
        Ok(count == 0)
    }

    /// Nest `AuthService.setupToken`: `FORGA_SETUP_TOKEN` or a random token printed at bootstrap.
    pub fn setup_token_value(&self) -> &str {
        if let Some(t) = self.config.setup_token.as_deref() {
            return t;
        }
        generated_setup_token().get_or_init(generate_secret).as_str()
    }

    pub fn is_setup_token(&self, token: &str) -> bool {
        // Constant-time via equal-length SHA-256 digests (same as Nest).
        hash_secret(token) == hash_secret(self.setup_token_value())
    }

    /// Nest `AuthService.onApplicationBootstrap` setup-token log when no users exist yet.
    pub async fn log_setup_token_if_required(&self) {
        match self.setup_required().await {
            Ok(true) => {
                if self.config.setup_token.is_some() {
                    tracing::info!(
                        "Initial setup required; the setup token is the value of FORGA_SETUP_TOKEN."
                    );
                } else {
                    tracing::warn!(
                        "Initial setup required. Setup token: {}",
                        self.setup_token_value()
                    );
                }
            }
            Ok(false) => {}
            Err(error) => tracing::error!(?error, "setup-required check failed"),
        }
    }

    pub async fn setup_state(&self) -> ApiResult<SetupState> {
        let required = self.setup_required().await?;
        let brigade: Option<Value> =
            sqlx::query_scalar(r#"select value from core.setting where section = 'brigade'"#)
                .fetch_optional(&self.db.pool)
                .await?;
        let brigade_name = brigade
            .as_ref()
            .and_then(|v| v.get("name"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let oidc: Option<Value> =
            sqlx::query_scalar(r#"select value from core.setting where section = 'oidc'"#)
                .fetch_optional(&self.db.pool)
                .await?;
        let oidc_button = oidc.as_ref().and_then(|o| {
            let enabled = o.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            let issuer = o.get("issuer").and_then(|v| v.as_str()).unwrap_or("");
            let client_id = o.get("clientId").and_then(|v| v.as_str()).unwrap_or("");
            let public_url = brigade
                .as_ref()
                .and_then(|b| b.get("publicUrl"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or(self.config.public_url.as_deref());
            if enabled && !issuer.is_empty() && !client_id.is_empty() && public_url.is_some() {
                Some(forga_contracts::OidcButton {
                    label: o
                        .get("buttonLabel")
                        .filter(|v| v.get("de").is_some_and(Value::is_string) && v.get("en").is_some_and(Value::is_string))
                        .cloned()
                        .unwrap_or_else(|| {
                            json!({ "de": "Mit Konto der Gemeinde anmelden", "en": "Sign in with the municipal account" })
                        }),
                })
            } else {
                None
            }
        });
        let remember_allowed = self.security_allow_remember().await?;
        Ok(SetupState {
            required,
            brigade_name,
            oidc: oidc_button,
            stage: self.config.stage.clone(),
            remember_allowed,
        })
    }

    pub async fn security_settings(&self) -> ApiResult<SecuritySettings> {
        let security: Option<Value> =
            sqlx::query_scalar(r#"select value from core.setting where section = 'security'"#)
                .fetch_optional(&self.db.pool)
                .await?;
        Ok(SecuritySettings::from_value(security.as_ref()))
    }

    async fn security_allow_remember(&self) -> ApiResult<bool> {
        Ok(self.security_settings().await?.allow_remember)
    }

    /// Nest `MfaService.enabled` / `security.mfaEnabled` (Rust default false).
    pub async fn mfa_enabled(&self) -> ApiResult<bool> {
        Ok(self.security_settings().await?.mfa_enabled)
    }

    pub async fn setup(
        &self,
        input: SetupRequest,
        origin: SessionOrigin<'_>,
    ) -> ApiResult<(String, OkResponse)> {
        if !self.setup_required().await? {
            return Err(ForgaError::new(StatusCode::CONFLICT, "setup.done"));
        }
        if !self.is_setup_token(&input.setup_token) {
            let _ = self.audit("setup.invalid-token", json!({}), None, None).await;
            return Err(ForgaError::new(StatusCode::FORBIDDEN, "setup.invalidToken"));
        }
        assert_password_allowed(
            &input.password,
            &[&input.username, &input.display_name, input.email.as_deref().unwrap_or("")],
        )?;
        let password_hash = hash_password(&input.password)
            .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?;
        // Simultaneous requests: one runs, the others see the finished setup (409) instead of colliding on the
        // role templates.
        static SETUP_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _setup_guard = SETUP_LOCK.lock().await;
        if !self.setup_required().await? {
            return Err(ForgaError::new(StatusCode::CONFLICT, "setup.done"));
        }
        let user_id = Uuid::now_v7();
        // Nest `RoleTemplates.createMissing` (historized `core.role`); idempotent before the user lock.
        let _ = role_templates::create_missing(&self.db.pool, &HistoryActor::system()).await?;
        let mut tx = self.db.pool.begin().await?;
        sqlx::query("select pg_advisory_xact_lock(4711)")
            .execute(&mut *tx)
            .await?;
        let existing: i64 = sqlx::query_scalar(
            r#"select count(*)::bigint from core."user" where technical = false"#,
        )
        .fetch_one(&mut *tx)
        .await?;
        if existing > 0 {
            return Err(ForgaError::new(StatusCode::CONFLICT, "setup.done"));
        }
        let role_id: Uuid = sqlx::query_scalar(
            r#"select id from core.role where template_key = 'administrator' limit 1"#,
        )
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?;
        sqlx::query(
            r#"insert into core."user"
               (id, username, display_name, email, password_hash, language, receive_digest, hidden_tasks, active, technical, version)
               values ($1, $2, $3, $4, $5, $6, true, '[]'::jsonb, true, false, 1)"#,
        )
        .bind(user_id)
        .bind(&input.username)
        .bind(&input.display_name)
        .bind(input.email.as_deref().filter(|e| !e.is_empty()))
        .bind(&password_hash)
        .bind(&input.language)
        .execute(&mut *tx)
        .await?;
        let assignment_id = Uuid::now_v7();
        sqlx::query(
            r#"insert into core.role_assignment (id, user_id, role_id, department_id)
               values ($1, $2, $3, null)"#,
        )
        .bind(assignment_id)
        .bind(user_id)
        .bind(role_id)
        .execute(&mut *tx)
        .await?;
        let actor = HistoryActor::user(user_id.to_string());
        history::record_created_skipping(
            &mut *tx,
            &actor,
            "core.user",
            user_id,
            None,
            &[],
            &["passwordHash", "technical", "hiddenTasks", "lastLogin", "oidcSubject"],
        )
        .await?;
        history::record_created(
            &mut *tx,
            &actor,
            "core.role_assignment",
            assignment_id,
            Some(HistoryParent::new("core.user", user_id)),
            &[("userId", "user"), ("roleId", "role")],
        )
        .await?;
        tx.commit().await?;
        // Nest `SettingsService.set('brigade', …)` after the user transaction (history + listeners).
        settings_change::set_section(
            &self.db.pool,
            &actor,
            "brigade",
            json!({ "name": input.brigade_name }),
            &[],
            self.config.secret_key.as_deref(),
        )
        .await?;
        self.audit("setup.completed", json!({}), Some(user_id), None)
            .await?;
        let token = self.open_session(user_id, false, None, origin).await?;
        Ok((token, OkResponse { ok: true, persistent: None }))
    }

    pub async fn login(
        &self,
        input: LoginRequest,
        origin: SessionOrigin<'_>,
    ) -> ApiResult<(String, OkResponse)> {
        // The directory (Active Directory) is off by default; everything below is then the local sign-in.
        let directory = self.directory_settings().await?;
        let typed = directory
            .usable()
            .then(|| crate::directory::parse_login_name(&input.username))
            .flatten();
        // One counter for all spellings of the same logon name (`name`, `DOMAIN\name`, `name@domain`).
        let lock_name = typed
            .as_ref()
            .map(|t| t.sam.to_lowercase())
            .unwrap_or_else(|| input.username.to_lowercase());
        let lock_key = format!("{}|{}", lock_name, origin.ip.unwrap_or(""));
        if self.config.login_lock && rate_limits::blocked(&self.db, "login", &lock_key).await? {
            return Err(ForgaError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "auth.locked",
            ));
        }

        let row = sqlx::query(
            r#"select id, password_hash from core."user"
               where username = $1 and active = true and technical = false"#,
        )
        .bind(&input.username)
        .fetch_optional(&self.db.pool)
        .await?;
        let mut found: Option<(Uuid, Option<String>)> = row
            .as_ref()
            .map(|r| (r.get::<Uuid, _>("id"), r.get::<Option<String>, _>("password_hash")));
        if found.is_none() {
            if let Some(login) = &typed {
                found = self.find_account_for_directory_name(login).await?;
            }
        }

        let dummy = hash_password(&generate_secret()).unwrap_or_default();
        let (user_id, hash) = match &found {
            Some((id, hash)) => (Some(*id), hash.clone().unwrap_or_else(|| dummy.clone())),
            None => (None, dummy),
        };
        let has_hash = found.as_ref().is_some_and(|(_, h)| h.is_some());
        // The directory verifies the password of its accounts, the local hash is not consulted for them.
        let mut via_directory = false;
        let mut directory_reason: Option<&'static str> = None;
        let (valid, has_hash) = match user_id {
            Some(id) => match self
                .check_directory_password(&directory, id, &input.username, &input.password)
                .await?
            {
                crate::auth_directory::DirectoryCheck::NotBound => {
                    (verify_password(&input.password, &hash), has_hash)
                }
                crate::auth_directory::DirectoryCheck::Accepted => {
                    via_directory = true;
                    (true, true)
                }
                crate::auth_directory::DirectoryCheck::Refused(reason) => {
                    via_directory = true;
                    directory_reason = Some(reason);
                    (false, true)
                }
            },
            None => (verify_password(&input.password, &hash), has_hash),
        };
        if user_id.is_none() || !valid || !has_hash {
            if self.config.login_lock {
                let _ = rate_limits::hit(&self.db, "login", &lock_key, &LOGIN_RULE).await?;
            }
            // Nest `AuthService.login`: audit failed attempts with the attempted username.
            let details = match directory_reason {
                Some(reason) => json!({ "username": input.username, "via": "directory", "reason": reason }),
                None => json!({ "username": input.username }),
            };
            let _ = self.audit("auth.login-failed", details, None, None).await;
            return Err(ForgaError::new(
                StatusCode::UNAUTHORIZED,
                "auth.invalidCredentials",
            ));
        }
        if self.config.login_lock {
            rate_limits::reset(&self.db, "login", &lock_key).await?;
        }
        let user_id = user_id.unwrap();
        // Nest `mayRemember`: not for privileged accounts, and only if the setting allows it.
        let remember = input.remember
            && self.security_allow_remember().await?
            && !is_privileged_account(self.load_permissions(user_id).await?.keys());
        let token = self.open_session(user_id, remember, None, origin).await?;
        let mut details = if remember {
            json!({ "remember": true })
        } else {
            json!({})
        };
        if via_directory {
            details["via"] = json!("directory");
        }
        self.audit("auth.login", details, Some(user_id), None).await?;
        Ok((
            token,
            OkResponse {
                ok: true,
                persistent: Some(remember),
            },
        ))
    }

    pub async fn open_session(
        &self,
        user_id: Uuid,
        persistent: bool,
        elevated_until: Option<chrono::DateTime<Utc>>,
        origin: SessionOrigin<'_>,
    ) -> ApiResult<String> {
        let token = generate_secret();
        let now = Utc::now();
        let expires = now + Duration::days(SESSION_DURATION_DAYS);
        // Nest `AuthService.openSession`: session create + `user.lastLogin = now` in one flush.
        // Login is public (no AuthGuard), so HistorySubscriber records a null actor — use system.
        const USER: &str = "core.user";
        const USER_HIDDEN: &[&str] = &["passwordHash"];
        let mut tx = self.db.pool.begin().await?;
        sqlx::query(
            r#"insert into core.session
               (id, ref, user_id, created_at, expires_at, last_activity_at, persistent, elevated_until, user_agent, address)
               values ($1, $2, $3, $4, $5, $4, $6, $7, $8, $9)"#,
        )
        .bind(hash_secret(&token))
        .bind(Uuid::now_v7())
        .bind(user_id)
        .bind(now)
        .bind(expires)
        .bind(persistent)
        .bind(elevated_until)
        .bind(short_user_agent(origin.user_agent))
        .bind(short_address(origin.ip))
        .execute(&mut *tx)
        .await?;
        let before = history::load_fields(&mut *tx, USER, user_id, &[], USER_HIDDEN)
            .await?
            .unwrap_or_default();
        sqlx::query(r#"update core."user" set last_login = $1 where id = $2"#)
            .bind(now)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        if history::record_updated_skipping(
            &mut *tx,
            &HistoryActor::system(),
            USER,
            user_id,
            None,
            &before,
            &[],
            USER_HIDDEN,
        )
        .await?
        {
            history::bump_version(&mut *tx, USER, user_id).await?;
        }
        tx.commit().await?;
        Ok(token)
    }

    pub async fn logout(&self, token: &str) -> ApiResult<()> {
        sqlx::query(r#"delete from core.session where id = $1"#)
            .bind(hash_secret(token))
            .execute(&self.db.pool)
            .await?;
        Ok(())
    }

    pub async fn user_from_session(&self, token: &str) -> ApiResult<Option<AuthedUser>> {
        self.user_from_session_idle(token, None).await
    }

    /// The user of a session cookie (Nest `AuthService.userFromSession`). A session ends after the idle time of the
    /// setting `security` (shorter for privileged accounts, none for „Angemeldet bleiben“). `idle_seconds` is the time
    /// since the last input in the browser (header `x-forga-idle`), so polling requests do not keep a session alive.
    pub async fn user_from_session_idle(
        &self,
        token: &str,
        idle_seconds: Option<i64>,
    ) -> ApiResult<Option<AuthedUser>> {
        let now = Utc::now();
        let session_id = hash_secret(token);
        let row = sqlx::query(
            r#"select s.elevated_until, s.persistent, s.expires_at, s.last_activity_at, s.impersonator_id,
                      u.id, u.username, u.display_name, u.person_id, u.language, u.email,
                      u.receive_digest, u.hidden_tasks, u.password_hash, u.oidc_subject, u.active,
                      i.display_name as impersonator_name, i.active as impersonator_active,
                      i.password_hash as impersonator_password_hash
               from core.session s
               join core."user" u on u.id = s.user_id
               left join core."user" i on i.id = s.impersonator_id
               where s.id = $1"#,
        )
        .bind(&session_id)
        .fetch_optional(&self.db.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let expires_at: chrono::DateTime<Utc> = row.get("expires_at");
        let active: bool = row.get("active");
        let impersonator_id: Option<Uuid> = row.get("impersonator_id");
        let impersonator_active: Option<bool> = row.get("impersonator_active");
        if expires_at < now
            || !active
            || (impersonator_id.is_some() && impersonator_active != Some(true))
        {
            self.delete_session(&session_id).await?;
            return Ok(None);
        }
        let user_id: Uuid = row.get("id");
        let mut held = self.load_permissions(user_id).await?;
        // Nest `permissions('active')`: permissions of a deactivated module are not granted while it is off.
        let inactive = crate::modules_api::inactive_ids(&self.db.pool).await.unwrap_or_default();
        if !inactive.is_empty() {
            held.retain(|id, _| id.split('.').next().is_none_or(|m| !inactive.contains(m)));
        }
        let mut permissions = held.clone();
        let elevated_until: Option<chrono::DateTime<Utc>> = row.get("elevated_until");
        let elevated_until = elevated_until.filter(|t| *t > now);
        let settings = self.security_settings().await?;
        // Nest: step-up permissions are held but inactive until the session is elevated.
        let mut locked_permissions = HashMap::new();
        if settings.mfa_enabled && elevated_until.is_none() {
            for id in held.keys().filter(|id| is_step_up_permission(id)) {
                if let Some(grant) = permissions.remove(id) {
                    locked_permissions.insert(id.clone(), grant);
                }
            }
        }

        // Idle logout (Nest `idleMinutes`): `None` for „Angemeldet bleiben“ of an account that is not privileged.
        let persistent: bool = row.get("persistent");
        let privileged = is_privileged_account(held.keys()) || impersonator_id.is_some();
        let idle_minutes: Option<i64> = if persistent && !privileged && settings.allow_remember {
            None
        } else if privileged {
            Some(settings.idle_minutes_privileged)
        } else {
            Some(settings.idle_minutes_other)
        };
        let last_activity_at: chrono::DateTime<Utc> = row.get("last_activity_at");
        if let Some(minutes) = idle_minutes {
            if now - last_activity_at > Duration::minutes(minutes) {
                self.delete_session(&session_id).await?;
                self.audit(
                    "auth.session-idle-ended",
                    json!({ "idleMinutes": minutes }),
                    Some(impersonator_id.unwrap_or(user_id)),
                    None,
                )
                .await?;
                return Ok(None);
            }
        }
        // The last input counts, not the request: at most once a minute, never later than now.
        let ago = idle_seconds.unwrap_or(0).clamp(0, 7 * 24 * 3600);
        let activity = now - Duration::seconds(ago);
        if (activity - last_activity_at).num_seconds() > ACTIVITY_INTERVAL_SECONDS {
            sqlx::query(r#"update core.session set last_activity_at = $1 where id = $2"#)
                .bind(activity)
                .bind(&session_id)
                .execute(&self.db.pool)
                .await?;
        }

        // During an impersonation the administrator confirms with his own factor.
        let factor_owner = impersonator_id.unwrap_or(user_id);
        let mfa_enrolled: bool = sqlx::query_scalar(
            r#"select exists(select 1 from core.user_mfa where user_id = $1 and confirmed_at is not null)"#,
        )
        .bind(factor_owner)
        .fetch_one(&self.db.pool)
        .await?;
        let password_hash_present = if impersonator_id.is_some() {
            row.get::<Option<String>, _>("impersonator_password_hash")
        } else {
            row.get::<Option<String>, _>("password_hash")
        }
        .map(|h| !h.is_empty())
        .unwrap_or(false);
        let impersonator = impersonator_id.map(|id| Impersonator {
            id,
            display_name: row
                .get::<Option<String>, _>("impersonator_name")
                .unwrap_or_default(),
            ends_at: expires_at,
        });
        Ok(Some(AuthedUser {
            id: user_id,
            username: row.get("username"),
            display_name: row.get("display_name"),
            person_id: row.get("person_id"),
            language: row.get("language"),
            email: row.get("email"),
            receive_digest: row.get("receive_digest"),
            hidden_tasks: row.get("hidden_tasks"),
            permissions,
            elevated_until,
            session_persistent: persistent,
            mfa_enrolled,
            password_hash_present,
            oidc_subject: row.get("oidc_subject"),
            locked_permissions,
            session_id: Some(session_id),
            idle_minutes: idle_minutes.map(|m| m as i32),
            impersonator,
            via_token: false,
        }))
    }

    /// Nest `AuthService.userFromApiToken`: the user of a Bearer API token (`forga_…`). A service token acts as the
    /// technical user it was issued for, with its scopes as brigade-wide grants. A personal access token
    /// (`forga_pat_…`) acts as the real user: the permissions are those the user holds now, reduced to the scopes of
    /// the token and without everything `personal_tokens::forbidden_permission` names (administration, security).
    pub async fn user_from_api_token(&self, token: &str, ip: Option<&str>) -> ApiResult<Option<AuthedUser>> {
        if !token.starts_with(API_TOKEN_PREFIX) {
            return Ok(None);
        }
        let row = sqlx::query(
            r#"select t.id, t.kind, t.scopes, t.allowed_addresses, t.expires_at, t.revoked_at,
                      u.id as user_id, u.username, u.display_name, u.person_id, u.language, u.email,
                      u.receive_digest, u.hidden_tasks, u.active, u.technical, u.password_hash, u.oidc_subject
               from core.api_token t
               join core."user" u on u.id = t.user_id
               where t.hash = $1"#,
        )
        .bind(hash_secret(token))
        .fetch_optional(&self.db.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        // The prefix and the kind of the stored token must agree: a token never works under the other kind's rules.
        let personal = row.get::<String, _>("kind") == "personal";
        let technical: bool = row.get("technical");
        if personal != token.starts_with(PERSONAL_TOKEN_PREFIX) || (personal && technical) {
            return Ok(None);
        }
        let now = Utc::now();
        let revoked: Option<chrono::DateTime<Utc>> = row.get("revoked_at");
        let expires: Option<chrono::DateTime<Utc>> = row.get("expires_at");
        let active: bool = row.get("active");
        if revoked.is_some() || expires.map(|t| t < now).unwrap_or(false) || !active {
            return Ok(None);
        }
        // A personal access token always ends (at most one year); only service tokens may lack an expiry.
        if personal && expires.is_none() {
            return Ok(None);
        }
        let allowed: Value = row.get("allowed_addresses");
        let allowed_entries: Vec<String> = allowed
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if !allowed_entries.is_empty() && !address_allowed(ip, &allowed_entries) {
            let token_id: Uuid = row.get("id");
            let rule = rate_limits::RateLimitRule {
                limit: 1,
                window_ms: 3_600_000,
                block_ms: None,
            };
            if rate_limits::hit(&self.db, "tokens.address-logged", &token_id.to_string(), &rule)
                .await
                .unwrap_or(false)
            {
                let _ = self
                    .audit(
                        "tokens.address-rejected",
                        json!({ "tokenId": token_id.to_string(), "address": short_address(ip) }),
                        None,
                        None,
                    )
                    .await;
            }
            return Ok(None);
        }
        let token_id: Uuid = row.get("id");
        if personal && !crate::personal_tokens::is_internal_dispatch() {
            let rule = rate_limits::RateLimitRule {
                limit: PERSONAL_TOKEN_REQUESTS_PER_MINUTE,
                window_ms: 60_000,
                block_ms: None,
            };
            if !rate_limits::hit(&self.db, "tokens.personal-requests", &token_id.to_string(), &rule).await? {
                return Err(ForgaError::new(StatusCode::TOO_MANY_REQUESTS, "tokens.rateLimited"));
            }
        }
        crate::personal_tokens::set_current_token(token_id);
        sqlx::query(r#"update core.api_token set last_used_at = $1 where id = $2"#)
            .bind(now)
            .bind(token_id)
            .execute(&self.db.pool)
            .await?;

        let scopes: Value = row.get("scopes");
        let scope_patterns: Vec<String> = scopes
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let inactive: HashSet<String> = crate::modules_api::inactive_ids(&self.db.pool).await?;
        let user_id: Uuid = row.get("user_id");
        let mut permissions = HashMap::new();
        if personal {
            // The rights of the user as of now (roles and departments), never more than the scopes name. Without the
            // right to hold personal tokens (the administrator took it away) the token does not work any more.
            let held = self.load_permissions(user_id).await?;
            if !held.contains_key(crate::personal_tokens::PERSONAL_TOKENS_PERMISSION) {
                return Ok(None);
            }
            permissions = crate::personal_tokens::effective_permissions(&held, &scope_patterns, &inactive);
        } else {
            for pattern in &scope_patterns {
                for id in crate::permissions_catalog::expand_pattern(pattern) {
                    let Some(def) = crate::permissions_catalog::by_id(&id) else {
                        continue;
                    };
                    if crate::permissions_catalog::token_forbidden(def) {
                        continue;
                    }
                    let module = id.split('.').next().unwrap_or("");
                    if inactive.contains(module) {
                        continue;
                    }
                    merge_grant(&mut permissions, id, json!("brigade"));
                }
            }
        }
        Ok(Some(AuthedUser {
            id: user_id,
            username: row.get("username"),
            display_name: row.get("display_name"),
            person_id: row.get("person_id"),
            language: row.get("language"),
            email: row.get("email"),
            receive_digest: row.get("receive_digest"),
            hidden_tasks: row.get("hidden_tasks"),
            permissions,
            elevated_until: None,
            session_persistent: false,
            mfa_enrolled: false,
            password_hash_present: row
                .get::<Option<String>, _>("password_hash")
                .map(|h| !h.is_empty())
                .unwrap_or(false),
            oidc_subject: row.get("oidc_subject"),
            locked_permissions: HashMap::new(),
            session_id: None,
            idle_minutes: None,
            impersonator: None,
            via_token: true,
        }))
    }

    async fn delete_session(&self, session_id: &str) -> ApiResult<()> {
        sqlx::query(r#"delete from core.session where id = $1"#)
            .bind(session_id)
            .execute(&self.db.pool)
            .await?;
        Ok(())
    }

    /// Nest `Audit.log`: written immediately into `core.audit`.
    pub async fn audit(
        &self,
        action: &str,
        details: Value,
        user_id: Option<Uuid>,
        impersonator_id: Option<Uuid>,
    ) -> ApiResult<()> {
        let mut conn = self.db.pool.acquire().await?;
        audit_in(&mut conn, action, details, user_id, impersonator_id).await
    }

    /// Opens a session in which `actor` acts as `target_id`, for at most an hour (Nest `AuthService.impersonate`).
    /// Only for active, non-technical other users whose permissions the actor holds as well, so impersonation never
    /// widens what the actor may do. Not possible from an impersonated session.
    pub async fn impersonate(
        &self,
        actor: &AuthedUser,
        target_id: Uuid,
        reason: &str,
    ) -> ApiResult<String> {
        if actor.impersonator.is_some() {
            return Err(ForgaError::new(
                StatusCode::FORBIDDEN,
                "auth.impersonationNested",
            ));
        }
        if actor.id == target_id {
            return Err(ForgaError::new(
                StatusCode::BAD_REQUEST,
                "auth.impersonationSelf",
            ));
        }
        let target = sqlx::query(
            r#"select display_name from core."user"
               where id = $1 and active = true and technical = false"#,
        )
        .bind(target_id)
        .fetch_optional(&self.db.pool)
        .await?;
        let Some(target) = target else {
            return Err(ForgaError::new(
                StatusCode::NOT_FOUND,
                "auth.impersonationUnknownUser",
            ));
        };
        let target_name: String = target.get("display_name");
        // Both sides count everything held, locked behind step-up or not (Nest `widerThanActor`).
        let own = self.load_permissions(actor.id).await?;
        let wanted = self.load_permissions(target_id).await?;
        let mut wider: Vec<String> = wanted
            .iter()
            .filter(|(id, grant)| !grant_covered(own.get(*id), grant))
            .map(|(id, _)| id.clone())
            .collect();
        wider.sort();
        if !wider.is_empty() {
            let mut err = ForgaError::new(StatusCode::FORBIDDEN, "auth.impersonationWider");
            err.body.permissions = Some(wider);
            return Err(err);
        }

        let token = generate_secret();
        let now = Utc::now();
        sqlx::query(
            r#"insert into core.session
               (id, ref, user_id, created_at, expires_at, last_activity_at, persistent, impersonator_id, impersonation_reason)
               values ($1, $2, $3, $4, $5, $4, false, $6, $7)"#,
        )
        .bind(hash_secret(&token))
        .bind(Uuid::now_v7())
        .bind(target_id)
        .bind(now)
        .bind(now + Duration::minutes(IMPERSONATION_MINUTES))
        .bind(actor.id)
        .bind(reason)
        .execute(&self.db.pool)
        .await?;
        self.audit(
            "auth.impersonation-started",
            json!({ "targetId": target_id.to_string(), "targetName": target_name, "reason": reason }),
            Some(actor.id),
            None,
        )
        .await?;
        Ok(token)
    }

    /// Ends an impersonation session; the administrator continues with the original session.
    pub async fn end_impersonation(&self, token: &str, user: &AuthedUser) -> ApiResult<()> {
        let Some(impersonator) = &user.impersonator else {
            return Err(ForgaError::new(
                StatusCode::BAD_REQUEST,
                "auth.notImpersonating",
            ));
        };
        self.delete_session(&hash_secret(token)).await?;
        self.audit(
            "auth.impersonation-ended",
            json!({ "targetId": user.id.to_string(), "targetName": user.display_name }),
            Some(impersonator.id),
            Some(impersonator.id),
        )
        .await?;
        Ok(())
    }

    /// Nest `isPrivilegedAccount` for a user id (session rules: idle time, "remember me"; not the sign-in path exceptions).
    pub async fn is_privileged_user(&self, user_id: Uuid) -> ApiResult<bool> {
        Ok(is_privileged_account(self.load_permissions(user_id).await?.keys()))
    }

    /// Whether the user effectively holds `permission` (after step-up filtering).
    pub fn can(user: &AuthedUser, permission: &str) -> bool {
        user.permissions.contains_key(permission)
    }

    /// Permission is held but locked behind step-up (MFA on, session not elevated).
    pub async fn step_up_blocks(&self, user: &AuthedUser, permission: &str) -> ApiResult<bool> {
        // A token never shows a second factor: for it a step-up permission is simply not granted, never "locked".
        if user.via_token || !is_step_up_permission(permission) || !self.mfa_enabled().await? {
            return Ok(false);
        }
        if user.elevated_until.is_some() {
            return Ok(false);
        }
        // Re-load raw grants to see if the role would include it.
        let raw = self.load_permissions(user.id).await?;
        Ok(raw.contains_key(permission))
    }

    /// Everything the user's roles grant, locked behind step-up or not (Nest `allGrantsOfUser`).
    pub async fn held_permissions(&self, user_id: Uuid) -> ApiResult<HashMap<String, Value>> {
        Ok(load_held_permissions(&self.db.pool, user_id).await?)
    }

    /// A user may only be changed (password, e-mail, lock, roles, OIDC link) by someone holding all of his
    /// permissions, so `core.users.manage` cannot take over an administrator account (Nest `assertMayManage`).
    pub async fn assert_may_manage(&self, actor: &AuthedUser, target_id: Uuid) -> ApiResult<()> {
        let own = self.load_permissions(actor.id).await?;
        let wanted = self.load_permissions(target_id).await?;
        let mut wider: Vec<String> = wanted
            .iter()
            .filter(|(id, grant)| !grant_covered(own.get(*id), grant))
            .map(|(id, _)| id.clone())
            .collect();
        wider.sort();
        if !wider.is_empty() {
            let mut err = ForgaError::new(StatusCode::FORBIDDEN, "users.targetWider");
            err.body.permissions = Some(wider);
            return Err(err);
        }
        Ok(())
    }

    /// Nest `widerThanActor`: permissions of the assignments the actor does not hold to the same extent.
    pub async fn wider_than_actor(
        &self,
        actor: &AuthedUser,
        assignments: &[RoleGrantInput],
    ) -> ApiResult<Vec<String>> {
        let own = self.load_permissions(actor.id).await?;
        let wanted = grants_from_assignments(assignments, &sub_department_map(&self.db.pool).await?);
        let mut wider: Vec<String> = wanted
            .iter()
            .filter(|(id, grant)| !grant_covered(own.get(*id), grant))
            .map(|(id, _)| id.clone())
            .collect();
        wider.sort();
        Ok(wider)
    }

    /// Nest `holds`: permission brigade-wide or in one of the departments (including deactivated modules).
    pub async fn holds(
        &self,
        actor: &AuthedUser,
        permission: &str,
        department_ids: &[String],
    ) -> ApiResult<bool> {
        let own = self.load_permissions(actor.id).await?;
        Ok(match own.get(permission) {
            Some(Value::String(s)) if s == "brigade" => true,
            Some(Value::Array(items)) => {
                department_ids.iter().any(|d| items.iter().any(|v| v.as_str() == Some(d.as_str())))
            }
            _ => false,
        })
    }

    async fn load_permissions(&self, user_id: Uuid) -> ApiResult<HashMap<String, Value>> {
        Ok(load_held_permissions(&self.db.pool, user_id).await?)
    }

    pub async fn session_response(&self, user: &AuthedUser) -> ApiResult<SessionResponse> {
        let mfa_enabled = self.mfa_enabled().await?;
        // Session lists step-up permissions from roles even while locked (Nest behaviour): `held` = locked + effective.
        let mut held = user.locked_permissions.clone();
        held.extend(user.permissions.clone());
        let step_up: Vec<String> = if mfa_enabled {
            // In the order of the permission catalog (Nest: registry order of the manifests).
            crate::permissions_catalog::all()
                .iter()
                .filter(|p| p.step_up && held.contains_key(&p.id))
                .map(|p| p.id.clone())
                .collect()
        } else {
            vec![]
        };
        // During an impersonation the administrator's factor counts.
        let factor_owner = user.factor_owner();
        let recovery_left: Option<i64> = if user.mfa_enrolled {
            let codes: Option<Value> = sqlx::query_scalar(
                r#"select recovery_codes from core.user_mfa where user_id = $1 and confirmed_at is not null"#,
            )
            .bind(factor_owner)
            .fetch_optional(&self.db.pool)
            .await?;
            Some(
                codes
                    .and_then(|v| v.as_array().map(|a| a.len() as i64))
                    .unwrap_or(0),
            )
        } else {
            None
        };
        let oidc: Option<Value> =
            sqlx::query_scalar(r#"select value from core.setting where section = 'oidc'"#)
                .fetch_optional(&self.db.pool)
                .await?;
        let provider_step_up = oidc
            .as_ref()
            .map(|o| {
                o.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false)
                    && o.get("stepUpViaProvider").and_then(|v| v.as_bool()).unwrap_or(false)
            })
            .unwrap_or(false);
        let via_provider = mfa_enabled
            && user.impersonator.is_none()
            && user.oidc_subject.is_some()
            && provider_step_up;
        Ok(SessionResponse {
            user: SessionUser {
                id: user.id.to_string(),
                username: user.username.clone(),
                display_name: user.display_name.clone(),
                person_id: user.person_id.clone(),
                language: user.language.clone(),
                email: user.email.clone(),
                pending_email: crate::password_reset::pending_email(&self.db.pool, user.id).await?,
                receive_digest: user.receive_digest,
                hidden_tasks: user.hidden_tasks.clone(),
            },
            permissions: json!(held),
            impersonator: user.impersonator.as_ref().map(|i| {
                json!({
                    "id": i.id.to_string(),
                    "displayName": i.display_name,
                    "endsAt": i.ends_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                })
            }),
            step_up_permissions: step_up,
            elevated_until: user.elevated_until.map(iso_ms),
            mfa: MfaStatus {
                enrolled: user.mfa_enrolled,
                available: self.config.secret_key.is_some(),
                password_required: user.password_hash_present,
                recovery_codes_left: recovery_left,
                via_provider,
                enabled: mfa_enabled,
            },
            current: SessionCurrent {
                persistent: user.session_persistent,
                idle_minutes: user.idle_minutes,
            },
            via_token: user.via_token,
        })
    }

    pub async fn step_up(
        &self,
        token: &str,
        user: &AuthedUser,
        input: StepUpRequest,
    ) -> ApiResult<ElevatedResponse> {
        // During an impersonation the administrator's own factor confirms.
        let owner = user.factor_owner();
        let row = sqlx::query(
            r#"select secret, last_step, locked_until, recovery_codes, failures, failure_window_start
               from core.user_mfa
               where user_id = $1 and confirmed_at is not null"#,
        )
        .bind(owner)
        .fetch_optional(&self.db.pool)
        .await?;
        let Some(row) = row else {
            return Err(ForgaError::new(
                StatusCode::BAD_REQUEST,
                "auth.mfaNotEnrolled",
            ));
        };
        let locked_until: Option<chrono::DateTime<Utc>> = row.get("locked_until");
        if locked_until.map(|t| t > Utc::now()).unwrap_or(false) {
            return Err(ForgaError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "auth.stepUpLocked",
            ));
        }

        // Nest `MfaService.stepUp`: factor + optional recoveryCodesLeft for the audit trail.
        enum Outcome {
            Ok { factor: &'static str, left: Option<usize> },
            Failed,
        }
        let outcome = if let Some(recovery) = input.recovery_code.as_deref().filter(|s| !s.is_empty()) {
            match self
                .consume_recovery_code(owner, recovery, row.get("recovery_codes"))
                .await?
            {
                Some(left) => Outcome::Ok {
                    factor: "recovery-code",
                    left: Some(left),
                },
                None => Outcome::Failed,
            }
        } else {
            let stored: String = row.get("secret");
            let key = server_key(self.config.secret_key.as_deref()).ok_or_else(|| {
                ForgaError::new(StatusCode::SERVICE_UNAVAILABLE, "auth.mfaNoSecretKey")
            })?;
            let secret = decrypt_secret(&stored, &key).ok_or_else(|| {
                ForgaError::new(StatusCode::SERVICE_UNAVAILABLE, "auth.mfaNoSecretKey")
            })?;
            let code = input.code.unwrap_or_default();
            let last_step: Option<i32> = row.get("last_step");
            let now_ms = Utc::now().timestamp_millis() as u64;
            if let Some(step) = verify_totp(&secret, &code, now_ms, last_step.map(|s| s as i64)) {
                sqlx::query(
                    r#"update core.user_mfa set last_step = $1, failures = 0, failure_window_start = null, locked_until = null
                       where user_id = $2"#,
                )
                .bind(step as i32)
                .bind(owner)
                .execute(&self.db.pool)
                .await?;
                Outcome::Ok {
                    factor: "totp",
                    left: None,
                }
            } else {
                Outcome::Failed
            }
        };

        let Outcome::Ok { factor, left } = outcome else {
            // Nest `refuse(..., 'step-up')`: audit + `auth.stepUpLocked` on the attempt that locks.
            let locked = self.record_step_up_failure(owner).await?;
            let mut details = json!({ "during": "step-up" });
            if locked {
                details["locked"] = json!(true);
            }
            let _ = self
                .audit(
                    "auth.step-up-failed",
                    details,
                    Some(user.id),
                    user.impersonator.as_ref().map(|i| i.id),
                )
                .await;
            return if locked {
                Err(ForgaError::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "auth.stepUpLocked",
                ))
            } else {
                Err(ForgaError::new(StatusCode::BAD_REQUEST, "auth.invalidCode"))
            };
        };

        let elevated = trunc_ms(Utc::now() + Duration::minutes(STEP_UP_MINUTES));
        sqlx::query(r#"update core.session set elevated_until = $1 where id = $2"#)
            .bind(elevated)
            .bind(hash_secret(token))
            .execute(&self.db.pool)
            .await?;
        let mut details = json!({ "factor": factor });
        if let Some(left) = left {
            details["recoveryCodesLeft"] = json!(left);
        }
        self.audit(
            "auth.step-up",
            details,
            Some(user.id),
            user.impersonator.as_ref().map(|i| i.id),
        )
        .await?;
        Ok(ElevatedResponse {
            elevated_until: iso_ms(elevated),
        })
    }

    /// Consumes one recovery code. `Some(left)` on success, `None` when the code is unknown.
    async fn consume_recovery_code(
        &self,
        user_id: Uuid,
        recovery: &str,
        codes: Value,
    ) -> ApiResult<Option<usize>> {
        // Nest `hashRecoveryCode` (normalise then SHA-256); same as enrolment storage.
        let want = crate::totp::hash_recovery_code(recovery);
        let Some(arr) = codes.as_array() else {
            return Ok(None);
        };
        let mut next = Vec::new();
        let mut found = false;
        for c in arr {
            let Some(h) = c.as_str() else { continue };
            if !found && h == want {
                found = true;
                continue;
            }
            next.push(json!(h));
        }
        if !found {
            return Ok(None);
        }
        let left = next.len();
        sqlx::query(
            r#"update core.user_mfa set recovery_codes = $1::jsonb, failures = 0,
               failure_window_start = null, locked_until = null where user_id = $2"#,
        )
        .bind(Value::Array(next))
        .bind(user_id)
        .execute(&self.db.pool)
        .await?;
        Ok(Some(left))
    }

    /// Nest `countFailure`: 5 failures in 15 min → lock 15 min and reset the counter. Returns whether locked.
    async fn record_step_up_failure(&self, user_id: Uuid) -> ApiResult<bool> {
        let now = Utc::now();
        let row = sqlx::query(
            r#"select failures, failure_window_start from core.user_mfa where user_id = $1"#,
        )
        .bind(user_id)
        .fetch_one(&self.db.pool)
        .await?;
        let mut failures: i32 = row.get("failures");
        let window_start: Option<chrono::DateTime<Utc>> = row.get("failure_window_start");
        let window_fresh = window_start
            .map(|t| now - t > Duration::minutes(15))
            .unwrap_or(true);
        if window_fresh {
            failures = 1;
            sqlx::query(
                r#"update core.user_mfa set failures = 1, failure_window_start = $1 where user_id = $2"#,
            )
            .bind(now)
            .bind(user_id)
            .execute(&self.db.pool)
            .await?;
        } else {
            failures += 1;
            sqlx::query(r#"update core.user_mfa set failures = $1 where user_id = $2"#)
                .bind(failures)
                .bind(user_id)
                .execute(&self.db.pool)
                .await?;
        }
        if failures >= 5 {
            let until = now + Duration::minutes(15);
            // Nest resets failures/window when locking so the next window starts clean after unlock.
            sqlx::query(
                r#"update core.user_mfa set locked_until = $1, failures = 0, failure_window_start = null
                   where user_id = $2"#,
            )
            .bind(until)
            .bind(user_id)
            .execute(&self.db.pool)
            .await?;
            return Ok(true);
        }
        Ok(false)
    }

    pub async fn end_step_up(&self, token: &str) -> ApiResult<()> {
        sqlx::query(r#"update core.session set elevated_until = null where id = $1"#)
            .bind(hash_secret(token))
            .execute(&self.db.pool)
            .await?;
        Ok(())
    }
}

/// Permissions that need a confirmed MFA step-up while MFA is enabled (Nest module manifests).
pub fn is_step_up_permission(id: &str) -> bool {
    crate::permissions_catalog::by_id(id).is_some_and(|p| p.step_up)
}

/// A department with all departments below it, recursively (Nest `OrganizationDirectory.subDepartments`).
pub async fn sub_department_map(pool: &PgPool) -> Result<HashMap<String, Vec<String>>, sqlx::Error> {
    let rows = sqlx::query("select id::text as id, parent_id::text as parent_id from masterdata.department")
        .fetch_all(pool)
        .await
        .unwrap_or_default();
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    let mut all = Vec::new();
    for r in &rows {
        let id: String = r.get("id");
        if let Some(parent) = r.get::<Option<String>, _>("parent_id") {
            children.entry(parent).or_default().push(id.clone());
        }
        all.push(id);
    }
    let mut result = HashMap::new();
    for id in all {
        let mut seen: Vec<String> = Vec::new();
        let mut queue = std::collections::VecDeque::from([id.clone()]);
        while let Some(next) = queue.pop_front() {
            if seen.contains(&next) {
                continue;
            }
            seen.push(next.clone());
            queue.extend(children.get(&next).cloned().unwrap_or_default());
        }
        result.insert(id, seen);
    }
    Ok(result)
}

fn department_scoped(id: &str) -> bool {
    crate::permissions_catalog::by_id(id).is_none_or(|p| p.scope == "department")
}

/// Nest `computeGrants`: brigade-wide wins; an assignment to a department covers the departments below it and only
/// grants permissions of department scope.
fn add_grants(
    map: &mut HashMap<String, Value>,
    patterns: &[String],
    department: Option<&str>,
    subs: &HashMap<String, Vec<String>>,
) {
    for pattern in patterns {
        for id in expand_permission_pattern(pattern, &known_permission_ids()) {
            match department {
                None => merge_grant(map, id, json!("brigade")),
                Some(d) => {
                    if !department_scoped(&id) {
                        continue;
                    }
                    let mut covered = vec![json!(d)];
                    for sub in subs.get(d).into_iter().flatten() {
                        if sub != d {
                            covered.push(json!(sub));
                        }
                    }
                    merge_grant(map, id, Value::Array(covered));
                }
            }
        }
    }
}

/// Nest `AuthService` grant expansion for a user (roles → permissions), without a session.
pub async fn load_held_permissions(pool: &PgPool, user_id: Uuid) -> Result<HashMap<String, Value>, sqlx::Error> {
    let rows = sqlx::query(
        r#"select r.permissions, r.permissions_all_departments, a.department_id
           from core.role_assignment a
           join core.role r on r.id = a.role_id
           where a.user_id = $1"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let subs = sub_department_map(pool).await?;
    let mut map = HashMap::new();
    let strings = |v: Value| -> Vec<String> {
        v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
    };
    for row in rows {
        let dept: Option<String> = row.get("department_id");
        add_grants(&mut map, &strings(row.get("permissions")), dept.as_deref(), &subs);
        // `permissionsAllDepartments` are patterns of their own that always apply brigade-wide.
        add_grants(&mut map, &strings(row.get("permissions_all_departments")), None, &subs);
    }
    Ok(map)
}

/// Nest `AuthService.onApplicationBootstrap`: inactive users without `locked_at` start the retention clock now
/// (accounts locked before the lock date was recorded, e.g. API-token revoke that only sets `active = false`).
pub async fn backfill_locked_at_on_bootstrap(pool: &PgPool) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        r#"update core."user" set locked_at = now() where active = false and locked_at is null"#,
    )
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Nest `CoreMeasures` step-up enrolment: users who hold at least one step-up permission vs. those among them with MFA.
pub async fn step_up_enrolment_counts(pool: &PgPool) -> Result<(i64, i64), sqlx::Error> {
    let users: Vec<Uuid> = sqlx::query_scalar(r#"select id from core."user" where active and not technical"#)
        .fetch_all(pool)
        .await?;
    let enrolled: HashSet<Uuid> = sqlx::query_scalar(
        r#"select user_id from core.user_mfa where confirmed_at is not null"#,
    )
    .fetch_all(pool)
    .await
    .unwrap_or_else(crate::error::log_default)
    .into_iter()
    .collect();
    let mut needing = 0_i64;
    let mut missing = 0_i64;
    for user_id in users {
        let grants = load_held_permissions(pool, user_id).await?;
        if !grants.keys().any(|p| is_step_up_permission(p)) {
            continue;
        }
        needing += 1;
        if !enrolled.contains(&user_id) {
            missing += 1;
        }
    }
    Ok((needing, missing))
}

fn expand_permission_pattern(pattern: &str, catalog: &[String]) -> Vec<String> {
    // Prefer the rich catalog (explicit permissions are not covered by wildcards).
    let expanded = crate::permissions_catalog::expand_pattern(pattern);
    if !expanded.is_empty() || pattern == "*" || pattern.ends_with(".*") {
        return expanded;
    }
    if catalog.iter().any(|id| id == pattern) {
        return vec![pattern.to_string()];
    }
    vec![pattern.to_string()]
}

fn known_permission_ids() -> Vec<String> {
    let from_catalog: Vec<String> = crate::permissions_catalog::all().iter().map(|p| p.id.clone()).collect();
    if !from_catalog.is_empty() {
        return from_catalog;
    }
    const EMBEDDED: &str = include_str!("permissions.json");
    if let Ok(arr) = serde_json::from_str::<Vec<String>>(EMBEDDED) {
        if !arr.is_empty() {
            return arr;
        }
    }
    vec!["core.users.manage".into(), "core.settings.manage".into()]
}

/// Effective grants of role pattern assignments (Nest `computeGrants`).
pub fn grants_from_assignments(
    assignments: &[RoleGrantInput],
    subs: &HashMap<String, Vec<String>>,
) -> HashMap<String, Value> {
    let mut map = HashMap::new();
    for a in assignments {
        add_grants(&mut map, &a.permissions, a.department_id.as_deref(), subs);
        add_grants(&mut map, &a.permissions_all_departments, None, subs);
    }
    map
}

/// At least one active non-technical user must keep `*` brigade-wide (Nest `assertAdministratorRemains`).
pub async fn assert_administrator_remains(pool: &PgPool) -> ApiResult<()> {
    let remaining: i64 = sqlx::query_scalar(
        r#"select count(*)::bigint from core.role_assignment a
           join core.role r on r.id = a.role_id
           join core."user" u on u.id = a.user_id
           where a.department_id is null
             and u.active = true and u.technical = false
             and r.permissions @> '["*"]'::jsonb"#,
    )
    .fetch_one(pool)
    .await?;
    if remaining == 0 {
        return Err(ForgaError::bad_request("users.lastAdministrator"));
    }
    Ok(())
}

/// Does an account holding these permissions count as privileged (Nest `isPrivilegedAccount`)? Those with step-up or
/// `privileged` (`backup.manage`, `privacy.manage` are step-up as well) get the shorter idle time and never stay signed in.
pub fn is_privileged_account<'a>(permissions: impl IntoIterator<Item = &'a String>) -> bool {
    permissions.into_iter().any(|p| is_step_up_permission(p))
}

/// Nest `computeGrants`: brigade-wide wins, department grants add up.
fn merge_grant(map: &mut HashMap<String, Value>, id: String, grant: Value) {
    match map.get(&id) {
        Some(existing) if existing == "brigade" => {}
        Some(existing) if grant != "brigade" => {
            let mut departments: Vec<Value> = existing.as_array().cloned().unwrap_or_default();
            for d in grant.as_array().cloned().unwrap_or_default() {
                if !departments.contains(&d) {
                    departments.push(d);
                }
            }
            map.insert(id, Value::Array(departments));
        }
        _ => {
            map.insert(id, grant);
        }
    }
}

/// Nest `addressAllowed`: client IP matches an exact address or IPv4/IPv6 CIDR in the token allow-list.
/// Whether an address (as text) is inside one of the addresses or networks.
pub(crate) fn address_matches(ip: &str, entries: &[String]) -> bool {
    address_allowed(Some(ip), entries)
}

fn address_allowed(ip: Option<&str>, entries: &[String]) -> bool {
    let client = ip.unwrap_or("").replacen("::ffff:", "", 1);
    if client.is_empty() {
        return false;
    }
    let client_v4 = parse_ipv4(&client);
    let client_v6 = if client_v4.is_none() { parse_ipv6(&client) } else { None };
    if client_v4.is_none() && client_v6.is_none() {
        return false;
    }
    for entry in entries {
        let entry = entry.trim();
        let (addr, prefix) = match entry.split_once('/') {
            Some((a, p)) => (a.trim(), p.trim().parse::<u32>().ok()),
            None => (entry, None),
        };
        if let Some(want) = parse_ipv4(addr) {
            let Some(client) = client_v4 else { continue };
            match prefix {
                None => {
                    if want == client {
                        return true;
                    }
                }
                Some(bits) if bits <= 32 => {
                    let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
                    if (want & mask) == (client & mask) {
                        return true;
                    }
                }
                _ => {}
            }
            continue;
        }
        if let Some(want) = parse_ipv6(addr) {
            let Some(client) = client_v6 else { continue };
            match prefix {
                None => {
                    if want == client {
                        return true;
                    }
                }
                Some(bits) if bits <= 128 => {
                    if ipv6_prefix_match(want, client, bits) {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    false
}

fn parse_ipv4(s: &str) -> Option<u32> {
    let parts: Vec<_> = s.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let mut out = 0u32;
    for p in parts {
        let n: u32 = p.parse().ok()?;
        if n > 255 {
            return None;
        }
        out = (out << 8) | n;
    }
    Some(out)
}

fn parse_ipv6(s: &str) -> Option<u128> {
    // Expand :: once, then parse eight hextets.
    let s = s.to_lowercase();
    if s.matches("::").count() > 1 {
        return None;
    }
    let (left, right) = if let Some((l, r)) = s.split_once("::") {
        (l, r)
    } else {
        (s.as_str(), "")
    };
    let mut left_parts: Vec<&str> = if left.is_empty() { vec![] } else { left.split(':').collect() };
    let right_parts: Vec<&str> = if right.is_empty() { vec![] } else { right.split(':').collect() };
    if left_parts.len() + right_parts.len() > 8 {
        return None;
    }
    while left_parts.len() + right_parts.len() < 8 {
        left_parts.push("0");
    }
    left_parts.extend(right_parts);
    if left_parts.len() != 8 {
        return None;
    }
    let mut out = 0u128;
    for p in left_parts {
        let n = u16::from_str_radix(p, 16).ok()?;
        out = (out << 16) | u128::from(n);
    }
    Some(out)
}

fn ipv6_prefix_match(a: u128, b: u128, bits: u32) -> bool {
    if bits == 0 {
        return true;
    }
    let mask = u128::MAX << (128 - bits);
    (a & mask) == (b & mask)
}

/// Nest `shortAddress` for audit details / session rows.
fn short_address(ip: Option<&str>) -> Option<String> {
    let raw = ip?.trim();
    if raw.is_empty() {
        return None;
    }
    let client = raw.replacen("::ffff:", "", 1);
    if let Some(v4) = parse_ipv4(&client) {
        let a = (v4 >> 24) & 0xff;
        let b = (v4 >> 16) & 0xff;
        let c = (v4 >> 8) & 0xff;
        return Some(format!("{a}.{b}.{c}.x"));
    }
    let parts: Vec<_> = client.split(':').filter(|p| !p.is_empty()).collect();
    if parts.len() >= 3 {
        return Some(format!("{}:{}:{}:…", parts[0], parts[1], parts[2]));
    }
    Some(client)
}

/// Nest `shortUserAgent`: browser + major version + system, else first 60 chars.
fn short_user_agent(user_agent: Option<&str>) -> Option<String> {
    let agent = user_agent?.trim();
    if agent.is_empty() {
        return None;
    }
    let browser = browser_label(agent);
    let system = system_label(agent);
    match (browser, system) {
        (None, None) => Some(agent.chars().take(60).collect()),
        (b, s) => Some([b.as_deref(), s].into_iter().flatten().collect::<Vec<_>>().join(" · ")),
    }
}

fn version_after(agent: &str, markers: &[&str]) -> Option<String> {
    for marker in markers {
        if let Some(rest) = agent.split(marker).nth(1) {
            let ver: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !ver.is_empty() {
                return Some(ver);
            }
        }
    }
    None
}

fn browser_label(agent: &str) -> Option<String> {
    // Order matches Nest `BROWSERS` (Edge before Chrome, Firefox before Chrome, …).
    if let Some(v) = version_after(agent, &["EdgiOS/", "EdgA/", "Edge/", "Edg/"]) {
        return Some(format!("Edge {v}"));
    }
    if let Some(v) = version_after(agent, &["OPR/"]) {
        return Some(format!("Opera {v}"));
    }
    if let Some(v) = version_after(agent, &["SamsungBrowser/"]) {
        return Some(format!("Samsung Internet {v}"));
    }
    if let Some(v) = version_after(agent, &["Firefox/", "FxiOS/"]) {
        return Some(format!("Firefox {v}"));
    }
    if let Some(v) = version_after(agent, &["Chrome/", "CriOS/"]) {
        return Some(format!("Chrome {v}"));
    }
    if agent.contains("Safari") {
        if let Some(v) = version_after(agent, &["Version/"]) {
            return Some(format!("Safari {v}"));
        }
    }
    None
}

fn system_label(agent: &str) -> Option<&'static str> {
    if agent.contains("iPhone") || agent.contains("iPad") || agent.contains("iPod") {
        Some("iOS")
    } else if agent.contains("Android") {
        Some("Android")
    } else if agent.contains("Windows") {
        Some("Windows")
    } else if agent.contains("Mac OS X") || agent.contains("Macintosh") {
        Some("macOS")
    } else if agent.contains("CrOS") {
        Some("ChromeOS")
    } else if agent.contains("Linux") {
        Some("Linux")
    } else {
        None
    }
}

/// Does `own` cover `wanted` (Nest `widerThan`)? Brigade-wide covers everything; departments must be a subset.
fn grant_covered(own: Option<&Value>, wanted: &Value) -> bool {
    let Some(own) = own else { return false };
    if own == "brigade" {
        return true;
    }
    if wanted == "brigade" {
        return false;
    }
    let own = own.as_array().cloned().unwrap_or_default();
    wanted
        .as_array()
        .map(|w| w.iter().all(|d| own.contains(d)))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn security_settings_defaults_and_bounds() {
        let d = SecuritySettings::from_value(None);
        assert_eq!((d.idle_minutes_privileged, d.idle_minutes_other), (60, 480));
        // MFA off by default in Rust (Nest Zod default is on); allowRemember / notifyImpersonation stay on.
        assert!(!d.mfa_enabled && d.allow_remember && d.notify_impersonation);
        let s = SecuritySettings::from_value(Some(&json!({
            "idleMinutesPrivileged": 15, "idleMinutesOther": 1, "allowRemember": false, "mfaEnabled": true
        })));
        // Out of range (`min(5)`) falls back to the default like a failed zod parse would be corrected.
        assert_eq!((s.idle_minutes_privileged, s.idle_minutes_other), (15, 480));
        assert!(!s.allow_remember);
        assert!(s.mfa_enabled);
    }

    #[test]
    fn grants_merge_and_cover_like_nest() {
        let mut map = HashMap::new();
        merge_grant(&mut map, "a".into(), json!(["d1"]));
        merge_grant(&mut map, "a".into(), json!(["d2"]));
        assert_eq!(map["a"], json!(["d1", "d2"]));
        merge_grant(&mut map, "a".into(), json!("brigade"));
        assert_eq!(map["a"], json!("brigade"));
        merge_grant(&mut map, "a".into(), json!(["d3"]));
        assert_eq!(map["a"], json!("brigade"));

        assert!(grant_covered(Some(&json!("brigade")), &json!(["d1"])));
        assert!(grant_covered(Some(&json!(["d1", "d2"])), &json!(["d1"])));
        assert!(!grant_covered(Some(&json!(["d1"])), &json!("brigade")));
        assert!(!grant_covered(Some(&json!(["d1"])), &json!(["d2"])));
        assert!(!grant_covered(None, &json!(["d1"])));
    }

    fn assign(patterns: &[&str], department: Option<&str>) -> RoleGrantInput {
        RoleGrantInput {
            permissions: patterns.iter().map(|p| p.to_string()).collect(),
            permissions_all_departments: vec![],
            department_id: department.map(str::to_string),
        }
    }

    #[test]
    fn assignments_without_department_grant_brigade_wide() {
        let grants = grants_from_assignments(&[assign(&["*"], None)], &HashMap::new());
        assert!(!grants.is_empty());
        assert!(grants.values().all(|g| g == "brigade"));
        assert_eq!(grants.get("incidents.reports.delete"), Some(&json!("brigade")));
    }

    #[test]
    fn an_explicit_permission_stays_out_of_a_module_wildcard() {
        let wildcard = grants_from_assignments(&[assign(&["incidents.*"], None)], &HashMap::new());
        assert!(wildcard.contains_key("incidents.reports.release"));
        assert!(!wildcard.contains_key("incidents.reports.delete"));
        let exact = grants_from_assignments(&[assign(&["incidents.reports.delete"], None)], &HashMap::new());
        assert_eq!(exact.get("incidents.reports.delete"), Some(&json!("brigade")));
    }

    #[test]
    fn departments_are_collected_and_brigade_only_permissions_are_ignored_for_department_assignments() {
        let grants = grants_from_assignments(
            &[assign(&["masterdata.*"], Some("weidenhain")), assign(&["masterdata.persons.read"], Some("ahornfeld"))],
            &HashMap::new(),
        );
        assert_eq!(grants["masterdata.persons.read"], json!(["weidenhain", "ahornfeld"]));
        assert!(!grants.contains_key("masterdata.catalogs.manage"));
    }

    #[test]
    fn a_brigade_wide_assignment_wins_over_department_assignments_in_any_order() {
        let department = assign(&["masterdata.persons.read"], Some("ahornfeld"));
        let brigade = assign(&["masterdata.persons.read"], None);
        let subs = HashMap::new();
        assert_eq!(grants_from_assignments(&[department.clone(), brigade.clone()], &subs)["masterdata.persons.read"], json!("brigade"));
        assert_eq!(grants_from_assignments(&[brigade, department], &subs)["masterdata.persons.read"], json!("brigade"));
    }

    #[test]
    fn a_department_assignment_extends_to_the_departments_below_it() {
        let below = HashMap::from([("musterstadt".to_string(), vec!["musterstadt".to_string(), "jugend".to_string(), "alters".to_string()])]);
        let grants = grants_from_assignments(&[assign(&["masterdata.persons.read"], Some("musterstadt"))], &below);
        assert_eq!(grants["masterdata.persons.read"], json!(["musterstadt", "jugend", "alters"]));
    }

    #[test]
    fn privileged_means_step_up_permission() {
        let admin = vec!["core.users.manage".to_string()];
        let plain = vec!["training.read".to_string()];
        assert!(is_privileged_account(admin.iter()));
        assert!(!is_privileged_account(plain.iter()));
    }

    #[test]
    fn short_user_agent_and_address_match_nest() {
        assert_eq!(short_address(Some("203.0.113.77")).as_deref(), Some("203.0.113.x"));
        assert_eq!(short_address(Some("::ffff:203.0.113.77")).as_deref(), Some("203.0.113.x"));
        assert_eq!(
            short_address(Some("2001:db8:85a3:0:0:8a2e:370:7334")).as_deref(),
            Some("2001:db8:85a3:…")
        );
        assert_eq!(short_address(Some("")), None);
        assert_eq!(
            short_user_agent(Some(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:131.0) Gecko/20100101 Firefox/131.0"
            ))
            .as_deref(),
            Some("Firefox 131 · Windows")
        );
        assert_eq!(
            short_user_agent(Some(
                "Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Mobile/15E148 Safari/604.1"
            ))
            .as_deref(),
            Some("Safari 17 · iOS")
        );
        assert_eq!(
            short_user_agent(Some(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36 Edg/130.0.0.0"
            ))
            .as_deref(),
            Some("Edge 130 · Windows")
        );
        assert_eq!(short_user_agent(Some("curl/8.4.0")).as_deref(), Some("curl/8.4.0"));
        assert_eq!(short_user_agent(None), None);
    }
}

/// Nest stores and shows instants in milliseconds (`2026-12-07T06:19:59.418Z`); the same here, so a value read back
/// from the database equals the one that was returned when it was written.
pub fn trunc_ms(t: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
    use chrono::Timelike;
    t.with_nanosecond(t.nanosecond() / 1_000_000 * 1_000_000).unwrap_or(t)
}

pub fn iso_ms(t: chrono::DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Writes an audit entry on a connection, so it can be part of a transaction (nothing without its entry). While a request
/// authenticated with an API token, the entry carries it as `viaTokenId`. This is the one place that writes `core.audit`
/// for a request: modules call `audit_for` or `audit_raw`, not their own `insert`.
pub async fn audit_in(
    conn: &mut sqlx::PgConnection,
    action: &str,
    details: Value,
    user_id: Option<Uuid>,
    impersonator_id: Option<Uuid>,
) -> ApiResult<()> {
    write_audit(conn, action, details, user_id.map(|u| u.to_string()), impersonator_id.map(|u| u.to_string())).await
}

/// Audit entry of the user of the request (with the impersonator, if an administrator acts as the user).
pub async fn audit_for(pool: &PgPool, user: &AuthedUser, action: &str, details: Value) -> ApiResult<()> {
    let mut conn = pool.acquire().await?;
    audit_in(&mut conn, action, details, Some(user.id), user.impersonator.as_ref().map(|i| i.id)).await
}

/// Audit entry with the ids as text (modules that only have the ids).
pub async fn audit_raw(
    pool: &PgPool,
    user_id: Option<&str>,
    impersonator_id: Option<&str>,
    action: &str,
    details: Value,
) -> ApiResult<()> {
    let mut conn = pool.acquire().await?;
    write_audit(&mut conn, action, details, user_id.map(str::to_string), impersonator_id.map(str::to_string)).await
}

async fn write_audit(
    conn: &mut sqlx::PgConnection,
    action: &str,
    mut details: Value,
    user_id: Option<String>,
    impersonator_id: Option<String>,
) -> ApiResult<()> {
    if let (Some(token), Some(map)) = (crate::personal_tokens::current_token(), details.as_object_mut()) {
        map.insert("viaTokenId".into(), json!(token.to_string()));
    }
    sqlx::query(
        r#"insert into core.audit (id, "timestamp", user_id, impersonator_id, action, details)
           values ($1, now(), $2, $3, $4, $5)"#,
    )
    .bind(Uuid::now_v7())
    .bind(user_id)
    .bind(impersonator_id)
    .bind(action)
    .bind(details)
    .execute(conn)
    .await?;
    Ok(())
}
