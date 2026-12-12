//! Global search for incidents (Nest `IncidentsData.search` → `SearchRegistry`).

use forga_core::access::{grant, Grant};
use forga_core::auth::{AuthState, AuthedUser};
use forga_core::data_api;
use serde_json::{json, Value};
use sqlx::Row;
use uuid::Uuid;

use crate::access::{can_read, READ, RELEASE};
use crate::units::UNITS;

/// Nest `SearchRegistry.register('incidents', …)`.
pub fn register_search() {
    data_api::register_search("incidents", |auth, user, query| async move {
        search_incidents(&auth, &user, &query).await
    });
}

fn readable_units(user: &AuthedUser) -> Vec<&'static str> {
    UNITS
        .iter()
        .filter(|u| can_read(user, None, Some(u.key)))
        .map(|u| u.key)
        .collect()
}

/// Nest `readableFilter`: `None` = no access; `All` = brigade (empty filter); else SQL EXISTS.
pub(crate) enum ReadableFilter {
    None,
    All,
    Scoped { departments: Vec<Uuid>, units: Vec<&'static str> },
}

pub(crate) fn readable_filter(user: &AuthedUser) -> ReadableFilter {
    if grant(user, RELEASE) == Some(Grant::Brigade) || grant(user, READ) == Some(Grant::Brigade) {
        return ReadableFilter::All;
    }
    let departments = match grant(user, READ) {
        Some(Grant::Departments(ids)) => ids
            .into_iter()
            .filter_map(|id| Uuid::parse_str(&id).ok())
            .collect(),
        _ => Vec::new(),
    };
    let units = readable_units(user);
    if departments.is_empty() && units.is_empty() {
        ReadableFilter::None
    } else {
        ReadableFilter::Scoped { departments, units }
    }
}

async fn search_incidents(auth: &AuthState, user: &AuthedUser, query: &str) -> Vec<Value> {
    let filter = readable_filter(user);
    if matches!(filter, ReadableFilter::None) {
        return vec![];
    }
    // Nest `wordsWhere(…, ['dispatchNumber','alarmKeyword','alarmMessage'], location JSON fields)`.
    let Some(words) = data_api::words_where_sql(
        query,
        &[
            "i.dispatch_number",
            "i.alarm_keyword",
            "i.alarm_message",
            "(i.location->>'street')",
            "(i.location->>'object')",
            "(i.location->>'city')",
            "(i.location->>'district')",
        ],
        1,
    ) else {
        return vec![];
    };

    // Nest pushes `readableFilter` into SQL (`reports: readable`) + `limit: 8`.
    let mut next = words.next_param();
    let mut report_sql = String::new();
    let mut dept_bind: Option<Vec<Uuid>> = None;
    let mut unit_bind: Option<Vec<String>> = None;
    if let ReadableFilter::Scoped {
        departments,
        units,
    } = &filter
    {
        let mut parts = Vec::new();
        if !departments.is_empty() {
            parts.push(format!("r.department_id::uuid = any(${next}::uuid[])"));
            dept_bind = Some(departments.clone());
            next += 1;
        }
        if !units.is_empty() {
            parts.push(format!("r.unit = any(${next}::text[])"));
            unit_bind = Some(units.iter().map(|u| (*u).to_string()).collect());
            next += 1;
        }
        report_sql = format!(
            " and exists (select 1 from incidents.report r where r.incident_id = i.id and ({}))",
            parts.join(" or ")
        );
    }
    let limit_param = next;
    let sql = format!(
        r#"select i.id, i.dispatch_number, i.alarm_keyword, i.alarm_message, i.location, i.alarmed_at
           from incidents.incident i
           where {}{report_sql}
           order by i.alarmed_at desc
           limit ${limit_param}"#,
        words.sql
    );
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
    for like in &words.likes {
        q = q.bind(like);
    }
    if let Some(depts) = dept_bind {
        q = q.bind(depts);
    }
    if let Some(units) = unit_bind {
        q = q.bind(units);
    }
    q = q.bind(8i64);
    let Ok(rows) = q.fetch_all(&auth.db.pool).await else {
        return vec![];
    };

    rows.into_iter()
        .map(|r| {
            let location = r.get::<Value, _>("location");
            let dispatch: String = r.get("dispatch_number");
            let keyword: String = r.get("alarm_keyword");
            let message: String = r.get("alarm_message");
            let id = r.get::<Uuid, _>("id").to_string();
            let object = location.get("object").and_then(Value::as_str).unwrap_or("");
            let city = location.get("city").and_then(Value::as_str).unwrap_or("");
            let house = [
                location.get("street").and_then(Value::as_str),
                location.get("houseNumber").and_then(Value::as_str),
            ]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
            let description = [message.as_str(), object, city, house.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
            json!({
                "id": id,
                "group": { "de": "Einsätze", "en": "Incidents" },
                "title": format!("{keyword} · {dispatch}"),
                "description": description,
                "to": format!("/incidents/incidents/{id}"),
            })
        })
        .collect()
}
