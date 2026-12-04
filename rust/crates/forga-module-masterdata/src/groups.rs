//! Department groups (Nest `GroupsController`): list/mine/create/update/delete.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use axum_extra::extract::CookieJar;
use forga_core::access::Grant;
use forga_core::auth::AuthState;
use forga_core::error::ApiResult;
use forga_core::guard::{require_csrf_for, require_permission, require_user};
use forga_core::history::{
    load_fields, record_created, record_deleted, record_updated, HistoryActor, HistoryParent,
};
use forga_core::validate::berlin_today;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::common::{bad_request, conflict, not_found, Scope, ORGANIZATION_MANAGE, PERSONS_READ};
use crate::form::open;

const GROUP_TABLE: &str = "masterdata.department_group";
const DEPARTMENT_TABLE: &str = "masterdata.department";
const GROUP_RENAMES: &[(&str, &str)] = &[("departmentId", "department"), ("leaderId", "leader")];

fn department_parent(department: Uuid) -> HistoryParent {
    HistoryParent::new(DEPARTMENT_TABLE, department)
}

#[derive(Debug, Deserialize, Default)]
pub struct GroupsQuery {
    #[serde(rename = "departmentId")]
    pub department_id: Option<String>,
}

fn group_json(r: &sqlx::postgres::PgRow) -> Value {
    json!({
        "id": r.get::<Uuid, _>("id").to_string(),
        "departmentId": r.get::<Uuid, _>("department_id").to_string(),
        "name": r.get::<String, _>("name"),
        "leaderId": r.get::<Option<Uuid>, _>("leader_id").map(|id| id.to_string()),
        "memberIds": r.get::<Value, _>("member_ids"),
        "version": r.get::<i32, _>("version"),
    })
}

struct GroupInput {
    department_id: Uuid,
    name: String,
    leader_id: Option<Uuid>,
    member_ids: Vec<Uuid>,
}

fn parse_group(body: &Value) -> ApiResult<GroupInput> {
    let mut f = open(body)?;
    let department_id = f.uuid("departmentId");
    let name = f.string("name", None, true);
    let leader_id = f.opt_uuid("leaderId");
    let member_ids = f.uuid_array("memberIds", 200);
    f.done()?;
    Ok(GroupInput {
        department_id: department_id.expect("validated"),
        name,
        leader_id,
        member_ids,
    })
}

async fn fields(
    pool: &sqlx::PgPool,
    input: &GroupInput,
    own_id: Option<Uuid>,
) -> ApiResult<(Uuid, String, Option<Uuid>, Value)> {
    let exists: bool = sqlx::query_scalar(r#"select exists(select 1 from masterdata.department where id = $1)"#)
        .bind(input.department_id)
        .fetch_one(pool)
        .await?;
    if !exists {
        return Err(bad_request("masterdata.unknownDepartment", json!({})));
    }
    let taken: Option<Uuid> = sqlx::query_scalar(
        r#"select id from masterdata.department_group
           where department_id = $1 and lower(name) = lower($2)"#,
    )
    .bind(input.department_id)
    .bind(&input.name)
    .fetch_optional(pool)
    .await?;
    if taken.is_some_and(|id| Some(id) != own_id) {
        return Err(conflict("masterdata.groupNameTaken", json!({ "name": input.name })));
    }
    let mut ids: Vec<Uuid> = input.member_ids.clone();
    if let Some(leader) = input.leader_id {
        ids.push(leader);
    }
    ids.sort();
    ids.dedup();
    let today = berlin_today();
    let mut outside = 0i32;
    for id in &ids {
        let in_dept: bool = sqlx::query_scalar(
            r#"select exists(
                 select 1 from masterdata.membership m
                 where m.person_id = $1 and m.department_id = $2
                   and m."from"::text <= $3 and (m."to" is null or m."to"::text >= $3)
               )"#,
        )
        .bind(id)
        .bind(input.department_id)
        .bind(&today)
        .fetch_one(pool)
        .await?;
        if !in_dept {
            outside += 1;
        }
    }
    if outside > 0 {
        return Err(bad_request(
            "masterdata.groupMemberNotInDepartment",
            json!({ "count": outside }),
        ));
    }
    let member_ids = Value::Array(input.member_ids.iter().map(|id| json!(id.to_string())).collect());
    Ok((input.department_id, input.name.clone(), input.leader_id, member_ids))
}

