//! Session and login against the shared PostgreSQL schema.

use std::collections::HashMap;
use std::sync::Arc;

use axum::http::StatusCode;
use chrono::{Duration, Utc};
use forga_contracts::{
    ElevatedResponse, LoginRequest, MfaStatus, OkResponse, SessionCurrent, SessionResponse,
    SessionUser, SetupRequest, SetupState, StepUpRequest,
};
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::config::Config;
use crate::crypto::{decrypt_secret, server_key};
use crate::db::Db;
use crate::error::{ApiResult, ForgaError};
use crate::password::{generate_secret, hash_password, hash_secret, verify_password};
use crate::rate_limits::{self, LOGIN_RULE};
use crate::totp::verify_totp;

pub const SESSION_COOKIE: &str = "forga_session";
pub const ORIGINAL_SESSION_COOKIE: &str = "forga_session_original";
const SESSION_DURATION_DAYS: i64 = 14;
const STEP_UP_MINUTES: i64 = 30;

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

    pub fn is_setup_token(&self, token: &str) -> bool {
        let expected = match &self.config.setup_token {
            Some(t) => t.as_str(),
            None => return false,
        };
        // Constant-time via equal-length SHA-256 digests (same as Nest).
        hash_secret(token) == hash_secret(expected)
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
                        .and_then(|v| v.as_str())
                        .unwrap_or("Gemeinde-Konto")
                        .to_string(),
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

    async fn security_allow_remember(&self) -> ApiResult<bool> {
        let security: Option<Value> =
            sqlx::query_scalar(r#"select value from core.setting where section = 'security'"#)
                .fetch_optional(&self.db.pool)
                .await?;
        Ok(security
            .as_ref()
            .and_then(|v| v.get("allowRemember"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true))
    }

    async fn mfa_enabled(&self) -> ApiResult<bool> {
        let security: Option<Value> =
            sqlx::query_scalar(r#"select value from core.setting where section = 'security'"#)
                .fetch_optional(&self.db.pool)
                .await?;
        Ok(security
            .as_ref()
            .and_then(|v| v.get("mfaEnabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true))
    }

    pub async fn setup(&self, input: SetupRequest) -> ApiResult<(String, OkResponse)> {
        if !self.setup_required().await? {
            return Err(ForgaError::new(StatusCode::CONFLICT, "setup.done"));
        }
        if !self.is_setup_token(&input.setup_token) {
            return Err(ForgaError::new(StatusCode::FORBIDDEN, "setup.invalidToken"));
        }
        let password_hash = hash_password(&input.password)
            .map_err(|_| ForgaError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal.error"))?;
        let user_id = Uuid::now_v7();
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
        // Ensure administrator role exists (seeded by Nest role templates normally).
        let role_id: Option<Uuid> = sqlx::query_scalar(
            r#"select id from core.role where template_key = 'administrator' limit 1"#,
        )
        .fetch_optional(&mut *tx)
        .await?;
        let role_id = match role_id {
            Some(id) => id,
            None => {
                let id = Uuid::now_v7();
                sqlx::query(
                    r#"insert into core.role (id, name, template_key, description, permissions, permissions_all_departments, version)
                       values ($1, $2::jsonb, 'administrator', $3::jsonb, $4::jsonb, '[]'::jsonb, 1)"#,
                )
                .bind(id)
                .bind(json!({"de": "Administrator", "en": "Administrator"}))
                .bind(json!({"de": "", "en": ""}))
                .bind(json!(["core.*"]))
                .execute(&mut *tx)
                .await?;
                id
            }
        };
        sqlx::query(
            r#"insert into core."user"
               (id, username, display_name, email, password_hash, language, receive_digest, hidden_tasks, active, technical, version)
               values ($1, $2, $3, $4, $5, $6, true, '[]'::jsonb, true, false, 1)"#,
        )
        .bind(user_id)
        .bind(&input.username)
        .bind(&input.display_name)
        .bind(&input.email)
        .bind(&password_hash)
        .bind(&input.language)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"insert into core.role_assignment (id, user_id, role_id, department_id)
               values ($1, $2, $3, null)"#,
        )
        .bind(Uuid::now_v7())
        .bind(user_id)
        .bind(role_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"insert into core.setting (section, value, version)
               values ('brigade', $1::jsonb, 1)
               on conflict (section) do update set value = excluded.value, version = core.setting.version + 1"#,
        )
        .bind(json!({ "name": input.brigade_name }))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let token = self
            .open_session(user_id, false, None)
            .await?;
        Ok((token, OkResponse { ok: true, persistent: None }))
    }

    pub async fn login(
        &self,
        input: LoginRequest,
        ip: Option<&str>,
    ) -> ApiResult<(String, OkResponse)> {
        let lock_key = format!(
            "{}|{}",
            input.username.to_lowercase(),
            ip.unwrap_or("")
        );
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

        let dummy = hash_password(&generate_secret()).unwrap_or_default();
        let (user_id, hash) = match &row {
            Some(r) => (
                Some(r.get::<Uuid, _>("id")),
                r.get::<Option<String>, _>("password_hash")
                    .unwrap_or_else(|| dummy.clone()),
            ),
            None => (None, dummy),
        };
        let valid = verify_password(&input.password, &hash);
        let has_hash = row
            .as_ref()
            .and_then(|r| r.get::<Option<String>, _>("password_hash"))
            .is_some();
        if user_id.is_none() || !valid || !has_hash {
            if self.config.login_lock {
                let _ = rate_limits::hit(&self.db, "login", &lock_key, &LOGIN_RULE).await?;
            }
            return Err(ForgaError::new(
                StatusCode::UNAUTHORIZED,
                "auth.invalidCredentials",
            ));
        }
        if self.config.login_lock {
            rate_limits::reset(&self.db, "login", &lock_key).await?;
        }
        let user_id = user_id.unwrap();
        let remember = input.remember && self.security_allow_remember().await?;
        let token = self.open_session(user_id, remember, None).await?;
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
    ) -> ApiResult<String> {
        let token = generate_secret();
        let now = Utc::now();
        let expires = now + Duration::days(SESSION_DURATION_DAYS);
        sqlx::query(
            r#"insert into core.session
               (id, ref, user_id, created_at, expires_at, last_activity_at, persistent, elevated_until)
               values ($1, $2, $3, $4, $5, $4, $6, $7)"#,
        )
        .bind(hash_secret(&token))
        .bind(Uuid::now_v7())
        .bind(user_id)
        .bind(now)
        .bind(expires)
        .bind(persistent)
        .bind(elevated_until)
        .execute(&self.db.pool)
        .await?;
        sqlx::query(r#"update core."user" set last_login = $1 where id = $2"#)
            .bind(now)
            .bind(user_id)
            .execute(&self.db.pool)
            .await?;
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
        let now = Utc::now();
        let row = sqlx::query(
            r#"select s.elevated_until, s.persistent, s.expires_at,
                      u.id, u.username, u.display_name, u.person_id, u.language, u.email,
                      u.receive_digest, u.hidden_tasks, u.password_hash, u.oidc_subject, u.active
               from core.session s
               join core."user" u on u.id = s.user_id
               where s.id = $1"#,
        )
        .bind(hash_secret(token))
        .fetch_optional(&self.db.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let expires_at: chrono::DateTime<Utc> = row.get("expires_at");
        let active: bool = row.get("active");
        if expires_at < now || !active {
            let _ = self.logout(token).await;
            return Ok(None);
        }
        let user_id: Uuid = row.get("id");
        let permissions = self.load_permissions(user_id).await?;
        let elevated_until: Option<chrono::DateTime<Utc>> = row.get("elevated_until");
        let elevated_until = elevated_until.filter(|t| *t > now);
        let mfa_enrolled: bool = sqlx::query_scalar(
            r#"select exists(select 1 from core.user_mfa where user_id = $1 and confirmed_at is not null)"#,
        )
        .bind(user_id)
        .fetch_one(&self.db.pool)
        .await?;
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
            session_persistent: row.get("persistent"),
            mfa_enrolled,
            password_hash_present: row
                .get::<Option<String>, _>("password_hash")
                .map(|h| !h.is_empty())
                .unwrap_or(false),
            oidc_subject: row.get("oidc_subject"),
        }))
    }

    async fn load_permissions(&self, user_id: Uuid) -> ApiResult<HashMap<String, Value>> {
        let rows = sqlx::query(
            r#"select r.permissions, r.permissions_all_departments, a.department_id
               from core.role_assignment a
               join core.role r on r.id = a.role_id
               where a.user_id = $1"#,
        )
        .bind(user_id)
        .fetch_all(&self.db.pool)
        .await?;
        let catalog = known_permission_ids();
        let mut map = HashMap::new();
        for row in rows {
            let perms: Value = row.get("permissions");
            let all_depts: Value = row.get("permissions_all_departments");
            let dept: Option<String> = row.get("department_id");
            if let Some(arr) = perms.as_array() {
                for p in arr {
                    let Some(pattern) = p.as_str() else { continue };
                    let expanded = expand_permission_pattern(pattern, &catalog);
                    for id in expanded {
                        let grant = if dept.is_none()
                            || all_depts
                                .as_array()
                                .map(|a| a.iter().any(|x| x.as_str() == Some(id.as_str())))
                                .unwrap_or(false)
                        {
                            json!("brigade")
                        } else {
                            json!([dept.clone().unwrap()])
                        };
                        map.insert(id, grant);
                    }
                }
            }
        }
        Ok(map)
    }

    pub async fn session_response(&self, user: &AuthedUser) -> ApiResult<SessionResponse> {
        let mfa_enabled = self.mfa_enabled().await?;
        let step_up: Vec<String> = if mfa_enabled {
            user.permissions
                .keys()
                .filter(|p| {
                    p.starts_with("core.")
                        || *p == "masterdata.persons.sensitive"
                        || *p == "respiratory-protection.examinations"
                        || *p == "privacy.manage"
                        || *p == "backup.manage"
                })
                .cloned()
                .collect()
        } else {
            vec![]
        };
        let recovery_left: Option<i64> = if user.mfa_enrolled {
            let codes: Option<Value> = sqlx::query_scalar(
                r#"select recovery_codes from core.user_mfa where user_id = $1 and confirmed_at is not null"#,
            )
            .bind(user.id)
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
        Ok(SessionResponse {
            user: SessionUser {
                id: user.id.to_string(),
                username: user.username.clone(),
                display_name: user.display_name.clone(),
                person_id: user.person_id.clone(),
                language: user.language.clone(),
                email: user.email.clone(),
                pending_email: None,
                receive_digest: user.receive_digest,
                hidden_tasks: user.hidden_tasks.clone(),
            },
            permissions: json!(user.permissions),
            impersonator: None,
            step_up_permissions: step_up,
            elevated_until: user.elevated_until.map(|t| t.to_rfc3339()),
            mfa: MfaStatus {
                enrolled: user.mfa_enrolled,
                available: self.config.secret_key.is_some(),
                password_required: user.password_hash_present,
                recovery_codes_left: recovery_left,
                via_provider: false,
                enabled: mfa_enabled,
            },
            current: SessionCurrent {
                persistent: user.session_persistent,
                idle_minutes: None,
            },
        })
    }

    pub async fn step_up(
        &self,
        token: &str,
        user: &AuthedUser,
        input: StepUpRequest,
    ) -> ApiResult<ElevatedResponse> {
        let row = sqlx::query(
            r#"select secret, last_step, locked_until, recovery_codes, failures, failure_window_start
               from core.user_mfa
               where user_id = $1 and confirmed_at is not null"#,
        )
        .bind(user.id)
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

        let ok = if let Some(recovery) = input.recovery_code.as_deref().filter(|s| !s.is_empty()) {
            self.consume_recovery_code(user.id, recovery, row.get("recovery_codes"))
                .await?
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
                .bind(user.id)
                .execute(&self.db.pool)
                .await?;
                true
            } else {
                false
            }
        };

        if !ok {
            self.record_step_up_failure(user.id).await?;
            return Err(ForgaError::new(StatusCode::BAD_REQUEST, "auth.invalidCode"));
        }

        let elevated = Utc::now() + Duration::minutes(STEP_UP_MINUTES);
        sqlx::query(r#"update core.session set elevated_until = $1 where id = $2"#)
            .bind(elevated)
            .bind(hash_secret(token))
            .execute(&self.db.pool)
            .await?;
        Ok(ElevatedResponse {
            elevated_until: elevated.to_rfc3339(),
        })
    }

    async fn consume_recovery_code(
        &self,
        user_id: Uuid,
        recovery: &str,
        codes: Value,
    ) -> ApiResult<bool> {
        let normalized = recovery.to_uppercase().replace([' ', '-'], "");
        let want = hash_secret(&normalized);
        let Some(arr) = codes.as_array() else {
            return Ok(false);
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
            return Ok(false);
        }
        sqlx::query(
            r#"update core.user_mfa set recovery_codes = $1::jsonb, failures = 0,
               failure_window_start = null, locked_until = null where user_id = $2"#,
        )
        .bind(Value::Array(next))
        .bind(user_id)
        .execute(&self.db.pool)
        .await?;
        Ok(true)
    }

    async fn record_step_up_failure(&self, user_id: Uuid) -> ApiResult<()> {
        // Nest: 5 failures in 15 min → lock 15 min.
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
            sqlx::query(r#"update core.user_mfa set locked_until = $1 where user_id = $2"#)
                .bind(until)
                .bind(user_id)
                .execute(&self.db.pool)
                .await?;
        }
        Ok(())
    }

    pub async fn end_step_up(&self, token: &str) -> ApiResult<()> {
        sqlx::query(r#"update core.session set elevated_until = null where id = $1"#)
            .bind(hash_secret(token))
            .execute(&self.db.pool)
            .await?;
        Ok(())
    }
}

fn expand_permission_pattern(pattern: &str, catalog: &[String]) -> Vec<String> {
    if pattern == "*" {
        return catalog.to_vec();
    }
    if let Some(prefix) = pattern.strip_suffix(".*") {
        return catalog
            .iter()
            .filter(|id| id.starts_with(&format!("{prefix}.")))
            .cloned()
            .collect();
    }
    vec![pattern.to_string()]
}

fn known_permission_ids() -> Vec<String> {
    const EMBEDDED: &str = include_str!("permissions.json");
    if let Ok(arr) = serde_json::from_str::<Vec<String>>(EMBEDDED) {
        if !arr.is_empty() {
            return arr;
        }
    }
    vec!["core.users.manage".into(), "core.settings.manage".into()]
}
