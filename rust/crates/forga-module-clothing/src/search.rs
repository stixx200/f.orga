//! Global search / code lookup for clothing (Nest `ClothingData.search` / `code`).

use std::collections::HashMap;

use forga_core::access::{can_in, grant, Grant};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::data_api;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

const READ: &str = "clothing.read";
const SELF: &str = "clothing.self";

fn normalize_rfid(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':' && *c != '-')
        .flat_map(|c| c.to_uppercase())
        .collect()
}

fn escape_exact(code: &str) -> String {
    code.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

fn visible_depts(user: &AuthedUser) -> Option<Option<Vec<String>>> {
    match grant(user, READ) {
        Some(Grant::Brigade) => Some(None),
        Some(Grant::Departments(ids)) if !ids.is_empty() => Some(Some(ids)),
        _ => None,
    }
}

/// Nest `SearchRegistry` + `CodeRegistry` for clothing.
pub fn register_search() {
    data_api::register_search("clothing", |auth, user, query| async move {
        search_items(&auth, &user, &query).await
    });
    data_api::register_code("clothing", |auth, user, code| async move {
        lookup_code(&auth, &user, &code).await
    });
}

async fn article_names(auth: &AuthState) -> HashMap<String, Value> {
    sqlx::query(r#"select key, name from clothing.article"#)
        .fetch_all(&auth.db.pool)
        .await
        .unwrap_or_else(forga_core::error::log_default)
        .into_iter()
        .map(|r| (r.get::<String, _>("key"), r.get::<Value, _>("name")))
        .collect()
}

fn title(inventory: &str, article_key: &str, names: &HashMap<String, Value>) -> String {
    let label = names
        .get(article_key)
        .and_then(|n| n.get("de").and_then(Value::as_str))
        .unwrap_or(article_key);
    format!("{inventory} {label}")
}

fn hit(id: &str, inventory: &str, article_key: &str, size: &str, names: &HashMap<String, Value>, to: &str) -> Value {
    json!({
        "id": id,
        "group": { "de": "Kleiderkammer", "en": "Clothing store" },
        "title": title(inventory, article_key, names),
        "description": size,
        "to": to,
    })
}

async fn search_items(auth: &AuthState, user: &AuthedUser, query: &str) -> Vec<Value> {
    let Some(depts) = visible_depts(user) else {
        return vec![];
    };
    // Nest `wordsWhere(…, ['inventoryNumber','serialNumber','barcode'])` OR rfid.
    let Some(words) = data_api::words_where_sql(
        query,
        &["inventory_number", "serial_number", "barcode"],
        2,
    ) else {
        return vec![];
    };
    let names = article_names(auth).await;
    let rfid_param = words.next_param();
    let limit_param = rfid_param + 1;
    let rfid_needle = normalize_rfid(query);
    let rfid_like = data_api::like_word(if rfid_needle.is_empty() {
        query
    } else {
        &rfid_needle
    });
    let sql = format!(
        r#"select id, article_key, inventory_number, size, serial_number, barcode, rfid, department_id
           from clothing.item
           where ($1::text[] is null or department_id = any($1))
             and ({} or rfid ilike ${rfid_param} escape '\')
           order by inventory_number
           limit ${limit_param}"#,
        words.sql
    );
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str())).bind(depts.as_ref());
    for like in &words.likes {
        q = q.bind(like);
    }
    q = q.bind(&rfid_like).bind(6i64);
    let Ok(rows) = q.fetch_all(&auth.db.pool).await else {
        return vec![];
    };
    rows.into_iter()
        .map(|r| {
            let id = r.get::<Uuid, _>("id").to_string();
            hit(
                &id,
                &r.get::<String, _>("inventory_number"),
                &r.get::<String, _>("article_key"),
                &r.get::<String, _>("size"),
                &names,
                &format!("/clothing/items/{id}"),
            )
        })
        .collect()
}

async fn lookup_code(auth: &AuthState, user: &AuthedUser, code: &str) -> Vec<Value> {
    let visible = visible_depts(user);
    let own = user.person_id.as_ref().filter(|_| AuthState::can(user, SELF));
    if visible.is_none() && own.is_none() {
        return vec![];
    }
    let names = article_names(auth).await;
    let lower = code.to_ascii_lowercase();
    let Ok(rows) = (if let Some(pos) = lower.find("/clothing/items/") {
        let rest = &code[pos + "/clothing/items/".len()..];
        let id: String = rest
            .chars()
            .take_while(|c| c.is_ascii_hexdigit() || *c == '-')
            .collect::<String>()
            .to_ascii_lowercase();
        sqlx::query(
            r#"select id, article_key, inventory_number, size, department_id, holder_id, status
               from clothing.item where id = $1::uuid"#,
        )
        .bind(&id)
        .fetch_all(&auth.db.pool)
        .await
    } else {
        let exact = escape_exact(code);
        let rfid = normalize_rfid(code);
        sqlx::query(
            r#"select id, article_key, inventory_number, size, department_id, holder_id, status
               from clothing.item
               where barcode ilike $1 escape '\'
                  or rfid = $2
                  or inventory_number ilike $1 escape '\'
                  or serial_number ilike $1 escape '\'
               order by inventory_number
               limit 20"#,
        )
        .bind(&exact)
        .bind(&rfid)
        .fetch_all(&auth.db.pool)
        .await
    }) else {
        return vec![];
    };

    let mut hits = Vec::new();
    for r in rows {
        let dept: String = r.get("department_id");
        let holder: Option<String> = r.get("holder_id");
        let status: String = r.get("status");
        let in_visible = visible
            .as_ref()
            .is_some_and(|d| match d {
                None => true,
                Some(ids) => ids.contains(&dept),
            });
        let is_own = own.is_some_and(|pid| status == "issued" && holder.as_deref() == Some(pid.as_str()));
        if !in_visible && !is_own {
            continue;
        }
        let id = r.get::<Uuid, _>("id").to_string();
        let to = if in_visible && can_in(user, READ, &dept) {
            format!("/clothing/items/{id}")
        } else {
            "/me".to_string()
        };
        hits.push(hit(
            &id,
            &r.get::<String, _>("inventory_number"),
            &r.get::<String, _>("article_key"),
            &r.get::<String, _>("size"),
            &names,
            &to,
        ));
    }
    hits
}
