//! Global search for persons and vehicles (Nest `MasterdataData.search` → `SearchRegistry`).

use forga_core::access::Grant;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::data_api;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::common::{Scope, PERSONS_READ};

const DIRECTORY: &str = "masterdata.persons.directory";

/// Nest `SearchRegistry.register('masterdata', …)`.
pub fn register_search() {
    data_api::register_search("masterdata", |auth, user, query| async move {
        search_masterdata(&auth, &user, &query).await
    });
}

enum BindValue {
    Text(String),
    Uuids(Vec<Uuid>),
}

async fn search_masterdata(auth: &AuthState, user: &AuthedUser, query: &str) -> Vec<Value> {
    if data_api::search_words(query).is_empty() {
        return vec![];
    }
    let Ok(scope) = Scope::load(&auth.db.pool, user).await else {
        return vec![];
    };
    let has_read = scope.grant(PERSONS_READ).is_some();
    let has_directory = scope.grant(DIRECTORY).is_some();
    if !has_read && !has_directory {
        // Still allow vehicles when the user has any masterdata permission (registry already gates).
        return search_vehicles(auth, query).await;
    }

    // Nest `persons.list` → `visibleWhere(READ) ∪ visibleWhere(DIRECTORY)` in SQL, then rank in memory.
    let brigade_visible = matches!(scope.grant(PERSONS_READ), Some(Grant::Brigade))
        || matches!(scope.grant(DIRECTORY), Some(Grant::Brigade));
    let mut visible_depts: Vec<Uuid> = Vec::new();
    if !brigade_visible {
        for perm in [PERSONS_READ, DIRECTORY] {
            if let Some(ids) = scope.covered_departments(perm) {
                for id in ids {
                    if let Ok(u) = Uuid::parse_str(&id) {
                        if !visible_depts.contains(&u) {
                            visible_depts.push(u);
                        }
                    }
                }
            }
        }
        if visible_depts.is_empty() {
            return search_vehicles(auth, query).await;
        }
    }

    let read_brigade = matches!(scope.grant(PERSONS_READ), Some(Grant::Brigade));
    let read_depts: Vec<Uuid> = if read_brigade {
        Vec::new()
    } else {
        scope
            .covered_departments(PERSONS_READ)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| Uuid::parse_str(&id).ok())
            .collect()
    };
    let personnel_scoped = has_read && !read_brigade && !read_depts.is_empty();

    let word_list = data_api::search_words(query);
    let likes: Vec<String> = word_list.iter().map(|w| data_api::like_word(w)).collect();

    // Param layout: likes…, [read_depts], [visible_depts], limit.
    let mut param = 1usize;
    let like_params: Vec<usize> = likes
        .iter()
        .map(|_| {
            let p = param;
            param += 1;
            p
        })
        .collect();
    let read_depts_param = if personnel_scoped {
        let p = param;
        param += 1;
        Some(p)
    } else {
        None
    };
    let visible_depts_param = if !brigade_visible {
        let p = param;
        param += 1;
        Some(p)
    } else {
        None
    };
    let limit_param = param;

    // Nest `wordsWhere(query, ['firstName','lastName'], personnelNumber when full read)`.
    let mut word_parts = Vec::with_capacity(like_params.len());
    for &p in &like_params {
        let name_match =
            format!("(p.first_name ilike ${p} escape '\\' or p.last_name ilike ${p} escape '\\')");
        let part = if !has_read {
            name_match
        } else if read_brigade {
            format!("{name_match} or p.personnel_number ilike ${p} escape '\\'")
        } else if let Some(rd) = read_depts_param {
            format!(
                "{name_match} or (p.personnel_number ilike ${p} escape '\\' and exists (\
                   select 1 from masterdata.membership m_pn \
                   where m_pn.person_id = p.id and m_pn.department_id = any(${rd}::uuid[]) \
                     and (p.status = 'left' \
                          or (m_pn.\"from\" <= current_date \
                              and (m_pn.\"to\" is null or m_pn.\"to\" >= current_date)))))"
            )
        } else {
            name_match
        };
        word_parts.push(part);
    }
    let words_sql = format!("({})", word_parts.join(" and "));

    let visibility_sql = if let Some(vp) = visible_depts_param {
        // Nest visibleWhere: current membership in grant, or left with any past membership in grant.
        format!(
            r#" and exists (
                  select 1 from masterdata.membership m_vis
                  where m_vis.person_id = p.id
                    and m_vis.department_id = any(${vp}::uuid[])
                    and (p.status = 'left'
                         or (m_vis."from" <= current_date
                             and (m_vis."to" is null or m_vis."to" >= current_date)))
                )"#
        )
    } else {
        String::new()
    };

    // Nest directory/persons search uses `notRestricted()` — only while privacy is active.
    let not_restricted = forga_core::privacy::not_restricted_sql(&auth.db.pool, "p.id::text").await;
    let sql = format!(
        r#"select p.id, p.personnel_number, p.first_name, p.last_name,
                  (select m.department_id::text from masterdata.membership m
                     where m.person_id = p.id and (m."to" is null or m."to" >= current_date)
                     order by m."primary" desc, m."from" limit 1) as primary_department_id,
                  coalesce((select array_agg(m.department_id::text order by m."from")
                     from masterdata.membership m
                     where m.person_id = p.id and (m."to" is null or m."to" >= current_date)), '{{}}') as department_ids
           from masterdata.person p
           where p.status <> 'left'
             {not_restricted}
             and {words_sql}{visibility_sql}
           order by p.last_name, p.first_name
           limit ${limit_param}"#
    );

    let mut binds: Vec<BindValue> = likes.into_iter().map(BindValue::Text).collect();
    if personnel_scoped {
        binds.push(BindValue::Uuids(read_depts));
    }
    if !brigade_visible {
        binds.push(BindValue::Uuids(visible_depts));
    }

    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
    for b in &binds {
        q = match b {
            BindValue::Text(s) => q.bind(s),
            BindValue::Uuids(ids) => q.bind(ids),
        };
    }
    // Nest loads all visible matches then ranks/slices to 8; ACL is already in SQL so a modest cap is enough.
    q = q.bind(64i64);
    let Ok(rows) = q.fetch_all(&auth.db.pool).await else {
        return vec![];
    };

    let own_depts: Vec<String> = if let Some(pid) = &user.person_id {
        sqlx::query_scalar(
            r#"select department_id::text from masterdata.membership
               where person_id = $1::uuid and ("to" is null or "to" >= current_date)"#,
        )
        .bind(pid)
        .fetch_all(&auth.db.pool)
        .await
        .unwrap_or_else(forga_core::error::log_default)
    } else {
        vec![]
    };

    let departments: std::collections::HashMap<String, String> =
        sqlx::query(r#"select id::text as id, name from masterdata.department"#)
            .fetch_all(&auth.db.pool)
            .await
            .unwrap_or_else(forga_core::error::log_default)
            .into_iter()
            .map(|r| (r.get("id"), r.get("name")))
            .collect();

    // Nest ranks after list: own depts → other readable → directory-only; slice 8.
    let mut ranked: Vec<(i32, usize, Value)> = Vec::new();
    for (index, r) in rows.iter().enumerate() {
        let first: String = r.get("first_name");
        let last: String = r.get("last_name");
        let personnel: Option<String> = r.get("personnel_number");
        let depts: Vec<String> = r.get("department_ids");
        let can_read = depts.iter().any(|d| scope.can_in(PERSONS_READ, d))
            || matches!(scope.grant(PERSONS_READ), Some(Grant::Brigade));
        let can_dir = depts.iter().any(|d| scope.can_in(DIRECTORY, d))
            || matches!(scope.grant(DIRECTORY), Some(Grant::Brigade));
        if !can_read && !can_dir {
            continue;
        }
        // Directory-only must not match on personnel number alone (Nest wordsWhere).
        let words_ok = if can_read {
            data_api::matches_words(
                query,
                [
                    first.as_str(),
                    last.as_str(),
                    personnel.as_deref().unwrap_or(""),
                ],
            )
        } else {
            data_api::matches_words(query, [first.as_str(), last.as_str()])
        };
        if !words_ok {
            continue;
        }
        let id = r.get::<Uuid, _>("id").to_string();
        let restricted = !can_read;
        let primary = r
            .get::<Option<String>, _>("primary_department_id")
            .unwrap_or_default();
        let description = if restricted {
            departments.get(&primary).cloned()
        } else {
            personnel
        };
        let to = if restricted {
            format!(
                "/masterdata/persons?q={}",
                urlencoding_lite(&format!("{first} {last}"))
            )
        } else {
            format!("/masterdata/persons/{id}")
        };
        let rank = if restricted {
            2
        } else if depts.iter().any(|d| own_depts.contains(d)) {
            0
        } else {
            1
        };
        ranked.push((
            rank,
            index,
            json!({
                "id": id,
                "group": { "de": "Personen", "en": "Persons" },
                "title": format!("{last}, {first}"),
                "description": description,
                "to": to,
                "personId": id,
            }),
        ));
    }
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut hits: Vec<Value> = ranked.into_iter().take(8).map(|(_, _, h)| h).collect();
    hits.extend(search_vehicles(auth, query).await);
    hits
}

