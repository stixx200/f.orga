//! Global search / code lookup for equipment (Nest `EquipmentData.search` / `code`).

use forga_core::access::can_in;
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::data_api;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::resolve::{visible_depts, READ, REPORT_DEFECTS};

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

/// Nest `SearchRegistry` + `CodeRegistry` for equipment.
pub fn register_search() {
    data_api::register_search("equipment", |auth, user, query| async move {
        search_items(&auth, &user, &query).await
    });
    data_api::register_code("equipment", |auth, user, code| async move {
        lookup_code(&auth, &user, &code).await
    });
}

fn hit(id: &str, inventory: &str, name: &str, serial: Option<&str>, to: &str) -> Value {
    json!({
        "id": id,
        "group": { "de": "Geräte", "en": "Equipment" },
        "title": format!("{inventory} {name}"),
        "description": serial.unwrap_or(""),
        "to": to,
    })
}

fn report_hit(id: &str, inventory: &str, name: &str) -> Value {
    json!({
        "id": id,
        "group": { "de": "Mangel melden", "en": "Report a defect" },
        "title": format!("{inventory} {name}"),
        "description": "",
        "to": format!("/equipment/items/{id}?report=defect"),
    })
}

async fn search_items(auth: &AuthState, user: &AuthedUser, query: &str) -> Vec<Value> {
    let Some(depts) = visible_depts(user, READ) else {
        return vec![];
    };
    // Nest `wordsWhere(…, ['name','inventoryNumber','serialNumber','barcode','location'])` OR rfid.
    let Some(words) = data_api::words_where_sql(
        query,
        &[
            "name",
            "inventory_number",
            "serial_number",
            "barcode",
            "location",
        ],
        2,
    ) else {
        return vec![];
    };
    let rfid_param = words.next_param();
    let limit_param = rfid_param + 1;
    let rfid_needle = normalize_rfid(query);
    let rfid_like = data_api::like_word(if rfid_needle.is_empty() {
        query
    } else {
        &rfid_needle
    });
    let sql = format!(
        r#"select id, inventory_number, name, serial_number, barcode, location, rfid, department_id
           from equipment.item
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
            let inventory: String = r.get("inventory_number");
            let name: String = r.get("name");
            let serial: Option<String> = r.get("serial_number");
            hit(
                &id,
                &inventory,
                &name,
                serial.as_deref().filter(|s| !s.is_empty()),
                &format!("/equipment/items/{id}"),
            )
        })
        .collect()
}

async fn lookup_code(auth: &AuthState, user: &AuthedUser, code: &str) -> Vec<Value> {
    let readable = visible_depts(user, READ);
    let reportable = visible_depts(user, REPORT_DEFECTS);
    if readable.is_none() && reportable.is_none() {
        return vec![];
    }
    let lower = code.to_ascii_lowercase();
    let Ok(rows) = (if let Some(pos) = lower.find("/equipment/items/") {
        let rest = &code[pos + "/equipment/items/".len()..];
        let id: String = rest
            .chars()
            .take_while(|c| c.is_ascii_hexdigit() || *c == '-')
            .collect::<String>()
            .to_ascii_lowercase();
        sqlx::query(
            r#"select id, inventory_number, name, serial_number, department_id, status
               from equipment.item where id = $1::uuid"#,
        )
        .bind(&id)
        .fetch_all(&auth.db.pool)
        .await
    } else {
        let exact = escape_exact(code);
        let rfid = normalize_rfid(code);
        sqlx::query(
            r#"select id, inventory_number, name, serial_number, department_id, status
               from equipment.item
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
        let status: String = r.get("status");
        let id = r.get::<Uuid, _>("id").to_string();
        let inventory: String = r.get("inventory_number");
        let name: String = r.get("name");
        let serial: Option<String> = r.get("serial_number");
        if can_in(user, READ, &dept) {
            hits.push(hit(
                &id,
                &inventory,
                &name,
                serial.as_deref(),
                &format!("/equipment/items/{id}?tab=inspections"),
            ));
        } else if status != "retired" && can_in(user, REPORT_DEFECTS, &dept) {
            hits.push(report_hit(&id, &inventory, &name));
        }
    }
    hits
}
