//! Core admin write surfaces (Nest users / roles / tokens / profile / password / permissions / MFA reset).
//!
//! Routes are merged next to [`crate::core_reads`]; CSRF + step-up via [`crate::guard`].

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use axum_extra::extract::CookieJar;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::auth::{AuthState, AuthedUser, RoleGrantInput, SESSION_COOKIE};
use crate::core_reads::user_dtos;
use crate::error::{ApiResult, ForgaError};
use crate::guard::{require_csrf, require_csrf_for, require_permission, require_user};
use crate::history::{self, HistoryActor, HistoryParent};
use crate::mail::{self, Mail};
use crate::password::{hash_password, hash_secret, verify_password};
use crate::password_policy::assert_password_allowed;
use crate::password_reset::{
    self, assert_email_free, invite, invite_existing, invalidate_links,
    request_email_change, same_email, users_with_email,
};
use crate::permissions_catalog::{self, token_forbidden};
use crate::role_templates::{self, role_names};
use crate::validate::{add_berlin_days_date, berlin_day_end, berlin_today, check_date, parse_uuid, text};

const USERS_MANAGE: &str = "core.users.manage";
const ROLES_MANAGE: &str = "core.roles.manage";
const TOKENS_MANAGE: &str = "core.tokens.manage";
const LINK_PERMISSION: &str = "masterdata.persons.sensitive";
const API_TOKEN_MAX_DAYS: i64 = 730;

/// Nest `CORE_HISTORIZED`: `User`, `Role`, `{ entity: RoleAssignment, parent: 'user' }`.
const USER: &str = "core.user";
const ROLE: &str = "core.role";
const ROLE_ASSIGNMENT: &str = "core.role_assignment";
/// Nest RoleAssignment relations `user` / `role` (columns `user_id` / `role_id`).
const ROLE_ASSIGNMENT_RENAMES: &[(&str, &str)] = &[("userId", "user"), ("roleId", "role")];
/// Nest hides `passwordHash`; create payloads omit defaults Nest left undefined.
const USER_HIDDEN: &[&str] = &["passwordHash"];
const USER_CREATE_SKIP: &[&str] = &["passwordHash", "technical", "hiddenTasks", "lastLogin", "oidcSubject"];
const USER_INVITE_CREATE_SKIP: &[&str] = &[
    "passwordHash",
    "technical",
    "hiddenTasks",
    "lastLogin",
    "oidcSubject",
    "receiveDigest",
    "active",
    "lockedAt",
];
const ROLE_CREATE_SKIP: &[&str] = &["templateKey"];

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        // users
        .route("/api/core/users", post(create_user))
        .route("/api/core/users/{id}", put(update_user))
        .route("/api/core/users/invitations", post(invite_user))
        .route("/api/core/users/invitations/bulk", post(invite_bulk))
        .route("/api/core/users/{id}/invitation", post(resend_invitation))
        .route("/api/core/users/{id}/mfa", delete(reset_mfa))
        // roles / permissions / templates
        .route("/api/core/permissions", get(list_permissions))
        .route(
            "/api/core/roles/templates",
            get(list_role_templates).post(create_template_roles),
        )
        .route("/api/core/roles", post(create_role))
        .route("/api/core/roles/{id}", put(update_role).delete(delete_role))
        .route("/api/core/roles/{id}/apply-template", post(apply_template))
        // tokens
        .route("/api/core/tokens", get(list_tokens).post(create_token))
        .route("/api/core/tokens/{id}", delete(revoke_token))
        // profile / password
        .route("/api/core/profile", put(update_profile))
        .route("/api/core/password", put(change_password))
        .route(
            "/api/core/password-reset",
            post(password_reset_request),
        )
        .route(
            "/api/core/password-reset/confirm",
            post(password_reset_confirm),
        )
        .route("/api/core/email-confirmation", post(email_confirmation))
        .with_state(auth)
}

fn denied(permissions: &[&str]) -> ForgaError {
    let mut error = ForgaError::new(StatusCode::FORBIDDEN, "auth.forbidden");
    error.body.permissions = Some(permissions.iter().map(|p| p.to_string()).collect());
    error
}

async fn require_any(auth: &AuthState, user: &AuthedUser, permissions: &[&str]) -> ApiResult<()> {
    if permissions.iter().any(|p| AuthState::can(user, p)) {
        return Ok(());
    }
    for permission in permissions {
        if auth.step_up_blocks(user, permission).await? {
            return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.stepUpRequired").with_enrolled(user.mfa_enrolled));
        }
    }
    Err(denied(permissions))
}

fn parse_language(value: &Value) -> String {
    match value.as_str() {
        Some("en") => "en".into(),
        _ => "de".into(),
    }
}

fn is_email(value: &str) -> bool {
    let value = value.trim();
    let Some((local, domain)) = value.split_once('@') else {
        return false;
    };
    !local.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
}

#[derive(Debug, Clone)]
struct Assignment {
    role_id: Uuid,
    department_id: Option<String>,
}

fn parse_assignments(value: &Value) -> ApiResult<Vec<Assignment>> {
    let Some(arr) = value.as_array() else {
        return Ok(vec![]);
    };
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let role_id = item
            .get("roleId")
            .and_then(Value::as_str)
            .ok_or_else(|| crate::validate::invalid(&format!("roles/{i}/roleId"), "required"))?;
        let role_id = parse_uuid(&format!("roles/{i}/roleId"), role_id)?;
        let department_id = item
            .get("departmentId")
            .and_then(|v| if v.is_null() { None } else { v.as_str().map(str::to_string) });
        out.push(Assignment {
            role_id,
            department_id,
        });
    }
    Ok(out)
}

async fn load_role_grants(pool: &sqlx::PgPool, assignments: &[Assignment]) -> ApiResult<Vec<RoleGrantInput>> {
    let mut out = Vec::with_capacity(assignments.len());
    for a in assignments {
        let row = sqlx::query(
            r#"select permissions, permissions_all_departments from core.role where id = $1"#,
        )
        .bind(a.role_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| ForgaError::bad_request("users.unknownRole").with_params(json!({ "roleId": a.role_id.to_string() })))?;
        let permissions: Value = row.get("permissions");
        let all_depts: Value = row.get("permissions_all_departments");
        out.push(RoleGrantInput {
            permissions: permissions
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            permissions_all_departments: all_depts
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            department_id: a.department_id.clone(),
        });
    }
    Ok(out)
}

async fn assert_not_wider(auth: &AuthState, actor: &AuthedUser, assignments: &[Assignment]) -> ApiResult<()> {
    if assignments.is_empty() {
        return Ok(());
    }
    let grants = load_role_grants(&auth.db.pool, assignments).await?;
    let wider = auth.wider_than_actor(actor, &grants).await?;
    if !wider.is_empty() {
        let mut err = ForgaError::new(StatusCode::FORBIDDEN, "users.roleWider");
        err.body.permissions = Some(wider);
        return Err(err);
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct PersonSummary {
    id: String,
    first_name: String,
    last_name: String,
    email: String,
    department_ids: Vec<String>,
}

async fn masterdata_available(pool: &sqlx::PgPool) -> bool {
    sqlx::query_scalar::<_, bool>(
        r#"select exists (
             select 1 from information_schema.tables
             where table_schema = 'masterdata' and table_name = 'person'
           )"#,
    )
    .fetch_one(pool)
    .await
    .unwrap_or(false)
}

async fn load_persons(pool: &sqlx::PgPool, ids: &[String]) -> ApiResult<Option<Vec<PersonSummary>>> {
    if !masterdata_available(pool).await {
        return Ok(None);
    }
    if ids.is_empty() {
        return Ok(Some(vec![]));
    }
    let rows = sqlx::query(
        r#"select p.id::text as id, p.first_name, p.last_name, coalesce(p.email, '') as email
           from masterdata.person p
           where p.id::text = any($1)"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::new();
    for row in rows {
        let id: String = row.get("id");
        let department_ids: Vec<String> = sqlx::query_scalar(
            r#"select distinct department_id::text from masterdata.membership where person_id::text = $1"#,
        )
        .bind(&id)
        .fetch_all(pool)
        .await?;
        out.push(PersonSummary {
            id,
            first_name: row.get("first_name"),
            last_name: row.get("last_name"),
            email: row.get("email"),
            department_ids,
        });
    }
    Ok(Some(out))
}

async fn unknown_departments(pool: &sqlx::PgPool, ids: &[String]) -> ApiResult<Vec<String>> {
    if ids.is_empty() || !masterdata_available(pool).await {
        return Ok(vec![]);
    }
    let known: HashSet<String> = sqlx::query_scalar(
        r#"select id::text from masterdata.department where id::text = any($1)"#,
    )
    .bind(ids)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    Ok(ids.iter().filter(|id| !known.contains(*id)).cloned().collect())
}

async fn may_link(auth: &AuthState, actor: &AuthedUser, person: &PersonSummary) -> ApiResult<bool> {
    auth.holds(actor, LINK_PERMISSION, &person.department_ids).await
}

async fn assert_may_link(
    auth: &AuthState,
    actor: &AuthedUser,
    user_id: Option<Uuid>,
    previous_person: Option<&str>,
    person_id: Option<&str>,
) -> ApiResult<()> {
    if previous_person == person_id {
        return Ok(());
    }
    if user_id == Some(actor.id) {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "users.cannotRelinkSelf"));
    }
    let Some(person_id) = person_id else {
        return Ok(());
    };
    let persons = load_persons(&auth.db.pool, &[person_id.to_string()]).await?;
    let Some(persons) = persons else {
        return Ok(());
    };
    let Some(person) = persons.into_iter().next() else {
        return Err(ForgaError::bad_request("users.unknownPerson"));
    };
    if !may_link(auth, actor, &person).await? {
        let mut err = ForgaError::new(StatusCode::FORBIDDEN, "users.personForbidden");
        err.body.permissions = Some(vec![LINK_PERMISSION.into()]);
        return Err(err);
    }
    Ok(())
}