async fn search_vehicles(auth: &AuthState, query: &str) -> Vec<Value> {
    // Nest `wordsWhere(query, ['designation', 'radioCallSign', 'licensePlate'])` + `limit: 5`.
    let Some(words) = data_api::words_where_sql(
        query,
        &["designation", "radio_call_sign", "license_plate"],
        1,
    ) else {
        return vec![];
    };
    let limit_param = words.next_param();
    let sql = format!(
        r#"select id, designation, radio_call_sign, license_plate
           from masterdata.vehicle
           where {}
           order by designation
           limit ${limit_param}"#,
        words.sql
    );
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
    for like in &words.likes {
        q = q.bind(like);
    }
    q = q.bind(5i64);
    let Ok(rows) = q.fetch_all(&auth.db.pool).await else {
        return vec![];
    };
    rows.into_iter()
        .map(|r| {
            let designation: String = r.get("designation");
            let radio: Option<String> = r.get("radio_call_sign");
            json!({
                "id": r.get::<Uuid, _>("id").to_string(),
                "group": { "de": "Fahrzeuge", "en": "Vehicles" },
                "title": designation,
                "description": radio.filter(|s| !s.is_empty()),
                "to": "/masterdata/vehicles",
            })
        })
        .collect()
}

/// Minimal URL encoding for `q=` (spaces and commas).
fn urlencoding_lite(value: &str) -> String {
    let mut out = String::with_capacity(value.len() * 2);
    for c in value.chars() {
        match c {
            ' ' => out.push_str("%20"),
            ',' => out.push_str("%2C"),
            '&' => out.push_str("%26"),
            '?' => out.push_str("%3F"),
            '#' => out.push_str("%23"),
            '%' => out.push_str("%25"),
            _ if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') => out.push(c),
            _ => {
                for b in c.to_string().into_bytes() {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
        }
    }
    out
}