/// `GET /api/masterdata/groups`
pub async fn list(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Query(query): Query<GroupsQuery>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    let grant = scope.grant(PERSONS_READ);
    let person_id = user.person_id.as_deref().and_then(|s| Uuid::parse_str(s).ok());
    let department_filter = query.department_id.as_deref().and_then(|s| Uuid::parse_str(s).ok());

    let rows = match (grant, person_id, department_filter) {
        (Some(Grant::Brigade), _, Some(dept)) => {
            sqlx::query(
                r#"select id, department_id, name, leader_id, member_ids, version
                   from masterdata.department_group where department_id = $1 order by name"#,
            )
            .bind(dept)
            .fetch_all(&auth.db.pool)
            .await?
        }
        (Some(Grant::Brigade), _, None) => {
            sqlx::query(
                r#"select id, department_id, name, leader_id, member_ids, version
                   from masterdata.department_group order by name"#,
            )
            .fetch_all(&auth.db.pool)
            .await?
        }
        (Some(Grant::Departments(ids)), Some(leader), Some(dept)) => {
            let dept_ids: Vec<Uuid> = ids.iter().filter_map(|s| Uuid::parse_str(s).ok()).collect();
            sqlx::query(
                r#"select id, department_id, name, leader_id, member_ids, version
                   from masterdata.department_group
                   where department_id = $1 and (department_id = any($2) or leader_id = $3)
                   order by name"#,
            )
            .bind(dept)
            .bind(&dept_ids)
            .bind(leader)
            .fetch_all(&auth.db.pool)
            .await?
        }
        (Some(Grant::Departments(ids)), Some(leader), None) => {
            let dept_ids: Vec<Uuid> = ids.iter().filter_map(|s| Uuid::parse_str(s).ok()).collect();
            sqlx::query(
                r#"select id, department_id, name, leader_id, member_ids, version
                   from masterdata.department_group
                   where department_id = any($1) or leader_id = $2
                   order by name"#,
            )
            .bind(&dept_ids)
            .bind(leader)
            .fetch_all(&auth.db.pool)
            .await?
        }
        (Some(Grant::Departments(ids)), None, Some(dept)) => {
            let dept_ids: Vec<Uuid> = ids.iter().filter_map(|s| Uuid::parse_str(s).ok()).collect();
            sqlx::query(
                r#"select id, department_id, name, leader_id, member_ids, version
                   from masterdata.department_group
                   where department_id = $1 and department_id = any($2)
                   order by name"#,
            )
            .bind(dept)
            .bind(&dept_ids)
            .fetch_all(&auth.db.pool)
            .await?
        }
        (Some(Grant::Departments(ids)), None, None) => {
            let dept_ids: Vec<Uuid> = ids.iter().filter_map(|s| Uuid::parse_str(s).ok()).collect();
            sqlx::query(
                r#"select id, department_id, name, leader_id, member_ids, version
                   from masterdata.department_group where department_id = any($1) order by name"#,
            )
            .bind(&dept_ids)
            .fetch_all(&auth.db.pool)
            .await?
        }
        (None, Some(leader), Some(dept)) => {
            sqlx::query(
                r#"select id, department_id, name, leader_id, member_ids, version
                   from masterdata.department_group
                   where leader_id = $1 and department_id = $2 order by name"#,
            )
            .bind(leader)
            .bind(dept)
            .fetch_all(&auth.db.pool)
            .await?
        }
        (None, Some(leader), None) => {
            sqlx::query(
                r#"select id, department_id, name, leader_id, member_ids, version
                   from masterdata.department_group where leader_id = $1 order by name"#,
            )
            .bind(leader)
            .fetch_all(&auth.db.pool)
            .await?
        }
        _ => return Ok(Json(json!([]))),
    };
    Ok(Json(Value::Array(rows.iter().map(group_json).collect())))
}

/// `GET /api/masterdata/groups/mine`
pub async fn mine(State(auth): State<AuthState>, jar: CookieJar, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    let Some(person_id) = user.person_id.as_deref().and_then(|s| Uuid::parse_str(s).ok()) else {
        return Ok(Json(json!([])));
    };
    let rows = sqlx::query(
        r#"select id, department_id, name, leader_id, member_ids, version
           from masterdata.department_group where leader_id = $1 order by name"#,
    )
    .bind(person_id)
    .fetch_all(&auth.db.pool)
    .await?;
    Ok(Json(Value::Array(rows.iter().map(group_json).collect())))
}