async fn validate_references(
    pool: &sqlx::PgPool,
    assignments: &[Assignment],
    person_id: Option<&str>,
    user_id: Option<Uuid>,
) -> ApiResult<()> {
    let departments: Vec<String> = assignments
        .iter()
        .filter_map(|a| a.department_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let unknown = unknown_departments(pool, &departments).await?;
    if !unknown.is_empty() {
        return Err(ForgaError::bad_request("users.unknownDepartment").with_params(json!({ "departments": unknown })));
    }
    let Some(person_id) = person_id else {
        return Ok(());
    };
    if let Some(persons) = load_persons(pool, &[person_id.to_string()]).await? {
        if persons.is_empty() {
            return Err(ForgaError::bad_request("users.unknownPerson"));
        }
    }
    let taken: Option<Uuid> = sqlx::query_scalar(
        r#"select id from core."user" where person_id = $1 and ($2::uuid is null or id <> $2) limit 1"#,
    )
    .bind(person_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    if taken.is_some() {
        return Err(ForgaError::conflict("users.personTaken"));
    }
    Ok(())
}

async fn assign_roles(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    actor: &HistoryActor,
    user_id: Uuid,
    assignments: &[Assignment],
) -> ApiResult<()> {
    // Nest `user.roles.removeAll()` + `assignRoles`: each prior assignment is deleted (orphanRemoval), then new ones created.
    let previous: Vec<Uuid> = sqlx::query_scalar(r#"select id from core.role_assignment where user_id = $1"#)
        .bind(user_id)
        .fetch_all(&mut **tx)
        .await?;
    let parent = HistoryParent::new(USER, user_id);
    for assignment_id in previous {
        history::record_deleted(&mut **tx, actor, ROLE_ASSIGNMENT, assignment_id, Some(parent.clone())).await?;
    }
    sqlx::query(r#"delete from core.role_assignment where user_id = $1"#)
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    for a in assignments {
        let exists: bool = sqlx::query_scalar(r#"select exists(select 1 from core.role where id = $1)"#)
            .bind(a.role_id)
            .fetch_one(&mut **tx)
            .await?;
        if !exists {
            return Err(ForgaError::bad_request("users.unknownRole").with_params(json!({ "roleId": a.role_id.to_string() })));
        }
        let assignment_id = Uuid::now_v7();
        sqlx::query(
            r#"insert into core.role_assignment (id, user_id, role_id, department_id)
               values ($1, $2, $3, $4)"#,
        )
        .bind(assignment_id)
        .bind(user_id)
        .bind(a.role_id)
        .bind(&a.department_id)
        .execute(&mut **tx)
        .await?;
        history::record_created(
            &mut **tx,
            actor,
            ROLE_ASSIGNMENT,
            assignment_id,
            Some(parent.clone()),
            ROLE_ASSIGNMENT_RENAMES,
        )
        .await?;
    }
    Ok(())
}

fn username_candidates(person: &PersonSummary) -> Vec<String> {
    let base = {
        let local = person.email.split('@').next().unwrap_or("");
        let raw = if local.is_empty() {
            format!("{}.{}", person.first_name, person.last_name)
        } else {
            local.to_string()
        };
        let mut s: String = raw
            .to_lowercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            .collect();
        while s.chars().count() < 3 {
            s.push('0');
        }
        s
    };
    let mut out = vec![base.clone()];
    for i in 2..=99 {
        out.push(format!("{base}{i}"));
    }
    out
}

async fn free_username(pool: &sqlx::PgPool, person: &PersonSummary) -> ApiResult<Option<String>> {
    let candidates = username_candidates(person);
    let taken: HashSet<String> = sqlx::query_scalar(r#"select username from core."user" where username = any($1)"#)
        .bind(&candidates)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
    Ok(candidates.into_iter().find(|c| !taken.contains(c)))
}

fn parse_user_input(body: &Value, creating: bool) -> ApiResult<(String, String, Option<String>, Option<String>, String, bool, bool, Vec<Assignment>, Option<String>)> {
    let username = text("username", body.get("username").and_then(Value::as_str).unwrap_or(""), 255)?;
    if username.chars().count() < 3 {
        return Err(crate::validate::invalid("username", "Too small"));
    }
    let display_name = text("displayName", body.get("displayName").and_then(Value::as_str).unwrap_or(""), 255)?;
    if display_name.is_empty() {
        return Err(crate::validate::invalid("displayName", "required"));
    }
    let email = match body.get("email") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) if is_email(s) => Some(s.trim().to_string()),
        _ => return Err(crate::validate::invalid("email", "Invalid email")),
    };
    let person_id = match body.get("personId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => return Err(crate::validate::invalid("personId", "Invalid")),
    };
    let language = parse_language(body.get("language").unwrap_or(&json!("de")));
    let receive_digest = body.get("receiveDigest").and_then(Value::as_bool).unwrap_or(true);
    let active = body.get("active").and_then(Value::as_bool).unwrap_or(true);
    let roles = parse_assignments(body.get("roles").unwrap_or(&json!([])))?;
    let password = body.get("password").and_then(Value::as_str).map(str::to_string);
    if creating && password.as_ref().map_or(true, |p| p.is_empty()) {
        return Err(ForgaError::bad_request("users.passwordRequired"));
    }
    if let Some(ref p) = password {
        if p.chars().count() < 10 || p.chars().count() > 200 {
            return Err(crate::validate::invalid("password", "Invalid password length"));
        }
    }
    Ok((username, display_name, email, person_id, language, receive_digest, active, roles, password))
}

/// An account from the directory needs a usable directory and no administrator rights (those accounts stay local).
async fn assert_directory_account_possible(auth: &AuthState, _actor: &AuthedUser, roles: &[Assignment]) -> ApiResult<()> {
    if !auth.directory_settings().await?.usable() {
        return Err(ForgaError::bad_request("users.directoryUnavailable"));
    }
    let grants = load_role_grants(&auth.db.pool, roles).await?;
    let subs = crate::auth::sub_department_map(&auth.db.pool).await?;
    if crate::oidc::is_administrator_account(&crate::auth::grants_from_assignments(&grants, &subs)) {
        return Err(ForgaError::bad_request("users.directoryNotForAdministrators"));
    }
    Ok(())
}

async fn create_user(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    require_permission(&auth, &actor, USERS_MANAGE).await?;
    // An account from the directory (Active Directory, Rust only) has no local password: the directory verifies it.
    let from_directory = body.get("directory").and_then(Value::as_bool).unwrap_or(false);
    let (username, display_name, email, person_id, language, receive_digest, active, roles, password) =
        parse_user_input(&body, !from_directory)?;
    if from_directory {
        if password.is_some() {
            return Err(ForgaError::bad_request("users.directoryNoPassword"));
        }
        assert_directory_account_possible(&auth, &actor, &roles).await?;
    } else {
        assert_password_allowed(
            password.as_deref().unwrap_or(""),
            &[
                username.as_str(),
                display_name.as_str(),
                email.as_deref().unwrap_or(""),
            ],
        )?;
    }
    assert_not_wider(&auth, &actor, &roles).await?;
    validate_references(&auth.db.pool, &roles, person_id.as_deref(), None).await?;
    assert_may_link(&auth, &actor, None, None, person_id.as_deref()).await?;
    let taken: bool = sqlx::query_scalar(r#"select exists(select 1 from core."user" where username = $1)"#)
        .bind(&username)
        .fetch_one(&auth.db.pool)
        .await?;
    if taken {
        return Err(ForgaError::conflict("users.usernameTaken"));
    }
    if active {
        if let Some(ref e) = email {
            assert_email_free(&auth.db.pool, e, None, "users.emailTaken").await?;
        }
    }
    let id = Uuid::now_v7();
    let hash = match &password {
        Some(password) => Some(hash_password(password)?),
        None => None,
    };
    let history_actor = HistoryActor::from(&actor);
    let mut tx = auth.db.pool.begin().await?;
    sqlx::query(
        r#"insert into core."user"
           (id, username, display_name, email, password_hash, person_id, language, receive_digest,
            active, locked_at, technical, version)
           values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,false,1)"#,
    )
    .bind(id)
    .bind(&username)
    .bind(&display_name)
    .bind(&email)
    .bind(&hash)
    .bind(&person_id)
    .bind(&language)
    .bind(receive_digest)
    .bind(active)
    .bind(if active { None } else { Some(Utc::now()) })
    .execute(&mut *tx)
    .await?;
    history::record_created_skipping(&mut *tx, &history_actor, USER, id, None, &[], USER_CREATE_SKIP).await?;
    assign_roles(&mut tx, &history_actor, id, &roles).await?;
    let list_changed = if from_directory { crate::directory_accounts::set_bound(&mut tx, &history_actor, id, true).await? } else { false };
    tx.commit().await?;
    if list_changed {
        crate::settings_change::notify(&auth.db.pool, "directory").await;
    }
    let roles_json: Vec<Value> = roles
        .iter()
        .map(|a| json!({ "roleId": a.role_id.to_string(), "departmentId": a.department_id }))
        .collect();
    auth.audit(
        "users.created",
        json!({ "userId": id.to_string(), "roles": roles_json, "directory": from_directory }),
        Some(actor.id),
        actor.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    if person_id.is_some() {
        auth.audit(
            "users.person-linked",
            json!({ "userId": id.to_string(), "previousPersonId": Value::Null, "personId": person_id }),
            Some(actor.id),
            actor.impersonator.as_ref().map(|i| i.id),
        )
        .await?;
    }
    let dto = user_dtos(&auth, Some(id)).await?.into_iter().next().ok_or_else(ForgaError::not_found)?;
    Ok((StatusCode::CREATED, Json(dto)))
}

use chrono::Utc;

async fn update_user(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    require_permission(&auth, &actor, USERS_MANAGE).await?;
    let id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let (username, display_name, email, person_id, language, receive_digest, active, roles, password) =
        parse_user_input(&body, false)?;
    if let Some(ref p) = password {
        assert_password_allowed(
            p,
            &[
                username.as_str(),
                display_name.as_str(),
                email.as_deref().unwrap_or(""),
            ],
        )?;
    }
    // Switch between local and directory (Active Directory, Rust only): only when the body says so.
    let directory_switch = body.get("directory").and_then(Value::as_bool);
    // An account that is on the list of the directory must not get administrative rights either (and a switch to
    // the directory needs the same).
    let directory_now = auth.directory_settings().await?;
    let on_list = directory_now.usable() && matches!(directory_now.mode, crate::directory::Mode::Listed) && directory_now.users.contains(&id);
    if directory_switch == Some(true) || (on_list && directory_switch != Some(false)) {
        assert_directory_account_possible(&auth, &actor, &roles).await?;
    }
    let existing = sqlx::query(
        r#"select id, username, email, person_id, active, technical, password_hash from core."user" where id = $1 and technical = false"#,
    )
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(ForgaError::not_found)?;
    if actor.id == id && !active {
        return Err(ForgaError::bad_request("users.cannotDeactivateSelf"));
    }
    // Back from the directory to a local account: without a password nobody could sign in any more.
    if directory_switch == Some(false) && password.is_none() && existing.get::<Option<String>, _>("password_hash").is_none() {
        return Err(ForgaError::bad_request("users.passwordRequired"));
    }
    auth.assert_may_manage(&actor, id).await?;
    assert_not_wider(&auth, &actor, &roles).await?;
    let previous_person: Option<String> = existing.get("person_id");
    validate_references(&auth.db.pool, &roles, person_id.as_deref(), Some(id)).await?;
    assert_may_link(
        &auth,
        &actor,
        Some(id),
        previous_person.as_deref(),
        person_id.as_deref(),
    )
    .await?;
    let old_username: String = existing.get("username");
    if username != old_username {
        let taken: bool = sqlx::query_scalar(r#"select exists(select 1 from core."user" where username = $1)"#)
            .bind(&username)
            .fetch_one(&auth.db.pool)
            .await?;
        if taken {
            return Err(ForgaError::conflict("users.usernameTaken"));
        }
    }
    let old_email: Option<String> = existing.get("email");
    let was_active: bool = existing.get("active");
    let email_changed = !same_email(email.as_deref(), old_email.as_deref());
    if active && (email_changed || !was_active) {
        if let Some(ref e) = email {
            assert_email_free(&auth.db.pool, e, Some(id), "users.emailTaken").await?;
        }
    }
    let locked_at = if was_active != active {
        if active {
            None
        } else {
            Some(Utc::now())
        }
    } else {
        // keep existing: read separately
        sqlx::query_scalar::<_, Option<chrono::DateTime<Utc>>>(r#"select locked_at from core."user" where id = $1"#)
            .bind(id)
            .fetch_one(&auth.db.pool)
            .await?
    };
    let history_actor = HistoryActor::from(&actor);
    let mut tx = auth.db.pool.begin().await?;
    let before = history::load_fields(&mut *tx, USER, id, &[], USER_HIDDEN)
        .await?
        .unwrap_or_default();
    if let Some(ref p) = password {
        let hash = hash_password(p)?;
        sqlx::query(
            r#"update core."user" set
                 username=$2, display_name=$3, email=$4, person_id=$5, language=$6, receive_digest=$7,
                 active=$8, locked_at=$9, password_hash=$10, version = version + 1
               where id = $1"#,
        )
        .bind(id)
        .bind(&username)
        .bind(&display_name)
        .bind(&email)
        .bind(&person_id)
        .bind(&language)
        .bind(receive_digest)
        .bind(active)
        .bind(locked_at)
        .bind(&hash)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            r#"update core."user" set
                 username=$2, display_name=$3, email=$4, person_id=$5, language=$6, receive_digest=$7,
                 active=$8, locked_at=$9, version = version + 1
               where id = $1"#,
        )
        .bind(id)
        .bind(&username)
        .bind(&display_name)
        .bind(&email)
        .bind(&person_id)
        .bind(&language)
        .bind(receive_digest)
        .bind(active)
        .bind(locked_at)
        .execute(&mut *tx)
        .await?;
    }
    history::record_updated_skipping(&mut *tx, &history_actor, USER, id, None, &before, &[], USER_HIDDEN)
        .await?;
    if password.is_some() || !active {
        sqlx::query(r#"delete from core.session where user_id = $1"#)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // A password reset by an administrator or a lock ends the personal access tokens of the user.
        sqlx::query(
            r#"update core.api_token set revoked_at = coalesce(revoked_at, now())
               where user_id = $1 and kind = 'personal'"#,
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    assign_roles(&mut tx, &history_actor, id, &roles).await?;
    let list_changed = match directory_switch {
        Some(bound) => crate::directory_accounts::set_bound(&mut tx, &history_actor, id, bound).await?,
        None => false,
    };
    if directory_switch == Some(true) {
        // No old local password that would work again after a later switch back; open links to set one are void.
        sqlx::query(r#"update core."user" set password_hash = null where id = $1"#).bind(id).execute(&mut *tx).await?;
        invalidate_links(&mut tx, id).await?;
        crate::personal_tokens::revoke_all_in(&mut tx, id).await?;
    }
    if email_changed || password.is_some() || !active {
        invalidate_links(&mut tx, id).await?;
        // Address, password and lock are credentials of the account: personal access tokens end with a change.
        crate::personal_tokens::revoke_all_in(&mut tx, id).await?;
    }
    let remaining: i64 = sqlx::query_scalar(
        r#"select count(*)::bigint from core.role_assignment a
           join core.role r on r.id = a.role_id
           join core."user" u on u.id = a.user_id
           where a.department_id is null
             and u.active = true and u.technical = false
             and r.permissions @> '["*"]'::jsonb"#,
    )
    .fetch_one(&mut *tx)
    .await?;
    if remaining == 0 {
        return Err(ForgaError::bad_request("users.lastAdministrator"));
    }
    tx.commit().await?;
    if list_changed {
        crate::settings_change::notify(&auth.db.pool, "directory").await;
    }
    let roles_json: Vec<Value> = roles
        .iter()
        .map(|a| json!({ "roleId": a.role_id.to_string(), "departmentId": a.department_id }))
        .collect();
    auth.audit(
        "users.updated",
        json!({ "userId": id.to_string(), "roles": roles_json, "passwordReset": password.is_some() }),
        Some(actor.id),
        actor.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    if previous_person.as_deref() != person_id.as_deref() {
        auth.audit(
            "users.person-linked",
            json!({ "userId": id.to_string(), "previousPersonId": previous_person, "personId": person_id }),
            Some(actor.id),
            actor.impersonator.as_ref().map(|i| i.id),
        )
        .await?;
    }
    Ok(Json(user_dtos(&auth, Some(id)).await?.into_iter().next().ok_or_else(ForgaError::not_found)?))
}

async fn create_invited_user(
    auth: &AuthState,
    history_actor: &HistoryActor,
    person: &PersonSummary,
    username: &str,
    language: &str,
    roles: &[Assignment],
) -> ApiResult<Uuid> {
    let id = Uuid::now_v7();
    let display_name = format!("{} {}", person.first_name, person.last_name).trim().to_string();
    let mut tx = auth.db.pool.begin().await?;
    sqlx::query(
        r#"insert into core."user"
           (id, username, display_name, email, person_id, language, receive_digest, active, technical, version)
           values ($1,$2,$3,$4,$5,$6,true,true,false,1)"#,
    )
    .bind(id)
    .bind(username)
    .bind(&display_name)
    .bind(&person.email)
    .bind(&person.id)
    .bind(language)
    .execute(&mut *tx)
    .await?;
    history::record_created_skipping(
        &mut *tx,
        history_actor,
        USER,
        id,
        None,
        &[],
        USER_INVITE_CREATE_SKIP,
    )
    .await?;
    assign_roles(&mut tx, history_actor, id, roles).await?;
    invite(
        &mut tx,
        &auth.db.pool,
        &auth.config,
        id,
        username,
        &display_name,
        &person.email,
        language,
    )
    .await?;
    tx.commit().await?;
    Ok(id)
}

async fn invite_user(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    require_permission(&auth, &actor, USERS_MANAGE).await?;
    password_reset::assert_configured(&auth.db.pool, &auth.config).await?;
    let person_id = body
        .get("personId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| crate::validate::invalid("personId", "required"))?;
    let language = parse_language(body.get("language").unwrap_or(&json!("de")));
    let roles = parse_assignments(body.get("roles").unwrap_or(&json!([])))?;
    let username_opt = body.get("username").and_then(Value::as_str).map(|s| s.trim().to_string());
    assert_not_wider(&auth, &actor, &roles).await?;
    validate_references(&auth.db.pool, &roles, Some(person_id), None).await?;
    let persons = load_persons(&auth.db.pool, &[person_id.to_string()])
        .await?
        .ok_or_else(|| ForgaError::bad_request("users.unknownPerson"))?;
    let person = persons
        .into_iter()
        .next()
        .ok_or_else(|| ForgaError::bad_request("users.unknownPerson"))?;
    assert_may_link(&auth, &actor, None, None, Some(&person.id)).await?;
    if person.email.is_empty() {
        return Err(ForgaError::bad_request("users.personWithoutEmail"));
    }
    assert_email_free(&auth.db.pool, &person.email, None, "users.emailTaken").await?;
    let username = match username_opt {
        Some(u) if u.chars().count() >= 3 => u,
        Some(_) => return Err(crate::validate::invalid("username", "Too small")),
        None => free_username(&auth.db.pool, &person)
            .await?
            .ok_or_else(|| ForgaError::conflict("users.usernameTaken"))?,
    };
    let taken: bool = sqlx::query_scalar(r#"select exists(select 1 from core."user" where username = $1)"#)
        .bind(&username)
        .fetch_one(&auth.db.pool)
        .await?;
    if taken {
        return Err(ForgaError::conflict("users.usernameTaken"));
    }
    let id = create_invited_user(&auth, &HistoryActor::from(&actor), &person, &username, &language, &roles).await?;
    let roles_json: Vec<Value> = roles
        .iter()
        .map(|a| json!({ "roleId": a.role_id.to_string(), "departmentId": a.department_id }))
        .collect();
    auth.audit(
        "users.invited",
        json!({ "userId": id.to_string(), "personId": person.id, "roles": roles_json }),
        Some(actor.id),
        actor.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    auth.audit(
        "users.person-linked",
        json!({ "userId": id.to_string(), "previousPersonId": Value::Null, "personId": person.id }),
        Some(actor.id),
        actor.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(user_dtos(&auth, Some(id)).await?.into_iter().next().ok_or_else(ForgaError::not_found)?),
    ))
}

const SERVER_FAILURES: &[&str] = &[
    "mail.notConfigured",
    "mail.connectionFailed",
    "mail.authFailed",
    "mail.tlsFailed",
];

async fn invite_bulk(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    require_permission(&auth, &actor, USERS_MANAGE).await?;
    password_reset::assert_configured(&auth.db.pool, &auth.config).await?;
    let person_ids: Vec<String> = body
        .get("personIds")
        .and_then(Value::as_array)
        .ok_or_else(|| crate::validate::invalid("personIds", "required"))?
        .iter()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if person_ids.is_empty() || person_ids.len() > 500 {
        return Err(crate::validate::invalid("personIds", "Invalid length"));
    }
    let language = parse_language(body.get("language").unwrap_or(&json!("de")));
    let roles = parse_assignments(body.get("roles").unwrap_or(&json!([])))?;
    assert_not_wider(&auth, &actor, &roles).await?;
    validate_references(&auth.db.pool, &roles, None, None).await?;
    let persons_list = load_persons(&auth.db.pool, &person_ids).await?.unwrap_or_default();
    let persons: HashMap<String, PersonSummary> = persons_list.into_iter().map(|p| (p.id.clone(), p)).collect();
    let linked: HashSet<String> = sqlx::query_scalar::<_, Option<String>>(
        r#"select person_id from core."user" where person_id = any($1)"#,
    )
    .bind(&person_ids)
    .fetch_all(&auth.db.pool)
    .await?
    .into_iter()
    .flatten()
    .collect();
    let mut invited = Vec::new();
    let mut skipped = Vec::new();
    let mut server_failure: Option<String> = None;
    // In the order of the request, each person once (Nest iterates a `Set` in insertion order).
    let mut seen_ids = HashSet::new();
    let ordered_ids: Vec<String> = person_ids.iter().filter(|p| seen_ids.insert((*p).clone())).cloned().collect();
    for person_id in ordered_ids {
        let Some(person) = persons.get(&person_id) else {
            skipped.push(json!({ "personId": person_id, "reason": "unknownPerson" }));
            continue;
        };
        if linked.contains(&person_id) {
            skipped.push(json!({ "personId": person_id, "reason": "hasUser" }));
            continue;
        }
        if !may_link(&auth, &actor, person).await? {
            skipped.push(json!({ "personId": person_id, "reason": "forbidden" }));
            continue;
        }
        if person.email.is_empty() {
            skipped.push(json!({ "personId": person_id, "reason": "noEmail" }));
            continue;
        }
        if !users_with_email(&auth.db.pool, &person.email, None).await?.is_empty() {
            skipped.push(json!({ "personId": person_id, "reason": "emailTaken" }));
            continue;
        }
        if let Some(code) = &server_failure {
            skipped.push(json!({ "personId": person_id, "reason": "mailFailed", "code": code }));
            continue;
        }
        let Some(username) = free_username(&auth.db.pool, person).await? else {
            skipped.push(json!({ "personId": person_id, "reason": "usernameTaken" }));
            continue;
        };
        match create_invited_user(&auth, &HistoryActor::from(&actor), person, &username, &language, &roles).await {
            Ok(id) => {
                let roles_json: Vec<Value> = roles
                    .iter()
                    .map(|a| json!({ "roleId": a.role_id.to_string(), "departmentId": a.department_id }))
                    .collect();
                auth.audit(
                    "users.invited",
                    json!({ "userId": id.to_string(), "personId": person_id, "roles": roles_json }),
                    Some(actor.id),
                    actor.impersonator.as_ref().map(|i| i.id),
                )
                .await?;
                auth.audit(
                    "users.person-linked",
                    json!({ "userId": id.to_string(), "previousPersonId": Value::Null, "personId": person_id }),
                    Some(actor.id),
                    actor.impersonator.as_ref().map(|i| i.id),
                )
                .await?;
                invited.push(id.to_string());
            }
            Err(error) if error.body.code.starts_with("mail.") => {
                let code = error.body.code.clone();
                skipped.push(json!({ "personId": person_id, "reason": "mailFailed", "code": code }));
                if SERVER_FAILURES.contains(&code.as_str()) {
                    server_failure = Some(code);
                }
            }
            Err(error) => return Err(error),
        }
    }
    if !skipped.is_empty() {
        auth.audit(
            "users.invitations-skipped",
            json!({ "skipped": skipped }),
            Some(actor.id),
            actor.impersonator.as_ref().map(|i| i.id),
        )
        .await?;
    }
    Ok(Json(json!({ "invited": invited, "skipped": skipped })))
}

async fn resend_invitation(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    require_permission(&auth, &actor, USERS_MANAGE).await?;
    let id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let row = sqlx::query(
        r#"select username, display_name, email, language, password_hash is not null as password_set
           from core."user" where id = $1 and technical = false"#,
    )
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(ForgaError::not_found)?;
    auth.assert_may_manage(&actor, id).await?;
    if row.get::<bool, _>("password_set") {
        return Err(ForgaError::bad_request("users.alreadyActivated"));
    }
    let email: Option<String> = row.get("email");
    let Some(email) = email.filter(|e| !e.is_empty()) else {
        return Err(ForgaError::bad_request("mail.noRecipient"));
    };
    password_reset::assert_configured(&auth.db.pool, &auth.config).await?;
    invite_existing(
        &auth.db.pool,
        &auth.config,
        id,
        &row.get::<String, _>("username"),
        &row.get::<String, _>("display_name"),
        &email,
        &row.get::<String, _>("language"),
    )
    .await?;
    auth.audit(
        "users.invited",
        json!({ "userId": id.to_string(), "resent": true }),
        Some(actor.id),
        actor.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok(Json(json!({ "ok": true })))
}

async fn reset_mfa(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<StatusCode> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    require_permission(&auth, &actor, USERS_MANAGE).await?;
    let id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let reason = text("reason", body.get("reason").and_then(Value::as_str).unwrap_or(""), 500)?;
    if reason.chars().count() < 3 {
        return Err(crate::validate::invalid("reason", "Too small"));
    }
    if actor.id == id || actor.impersonator.as_ref().map(|i| i.id) == Some(id) {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "users.mfaResetSelf"));
    }
    let row = sqlx::query(
        r#"select display_name, email, language from core."user" where id = $1 and technical = false"#,
    )
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(ForgaError::not_found)?;
    auth.assert_may_manage(&actor, id).await?;
    let removed = sqlx::query(r#"delete from core.user_mfa where user_id = $1"#)
        .bind(id)
        .execute(&auth.db.pool)
        .await?
        .rows_affected();
    if removed == 0 {
        return Err(ForgaError::bad_request("auth.mfaNotEnrolled"));
    }
    // A reset of the second factor (lost device) ends the personal access tokens as well.
    crate::personal_tokens::revoke_all(&auth.db.pool, id).await?;
    sqlx::query(r#"delete from core.session where user_id = $1"#)
        .bind(id)
        .execute(&auth.db.pool)
        .await?;
    auth.audit(
        "auth.mfa-reset",
        json!({ "userId": id.to_string(), "reason": reason }),
        Some(actor.id),
        actor.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    if let Some(email) = row.get::<Option<String>, _>("email").filter(|e| !e.is_empty()) {
        let german = row.get::<String, _>("language") != "en";
        let display_name: String = row.get("display_name");
        let text = if german {
            format!(
                "Hallo {display_name},\n\neine Administratorin oder ein Administrator hat den zweiten Faktor Ihres f.orga-Zugangs zurückgesetzt. Sie wurden überall abgemeldet.\nBeim nächsten Öffnen sensibler Daten richten Sie den Faktor neu ein.\n\nWenn Sie das nicht veranlasst haben, wenden Sie sich bitte an die Verwaltung Ihrer Feuerwehr."
            )
        } else {
            format!(
                "Hello {display_name},\n\nan administrator has reset the second factor of your f.orga account. You were logged out everywhere.\nSet up the factor again the next time you open sensitive data.\n\nIf you did not ask for this, please contact the administration of your fire brigade."
            )
        };
        let _ = mail::send_mail(
            &auth.db.pool,
            &auth.config,
            &Mail::text(
                &email,
                if german {
                    "f.orga: Zweiter Faktor zurückgesetzt"
                } else {
                    "f.orga: second factor reset"
                },
                text,
            ),
        )
        .await;
    }
    Ok(StatusCode::NO_CONTENT)
}

// ----- permissions / roles -----

async fn list_permissions(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_any(&auth, &user, &[ROLES_MANAGE, TOKENS_MANAGE]).await?;
    Ok(Json(permissions_catalog::as_json()))
}

async fn list_role_templates(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, ROLES_MANAGE).await?;
    Ok(Json(role_templates::as_json()))
}

async fn create_template_roles(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ROLES_MANAGE).await?;
    let (created, skipped) = role_templates::create_missing(&auth.db.pool, &HistoryActor::from(&user)).await?;
    auth.audit(
        "roles.templates-created",
        json!({ "created": created, "skipped": skipped }),
        Some(user.id),
        user.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok(Json(json!({ "created": created, "skipped": skipped })))
}

fn parse_role_input(body: &Value) -> ApiResult<(Value, Value, Vec<String>, Vec<String>)> {
    let name = match body.get("name") {
        Some(Value::String(s)) => json!({ "de": s.trim(), "en": s.trim() }),
        Some(obj @ Value::Object(_)) => obj.clone(),
        _ => return Err(crate::validate::invalid("name", "required")),
    };
    for lang in ["de", "en"] {
        let t = name.get(lang).and_then(Value::as_str).unwrap_or("").trim();
        if t.is_empty() || t.chars().count() > 100 {
            return Err(crate::validate::invalid(&format!("name/{lang}"), "Invalid"));
        }
    }
    let description = match body.get("description") {
        None => json!({ "de": "", "en": "" }),
        Some(Value::String(s)) => json!({ "de": s, "en": s }),
        Some(obj @ Value::Object(_)) => obj.clone(),
        _ => return Err(crate::validate::invalid("description", "Invalid")),
    };
    let permissions: Vec<String> = body
        .get("permissions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let all_depts: Vec<String> = body
        .get("permissionsAllDepartments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let unknown: Vec<String> = permissions
        .iter()
        .chain(all_depts.iter())
        .filter(|p| !permissions_catalog::is_valid_pattern(p))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        return Err(ForgaError::bad_request("roles.unknownPermissions").with_params(json!({ "permissions": unknown })));
    }
    Ok((name, description, permissions, all_depts))
}

async fn assert_role_not_wider(
    auth: &AuthState,
    actor: &AuthedUser,
    patterns: &[String],
    all_departments: &[String],
) -> ApiResult<()> {
    let mut perms = patterns.to_vec();
    perms.extend(all_departments.iter().cloned());
    let wider = auth
        .wider_than_actor(
            actor,
            &[RoleGrantInput {
                permissions: perms,
                permissions_all_departments: vec![],
                department_id: None,
            }],
        )
        .await?;
    if !wider.is_empty() {
        let mut err = ForgaError::new(StatusCode::FORBIDDEN, "users.roleWider");
        err.body.permissions = Some(wider);
        return Err(err);
    }
    Ok(())
}

async fn assert_name_free(pool: &sqlx::PgPool, name: &Value, except: Option<Uuid>) -> ApiResult<()> {
    let wanted = role_names(name);
    let rows = sqlx::query(r#"select id, name from core.role"#).fetch_all(pool).await?;
    for row in rows {
        let id: Uuid = row.get("id");
        if except == Some(id) {
            continue;
        }
        let other = role_names(&row.get("name"));
        if other.iter().any(|n| wanted.contains(n)) {
            return Err(ForgaError::conflict("roles.nameTaken"));
        }
    }
    Ok(())
}

fn role_dto(row: &sqlx::postgres::PgRow) -> Value {
    json!({
        "id": row.get::<Uuid, _>("id").to_string(),
        "templateKey": row.get::<Option<String>, _>("template_key"),
        "name": row.get::<Value, _>("name"),
        "description": row.get::<Value, _>("description"),
        "permissions": row.get::<Value, _>("permissions"),
        "permissionsAllDepartments": row.get::<Value, _>("permissions_all_departments"),
        "version": row.get::<i32, _>("version"),
    })
}

async fn create_role(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    require_permission(&auth, &actor, ROLES_MANAGE).await?;
    let (name, description, permissions, all_depts) = parse_role_input(&body)?;
    assert_role_not_wider(&auth, &actor, &permissions, &all_depts).await?;
    assert_name_free(&auth.db.pool, &name, None).await?;
    let id = Uuid::now_v7();
    let history_actor = HistoryActor::from(&actor);
    let mut tx = auth.db.pool.begin().await?;
    sqlx::query(
        r#"insert into core.role (id, name, description, permissions, permissions_all_departments, version)
           values ($1,$2,$3,$4,$5,1)"#,
    )
    .bind(id)
    .bind(&name)
    .bind(&description)
    .bind(json!(permissions))
    .bind(json!(all_depts))
    .execute(&mut *tx)
    .await?;
    history::record_created_skipping(&mut *tx, &history_actor, ROLE, id, None, &[], ROLE_CREATE_SKIP).await?;
    tx.commit().await?;
    auth.audit(
        "roles.created",
        json!({ "roleId": id.to_string(), "permissions": permissions, "permissionsAllDepartments": all_depts }),
        Some(actor.id),
        actor.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    let row = sqlx::query(
        r#"select id, template_key, name, description, permissions, permissions_all_departments, version
           from core.role where id = $1"#,
    )
    .bind(id)
    .fetch_one(&auth.db.pool)
    .await?;
    Ok((StatusCode::CREATED, Json(role_dto(&row))))
}

async fn update_role(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    require_permission(&auth, &actor, ROLES_MANAGE).await?;
    let id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let (name, description, permissions, all_depts) = parse_role_input(&body)?;
    let existing = sqlx::query(
        r#"select permissions, permissions_all_departments from core.role where id = $1"#,
    )
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(ForgaError::not_found)?;
    let old_perms: Vec<String> = existing
        .get::<Value, _>("permissions")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let old_all: Vec<String> = existing
        .get::<Value, _>("permissions_all_departments")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let added: Vec<String> = permissions.iter().filter(|p| !old_perms.contains(p)).cloned().collect();
    let added_all: Vec<String> = all_depts.iter().filter(|p| !old_all.contains(p)).cloned().collect();
    assert_role_not_wider(&auth, &actor, &added, &added_all).await?;
    assert_name_free(&auth.db.pool, &name, Some(id)).await?;
    let history_actor = HistoryActor::from(&actor);
    let mut tx = auth.db.pool.begin().await?;
    let before = history::load_fields(&mut *tx, ROLE, id, &[], &[])
        .await?
        .unwrap_or_default();
    sqlx::query(
        r#"update core.role set name=$2, description=$3, permissions=$4, permissions_all_departments=$5,
           version = version + 1 where id = $1"#,
    )
    .bind(id)
    .bind(&name)
    .bind(&description)
    .bind(json!(permissions))
    .bind(json!(all_depts))
    .execute(&mut *tx)
    .await?;
    history::record_updated(&mut *tx, &history_actor, ROLE, id, None, &before, &[]).await?;
    let remaining: i64 = sqlx::query_scalar(
        r#"select count(*)::bigint from core.role_assignment a
           join core.role r on r.id = a.role_id
           join core."user" u on u.id = a.user_id
           where a.department_id is null
             and u.active = true and u.technical = false
             and r.permissions @> '["*"]'::jsonb"#,
    )
    .fetch_one(&mut *tx)
    .await?;
    if remaining == 0 {
        return Err(ForgaError::bad_request("users.lastAdministrator"));
    }
    tx.commit().await?;
    auth.audit(
        "roles.updated",
        json!({ "roleId": id.to_string(), "permissions": permissions, "permissionsAllDepartments": all_depts }),
        Some(actor.id),
        actor.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    let row = sqlx::query(
        r#"select id, template_key, name, description, permissions, permissions_all_departments, version
           from core.role where id = $1"#,
    )
    .bind(id)
    .fetch_one(&auth.db.pool)
    .await?;
    Ok(Json(role_dto(&row)))
}

async fn apply_template(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    require_permission(&auth, &actor, ROLES_MANAGE).await?;
    let id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let row = sqlx::query(
        r#"select template_key, permissions, permissions_all_departments from core.role where id = $1"#,
    )
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(ForgaError::not_found)?;
    let key: Option<String> = row.get("template_key");
    let template = role_templates::all()
        .iter()
        .find(|t| Some(t.key.as_str()) == key.as_deref())
        .ok_or_else(|| ForgaError::bad_request("roles.noTemplate"))?;
    let old_perms: Vec<String> = row
        .get::<Value, _>("permissions")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let old_all: Vec<String> = row
        .get::<Value, _>("permissions_all_departments")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let added: Vec<String> = template
        .permissions
        .iter()
        .filter(|p| !old_perms.contains(p))
        .cloned()
        .collect();
    let added_all: Vec<String> = template
        .permissions_all_departments
        .iter()
        .filter(|p| !old_all.contains(p))
        .cloned()
        .collect();
    assert_role_not_wider(&auth, &actor, &added, &added_all).await?;
    let history_actor = HistoryActor::from(&actor);
    let mut tx = auth.db.pool.begin().await?;
    let before = history::load_fields(&mut *tx, ROLE, id, &[], &[])
        .await?
        .unwrap_or_default();
    sqlx::query(
        r#"update core.role set permissions=$2, permissions_all_departments=$3, version = version + 1 where id = $1"#,
    )
    .bind(id)
    .bind(json!(template.permissions))
    .bind(json!(template.permissions_all_departments))
    .execute(&mut *tx)
    .await?;
    history::record_updated(&mut *tx, &history_actor, ROLE, id, None, &before, &[]).await?;
    let remaining: i64 = sqlx::query_scalar(
        r#"select count(*)::bigint from core.role_assignment a
           join core.role r on r.id = a.role_id
           join core."user" u on u.id = a.user_id
           where a.department_id is null
             and u.active = true and u.technical = false
             and r.permissions @> '["*"]'::jsonb"#,
    )
    .fetch_one(&mut *tx)
    .await?;
    if remaining == 0 {
        return Err(ForgaError::bad_request("users.lastAdministrator"));
    }
    tx.commit().await?;
    auth.audit(
        "roles.template-applied",
        json!({ "roleId": id.to_string(), "templateKey": template.key }),
        Some(actor.id),
        actor.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    let row = sqlx::query(
        r#"select id, template_key, name, description, permissions, permissions_all_departments, version
           from core.role where id = $1"#,
    )
    .bind(id)
    .fetch_one(&auth.db.pool)
    .await?;
    Ok(Json(role_dto(&row)))
}

async fn delete_role(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    require_permission(&auth, &actor, ROLES_MANAGE).await?;
    let id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let row = sqlx::query(
        r#"select name, permissions, permissions_all_departments from core.role where id = $1"#,
    )
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(ForgaError::not_found)?;
    let perms: Vec<String> = row
        .get::<Value, _>("permissions")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let all_depts: Vec<String> = row
        .get::<Value, _>("permissions_all_departments")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    assert_role_not_wider(&auth, &actor, &perms, &all_depts).await?;
    let name: Value = row.get("name");
    let history_actor = HistoryActor::from(&actor);
    let mut tx = auth.db.pool.begin().await?;
    // Nest deletes the role; DB cascade removes assignments without HistorySubscriber change sets.
    sqlx::query(r#"delete from core.role_assignment where role_id = $1"#)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    history::record_deleted(&mut *tx, &history_actor, ROLE, id, None).await?;
    sqlx::query(r#"delete from core.role where id = $1"#)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let remaining: i64 = sqlx::query_scalar(
        r#"select count(*)::bigint from core.role_assignment a
           join core.role r on r.id = a.role_id
           join core."user" u on u.id = a.user_id
           where a.department_id is null
             and u.active = true and u.technical = false
             and r.permissions @> '["*"]'::jsonb"#,
    )
    .fetch_one(&mut *tx)
    .await?;
    if remaining == 0 {
        return Err(ForgaError::bad_request("users.lastAdministrator"));
    }
    tx.commit().await?;
    auth.audit(
        "roles.deleted",
        json!({ "roleId": id.to_string(), "name": name }),
        Some(actor.id),
        actor.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

// ----- tokens -----

fn token_dto(row: &sqlx::postgres::PgRow) -> Value {
    let scopes: Vec<String> = row
        .get::<Value, _>("scopes")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let inactive: Vec<String> = scopes
        .iter()
        .filter(|s| {
            permissions_catalog::by_id(s)
                .map(token_forbidden)
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    let iso = |at: Option<chrono::DateTime<Utc>>| {
        at.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    };
    let personal = row.get::<String, _>("kind") == "personal";
    json!({
        "id": row.get::<Uuid, _>("id").to_string(),
        "name": row.get::<String, _>("name"),
        "kind": if personal { "personal" } else { "service" },
        // The owner of a personal access token (the real user); a service token belongs to its technical user.
        "ownerId": personal.then(|| row.get::<Uuid, _>("user_id").to_string()),
        "ownerName": personal.then(|| row.get::<String, _>("owner_name")),
        "recipient": row.get::<String, _>("recipient"),
        "purpose": row.get::<String, _>("purpose"),
        "allowedAddresses": row.get::<Value, _>("allowed_addresses"),
        "scopes": scopes,
        "prefix": row.get::<String, _>("prefix"),
        "createdAt": iso(Some(row.get("created_at"))),
        "expiresAt": iso(row.get("expires_at")),
        "lastUsedAt": iso(row.get("last_used_at")),
        "revokedAt": iso(row.get("revoked_at")),
        "inactiveScopes": inactive,
    })
}

async fn list_tokens(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_permission(&auth, &user, TOKENS_MANAGE).await?;
    let rows = sqlx::query(
        r#"select t.id, t.name, t.recipient, t.purpose, t.allowed_addresses, t.scopes, t.prefix,
                  t.created_at, t.expires_at, t.last_used_at, t.revoked_at, t.kind, t.user_id,
                  u.display_name as owner_name
           from core.api_token t join core."user" u on u.id = t.user_id
           order by t.created_at desc"#,
    )
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(Json(Value::Array(rows.iter().map(token_dto).collect())))
}

pub(crate) fn valid_address_entry(entry: &str) -> bool {
    let entry = entry.trim();
    let (address, prefix) = match entry.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (entry, None),
    };
    let ok_ip = address.parse::<IpAddr>().is_ok();
    if !ok_ip {
        return false;
    }
    if let Some(p) = prefix {
        let Ok(len) = p.parse::<u32>() else {
            return false;
        };
        let max = if address.contains(':') { 128 } else { 32 };
        return len <= max;
    }
    true
}

async fn create_token(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    require_permission(&auth, &actor, TOKENS_MANAGE).await?;
    let name = text("name", body.get("name").and_then(Value::as_str).unwrap_or(""), 100)?;
    if name.is_empty() {
        return Err(crate::validate::invalid("name", "required"));
    }
    let recipient = text("recipient", body.get("recipient").and_then(Value::as_str).unwrap_or(""), 200)?;
    if recipient.chars().count() < 3 {
        return Err(crate::validate::invalid("recipient", "Too small"));
    }
    let purpose = text("purpose", body.get("purpose").and_then(Value::as_str).unwrap_or(""), 500)?;
    if purpose.chars().count() < 3 {
        return Err(crate::validate::invalid("purpose", "Too small"));
    }
    let scopes: Vec<String> = body
        .get("scopes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    if scopes.is_empty() {
        return Err(crate::validate::invalid("scopes", "required"));
    }
    let unknown: Vec<_> = scopes.iter().filter(|s| permissions_catalog::by_id(s).is_none()).cloned().collect();
    if !unknown.is_empty() {
        return Err(ForgaError::bad_request("tokens.unknownScopes").with_params(json!({ "scopes": unknown })));
    }
    let administrative: Vec<_> = scopes.iter().filter(|s| s.starts_with("core.")).cloned().collect();
    if !administrative.is_empty() {
        return Err(ForgaError::bad_request("tokens.coreScopes").with_params(json!({ "scopes": administrative })));
    }
    let privileged: Vec<_> = scopes
        .iter()
        .filter(|s| permissions_catalog::by_id(s).is_some_and(|p| p.privileged))
        .cloned()
        .collect();
    if !privileged.is_empty() {
        return Err(ForgaError::bad_request("tokens.privilegedScopes").with_params(json!({ "scopes": privileged })));
    }
    let step_up: Vec<_> = scopes
        .iter()
        .filter(|s| {
            permissions_catalog::by_id(s).is_some_and(|p| p.step_up && !p.token_allowed && !p.privileged)
        })
        .cloned()
        .collect();
    if !step_up.is_empty() {
        return Err(ForgaError::bad_request("tokens.stepUpScope").with_params(json!({ "scopes": step_up })));
    }
    let wider = auth
        .wider_than_actor(
            &actor,
            &[RoleGrantInput {
                permissions: scopes.clone(),
                permissions_all_departments: vec![],
                department_id: None,
            }],
        )
        .await?;
    if !wider.is_empty() {
        let mut err = ForgaError::new(StatusCode::FORBIDDEN, "tokens.scopesWider");
        err.body.permissions = Some(wider);
        return Err(err);
    }
    let expires_on = body
        .get("expiresOn")
        .and_then(Value::as_str)
        .ok_or_else(|| crate::validate::invalid("expiresOn", "required"))?;
    check_date("expiresOn", expires_on)?;
    let today = berlin_today();
    if expires_on < today.as_str() {
        return Err(ForgaError::bad_request("tokens.expiryInPast"));
    }
    let max = add_berlin_days_date(API_TOKEN_MAX_DAYS);
    if expires_on > max.as_str() {
        return Err(ForgaError::bad_request("tokens.expiryTooLate").with_params(json!({ "days": API_TOKEN_MAX_DAYS })));
    }
    let allowed: Vec<String> = body
        .get("allowedAddresses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if allowed.len() > 20 {
        return Err(crate::validate::invalid("allowedAddresses", "Too many"));
    }
    let invalid: Vec<_> = allowed.iter().filter(|e| !valid_address_entry(e)).cloned().collect();
    if !invalid.is_empty() {
        return Err(ForgaError::bad_request("tokens.addressInvalid").with_params(json!({ "addresses": invalid })));
    }
    let expires_at = berlin_day_end(expires_on)?;
    let user_id = Uuid::now_v7();
    let token_id = Uuid::now_v7();
    let plain = crate::personal_tokens::new_service_token();
    let prefix = plain.chars().take(12).collect::<String>();
    let history_actor = HistoryActor::from(&actor);
    let mut tx = auth.db.pool.begin().await?;
    sqlx::query(
        r#"insert into core."user" (id, username, display_name, technical, active, version)
           values ($1, $2, $3, true, true, 1)"#,
    )
    .bind(user_id)
    .bind(format!("api-token-{user_id}"))
    .bind(&name)
    .execute(&mut *tx)
    .await?;
    // Nest `TokensController.create` flushes a historized `User` (technical account for the token).
    history::record_created_skipping(&mut *tx, &history_actor, USER, user_id, None, &[], USER_CREATE_SKIP)
        .await?;
    sqlx::query(
        r#"insert into core.api_token
           (id, name, recipient, purpose, allowed_addresses, user_id, scopes, prefix, hash, created_at, expires_at)
           values ($1,$2,$3,$4,$5,$6,$7,$8,$9,now(),$10)"#,
    )
    .bind(token_id)
    .bind(&name)
    .bind(&recipient)
    .bind(&purpose)
    .bind(json!(allowed))
    .bind(user_id)
    .bind(json!(scopes))
    .bind(&prefix)
    .bind(hash_secret(&plain))
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    auth.audit(
        "tokens.created",
        json!({
            "tokenId": token_id.to_string(),
            "scopes": scopes,
            "recipient": recipient,
            "expiresOn": expires_on,
            "allowedAddresses": allowed,
        }),
        Some(actor.id),
        actor.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    let row = sqlx::query(
        r#"select t.id, t.name, t.recipient, t.purpose, t.allowed_addresses, t.scopes, t.prefix,
                  t.created_at, t.expires_at, t.last_used_at, t.revoked_at, t.kind, t.user_id,
                  u.display_name as owner_name
           from core.api_token t join core."user" u on u.id = t.user_id
           where t.id = $1"#,
    )
    .bind(token_id)
    .fetch_one(&auth.db.pool)
    .await?;
    let mut dto = token_dto(&row);
    dto["token"] = json!(plain);
    Ok((StatusCode::CREATED, Json(dto)))
}

async fn revoke_token(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    require_permission(&auth, &actor, TOKENS_MANAGE).await?;
    let id = Uuid::parse_str(&id).map_err(|_| ForgaError::not_found())?;
    let row = sqlx::query(r#"select user_id, kind from core.api_token where id = $1"#)
        .bind(id)
        .fetch_optional(&auth.db.pool)
        .await?
        .ok_or_else(ForgaError::not_found)?;
    // A personal access token belongs to a real user: revoking it ends the token, never the account.
    if row.get::<String, _>("kind") == "personal" {
        sqlx::query(r#"update core.api_token set revoked_at = coalesce(revoked_at, now()) where id = $1"#)
            .bind(id)
            .execute(&auth.db.pool)
            .await?;
        auth.audit(
            "tokens.revoked",
            json!({ "tokenId": id.to_string(), "kind": "personal" }),
            Some(actor.id),
            actor.impersonator.as_ref().map(|i| i.id),
        )
        .await?;
        return Ok(StatusCode::NO_CONTENT);
    }
    let user_id: Uuid = row.get("user_id");
    let history_actor = HistoryActor::from(&actor);
    let mut tx = auth.db.pool.begin().await?;
    sqlx::query(r#"update core.api_token set revoked_at = coalesce(revoked_at, now()) where id = $1"#)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    // Nest flush sets `user.active = false` (HistorySubscriber). `locked_at` is set afterwards without
    // history (Nest bootstrap uses `nativeUpdate` for null `lockedAt`).
    let before = history::load_fields(&mut *tx, USER, user_id, &[], USER_HIDDEN)
        .await?
        .unwrap_or_default();
    sqlx::query(r#"update core."user" set active = false where id = $1"#)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    if history::record_updated_skipping(
        &mut *tx,
        &history_actor,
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
    sqlx::query(
        r#"update core."user" set locked_at = coalesce(locked_at, now()) where id = $1"#,
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    auth.audit(
        "tokens.revoked",
        json!({ "tokenId": id.to_string() }),
        Some(actor.id),
        actor.impersonator.as_ref().map(|i| i.id),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

// ----- profile / password / public reset -----

async fn update_profile(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    let language = parse_language(body.get("language").unwrap_or(&json!(actor.language)));
    let receive_digest = body
        .get("receiveDigest")
        .and_then(Value::as_bool)
        .unwrap_or(actor.receive_digest);
    let row = sqlx::query(
        r#"select email, password_hash from core."user" where id = $1"#,
    )
    .bind(actor.id)
    .fetch_one(&auth.db.pool)
    .await?;
    let current_email: Option<String> = row.get("email");
    let password_hash: Option<String> = row.get("password_hash");
    let email_change = match body.get("email") {
        None => None,
        Some(Value::Null) => {
            if same_email(None, current_email.as_deref()) {
                None
            } else {
                Some(None)
            }
        }
        Some(Value::String(s)) if is_email(s) => {
            let s = s.trim().to_string();
            if same_email(Some(&s), current_email.as_deref()) {
                None
            } else {
                Some(Some(s))
            }
        }
        Some(Value::String(s)) if s.trim().is_empty() => Some(None),
        Some(_) => return Err(crate::validate::invalid("email", "Invalid email")),
    };
    if email_change.is_some() {
        if actor.impersonator.is_some() {
            return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.impersonationNotAllowed"));
        }
        let current_password = body.get("currentPassword").and_then(Value::as_str).unwrap_or("");
        let proven = match auth.directory_password_matches(actor.id, &actor.username, current_password).await? {
            Some(matches) => matches,
            None => password_hash.as_ref().is_some_and(|h| verify_password(current_password, h)),
        };
        if current_password.is_empty() || !proven {
            return Err(ForgaError::new(StatusCode::UNAUTHORIZED, "auth.passwordRequired"));
        }
        if let Some(Some(ref new_email)) = email_change {
            assert_email_free(&auth.db.pool, new_email, Some(actor.id), "auth.emailTaken").await?;
        }
    }
    let hidden_tasks = body.get("hiddenTasks").cloned();
    if let Some(Value::Array(ref tasks)) = hidden_tasks {
        if tasks.len() > 200 {
            return Err(crate::validate::invalid("hiddenTasks", "Too many"));
        }
    }
    let history_actor = HistoryActor::from(&actor);
    let mut tx = auth.db.pool.begin().await?;
    let before = history::load_fields(&mut *tx, USER, actor.id, &[], USER_HIDDEN)
        .await?
        .unwrap_or_default();
    sqlx::query(
        r#"update core."user" set language=$2, receive_digest=$3,
             hidden_tasks = coalesce($4, hidden_tasks),
             version = version + 1
           where id = $1"#,
    )
    .bind(actor.id)
    .bind(&language)
    .bind(receive_digest)
    .bind(hidden_tasks.as_ref().map(|v| {
        let arr: Vec<String> = v
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        json!(arr)
    }))
    .execute(&mut *tx)
    .await?;
    let mut confirmation_sent = false;
    match email_change {
        Some(None) => {
            sqlx::query(r#"update core."user" set email = null where id = $1"#)
                .bind(actor.id)
                .execute(&mut *tx)
                .await?;
            invalidate_links(&mut tx, actor.id).await?;
            crate::personal_tokens::revoke_all_in(&mut tx, actor.id).await?;
            history::record_updated_skipping(
                &mut *tx,
                &history_actor,
                USER,
                actor.id,
                None,
                &before,
                &[],
                USER_HIDDEN,
            )
            .await?;
            tx.commit().await?;
            auth.audit(
                "auth.email-changed",
                json!({ "removed": true }),
                Some(actor.id),
                None,
            )
            .await?;
        }
        Some(Some(new_email)) => {
            history::record_updated_skipping(
                &mut *tx,
                &history_actor,
                USER,
                actor.id,
                None,
                &before,
                &[],
                USER_HIDDEN,
            )
            .await?;
            tx.commit().await?;
            request_email_change(
                &auth.db.pool,
                &auth.config,
                actor.id,
                &actor.display_name,
                &language,
                &new_email,
            )
            .await?;
            auth.audit("auth.email-change-requested", json!({}), Some(actor.id), None)
                .await?;
            confirmation_sent = true;
        }
        None => {
            history::record_updated_skipping(
                &mut *tx,
                &history_actor,
                USER,
                actor.id,
                None,
                &before,
                &[],
                USER_HIDDEN,
            )
            .await?;
            tx.commit().await?;
        }
    }
    Ok(Json(json!({ "ok": true, "confirmationSent": confirmation_sent })))
}

async fn change_password(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let actor = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&actor, &headers)?;
    if actor.impersonator.is_some() {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.impersonationNotAllowed"));
    }
    let current = body.get("current").and_then(Value::as_str).unwrap_or("");
    let new = body.get("new").and_then(Value::as_str).unwrap_or("");
    // The password of a directory account is changed in the directory, not here.
    if auth.directory_binds(&auth.directory_settings().await?, actor.id).await? {
        return Err(ForgaError::new(StatusCode::FORBIDDEN, "auth.directoryManagedPassword"));
    }
    if new.chars().count() < 10 || new.chars().count() > 200 {
        return Err(crate::validate::invalid("new", "Invalid password length"));
    }
    let row = sqlx::query(
        r#"select username, display_name, email, password_hash from core."user" where id = $1"#,
    )
    .bind(actor.id)
    .fetch_one(&auth.db.pool)
    .await?;
    let hash: Option<String> = row.get("password_hash");
    if hash.as_ref().map_or(true, |h| !verify_password(current, h)) {
        return Err(ForgaError::new(StatusCode::UNAUTHORIZED, "auth.invalidCredentials"));
    }
    let username: String = row.get("username");
    let display_name: String = row.get("display_name");
    let email: Option<String> = row.get("email");
    assert_password_allowed(
        new,
        &[
            username.as_str(),
            display_name.as_str(),
            email.as_deref().unwrap_or(""),
        ],
    )?;
    let new_hash = hash_password(new)?;
    let own = jar
        .get(SESSION_COOKIE)
        .map(|c| hash_secret(c.value()))
        .unwrap_or_default();
    // Nest `changePassword`: password + session cleanup in one unit of work before invalidateLinks.
    let mut tx = auth.db.pool.begin().await?;
    sqlx::query(r#"update core."user" set password_hash = $2, version = version + 1 where id = $1"#)
        .bind(actor.id)
        .bind(&new_hash)
        .execute(&mut *tx)
        .await?;
    sqlx::query(r#"delete from core.session where user_id = $1 and id <> $2"#)
        .bind(actor.id)
        .bind(&own)
        .execute(&mut *tx)
        .await?;
    // A new password ends the personal access tokens (they were made with the old credentials).
    sqlx::query(r#"update core.api_token set revoked_at = coalesce(revoked_at, now()) where user_id = $1 and kind = 'personal'"#)
        .bind(actor.id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(r#"update core.session set elevated_until = null where id = $1"#)
        .bind(&own)
        .execute(&mut *tx)
        .await?;
    invalidate_links(&mut tx, actor.id).await?;
    tx.commit().await?;
    auth.audit("auth.password-changed", json!({}), Some(actor.id), None)
        .await?;
    Ok(Json(json!({ "ok": true })))
}

async fn password_reset_request(
    State(auth): State<AuthState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    // Public; CSRF still required like other POSTs from the UI.
    require_csrf(&headers)?;
    let login = body.get("login").and_then(Value::as_str).unwrap_or("").trim();
    if login.is_empty() {
        return Err(crate::validate::invalid("login", "required"));
    }
    let address = headers
        .get(crate::web_serving::CLIENT_IP_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    password_reset::request_reset(&auth.db, &auth.config, login, &address).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn password_reset_confirm(
    State(auth): State<AuthState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    require_csrf(&headers)?;
    let token = body.get("token").and_then(Value::as_str).unwrap_or("");
    let password = body.get("password").and_then(Value::as_str).unwrap_or("");
    if token.len() < 10 {
        return Err(crate::validate::invalid("token", "Too small"));
    }
    if password.chars().count() < 10 || password.chars().count() > 200 {
        return Err(crate::validate::invalid("password", "Invalid password length"));
    }
    password_reset::confirm_reset(&auth.db.pool, token, password).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn email_confirmation(
    State(auth): State<AuthState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    require_csrf(&headers)?;
    let token = body.get("token").and_then(Value::as_str).unwrap_or("");
    if token.len() < 10 {
        return Err(crate::validate::invalid("token", "Too small"));
    }
    password_reset::confirm_email(&auth.db.pool, &auth.config, token).await?;
    Ok(Json(json!({ "ok": true })))
}