/// `POST /api/masterdata/groups`
pub async fn create(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ORGANIZATION_MANAGE).await?;
    let input = parse_group(&body)?;
    let scope = Scope::load(&auth.db.pool, &user).await?;
    scope.require_in(ORGANIZATION_MANAGE, &input.department_id.to_string())?;
    let (department_id, name, leader_id, member_ids) = fields(&auth.db.pool, &input, None).await?;
    let id = Uuid::now_v7();
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    sqlx::query(
        r#"insert into masterdata.department_group (id, department_id, name, leader_id, member_ids, version)
           values ($1, $2, $3, $4, $5, 1)"#,
    )
    .bind(id)
    .bind(department_id)
    .bind(&name)
    .bind(leader_id)
    .bind(&member_ids)
    .execute(&mut *tx)
    .await?;
    record_created(&mut tx, &actor, GROUP_TABLE, id, Some(department_parent(department_id)), GROUP_RENAMES).await?;
    let row = sqlx::query(
        r#"select id, department_id, name, leader_id, member_ids, version
           from masterdata.department_group where id = $1"#,
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(group_json(&row)))
}

/// `PUT /api/masterdata/groups/{id}`
pub async fn update(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ORGANIZATION_MANAGE).await?;
    let input = parse_group(&body)?;
    let existing = sqlx::query(
        r#"select id, department_id, name, leader_id, member_ids, version
           from masterdata.department_group where id = $1"#,
    )
    .bind(id)
    .fetch_optional(&auth.db.pool)
    .await?
    .ok_or_else(not_found)?;
    let department_id: Uuid = existing.get("department_id");
    let scope = Scope::load(&auth.db.pool, &user).await?;
    scope.require_in(ORGANIZATION_MANAGE, &department_id.to_string())?;
    if input.department_id != department_id {
        return Err(bad_request("masterdata.groupDepartmentImmutable", json!({})));
    }
    let (_dept, name, leader_id, member_ids) = fields(&auth.db.pool, &input, Some(id)).await?;
    let actor = HistoryActor::from(&user);
    let mut tx = auth.db.pool.begin().await?;
    let before = load_fields(&mut tx, GROUP_TABLE, id, GROUP_RENAMES, &[]).await?.unwrap_or_default();
    sqlx::query(
        r#"update masterdata.department_group
           set name = $2, leader_id = $3, member_ids = $4, version = version + 1
           where id = $1"#,
    )
    .bind(id)
    .bind(&name)
    .bind(leader_id)
    .bind(&member_ids)
    .execute(&mut *tx)
    .await?;
    record_updated(&mut tx, &actor, GROUP_TABLE, id, Some(department_parent(department_id)), &before, GROUP_RENAMES)
        .await?;
    let row = sqlx::query(
        r#"select id, department_id, name, leader_id, member_ids, version
           from masterdata.department_group where id = $1"#,
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(group_json(&row)))
}

/// `DELETE /api/masterdata/groups/{id}`
pub async fn remove(
    State(auth): State<AuthState>,
    jar: CookieJar,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user = require_user(&auth, &jar, &headers).await?;
    require_csrf_for(&user, &headers)?;
    require_permission(&auth, &user, ORGANIZATION_MANAGE).await?;
    let department_id: Option<Uuid> =
        sqlx::query_scalar(r#"select department_id from masterdata.department_group where id = $1"#)
            .bind(id)
            .fetch_optional(&auth.db.pool)
            .await?;
    let Some(department_id) = department_id else {
        return Err(not_found());
    };
    let scope = Scope::load(&auth.db.pool, &user).await?;
    scope.require_in(ORGANIZATION_MANAGE, &department_id.to_string())?;
    let mut tx = auth.db.pool.begin().await?;
    record_deleted(
        &mut tx,
        &HistoryActor::from(&user),
        GROUP_TABLE,
        id,
        Some(department_parent(department_id)),
    )
    .await?;
    sqlx::query(r#"delete from masterdata.department_group where id = $1"#)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
