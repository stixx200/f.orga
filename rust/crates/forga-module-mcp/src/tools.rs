//! The curated list of tools. Every tool is one read-only request to an existing endpoint, run through the router with
//! the token of the caller: permissions, department filters, privacy locks, validation and audit stay in the endpoints.
//! There is no tool that calls an arbitrary endpoint.

use serde_json::{json, Map, Value};
use uuid::Uuid;

/// How a parameter is passed to the endpoint.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Path,
    Query,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    String,
    Boolean,
    /// A UUID (identifier of an entity).
    Id,
    /// A day `YYYY-MM-DD`.
    Day,
    /// Whole number 1 to 100.
    Limit,
}

pub struct Param {
    pub name: &'static str,
    pub kind: Kind,
    pub place: Place,
    pub required: bool,
    pub de: &'static str,
    pub en: &'static str,
}

pub struct Tool {
    pub name: &'static str,
    pub de: &'static str,
    pub en: &'static str,
    /// Path of the endpoint; `{name}` is replaced by the path parameter of that name.
    pub path: &'static str,
    /// The token needs one of these permissions (empty: no further permission).
    pub scopes: &'static [&'static str],
    pub params: &'static [Param],
}

const fn q(name: &'static str, kind: Kind, de: &'static str, en: &'static str) -> Param {
    Param { name, kind, place: Place::Query, required: false, de, en }
}

const DEPARTMENT: Param = q("departmentId", Kind::Id, "Nur diese Abteilung (ID)", "Only this department (ID)");
const FROM: Param = q("from", Kind::Day, "Ab diesem Tag (JJJJ-MM-TT)", "From this day (YYYY-MM-DD)");
const TO: Param = q("to", Kind::Day, "Bis zu diesem Tag (JJJJ-MM-TT)", "Up to this day (YYYY-MM-DD)");

/// All tools. Only reading; a tool that writes needs its own scope and is not part of this list.
pub const TOOLS: &[Tool] = &[
    Tool {
        name: "list_my_tasks",
        de: "Eigene Aufgaben und Fristen anzeigen (zum Beispiel fällige Untersuchungen, Nachweise, Entschuldigungen).",
        en: "Show your own tasks and deadlines (for example due examinations, records, excuses).",
        path: "/api/core/tasks",
        scopes: &[],
        params: &[],
    },
    Tool {
        name: "get_my_person",
        de: "Eigene Stammdaten und Mitgliedschaften anzeigen.",
        en: "Show your own master data and memberships.",
        path: "/api/masterdata/me",
        scopes: &["masterdata.self"],
        params: &[],
    },
    Tool {
        name: "get_my_training",
        de: "Eigene Dienste, Termine, Teilnahmen und Zu-/Absagen anzeigen.",
        en: "Show your own duties, dates, attendances and replies.",
        path: "/api/training/me",
        scopes: &["training.self"],
        params: &[],
    },
    Tool {
        name: "list_training_sessions",
        de: "Dienste und Übungen im Zeitraum auflisten (nur die, die Sie sehen dürfen).",
        en: "List duties and exercises in a period (only those you may see).",
        path: "/api/training/sessions",
        scopes: &["training.read"],
        params: &[FROM, TO, DEPARTMENT, q("type", Kind::String, "Art des Dienstes", "Kind of duty")],
    },
    Tool {
        name: "list_incidents",
        de: "Einsätze im Zeitraum auflisten (höchstens 100 Einträge; mit Zeitraum oder Abteilung eingrenzen).",
        en: "List incidents in a period (at most 100 entries; narrow down with a period or department).",
        path: "/api/incidents/incidents",
        scopes: &["incidents.reports.read"],
        params: &[FROM, TO, DEPARTMENT, q("status", Kind::String, "Status des Einsatzes", "Status of the incident"), q("mine", Kind::Boolean, "Nur eigene Einsätze", "Only your own incidents"), q("limit", Kind::Limit, "Höchstens so viele Einträge (1 bis 100)", "At most this many entries (1 to 100)")],
    },
    Tool {
        name: "get_incident",
        de: "Einen Einsatz mit seinen Berichten anzeigen.",
        en: "Show one incident with its reports.",
        path: "/api/incidents/incidents/{id}",
        scopes: &["incidents.reports.read"],
        params: &[Param { name: "id", kind: Kind::Id, place: Place::Path, required: true, de: "ID des Einsatzes", en: "ID of the incident" }],
    },
    Tool {
        name: "list_equipment",
        de: "Geräte auflisten, auch mit Fälligkeiten (Suche, Status, Abteilung, Fahrzeug, fällig bis).",
        en: "List equipment, including due dates (search, status, department, vehicle, due before).",
        path: "/api/equipment/items",
        scopes: &["equipment.read"],
        params: &[
            q("q", Kind::String, "Suchtext", "Search text"),
            q("status", Kind::String, "Status des Geräts", "Status of the item"),
            DEPARTMENT,
            q("vehicleId", Kind::Id, "Nur Geräte dieses Fahrzeugs (ID)", "Only equipment of this vehicle (ID)"),
            q("dueBefore", Kind::Day, "Nächste Prüfung fällig bis (JJJJ-MM-TT)", "Next inspection due before (YYYY-MM-DD)"),
            q("includeRetired", Kind::Boolean, "Auch ausgesonderte Geräte", "Include retired equipment"),
        ],
    },
    Tool {
        name: "list_vehicles",
        de: "Fahrzeuge auflisten.",
        en: "List vehicles.",
        path: "/api/masterdata/vehicles",
        scopes: &["masterdata.self"],
        params: &[DEPARTMENT, q("includeRetired", Kind::Boolean, "Auch ausgesonderte Fahrzeuge", "Include retired vehicles")],
    },
    Tool {
        name: "list_persons",
        de: "Personen auflisten (nur Felder, die Sie in der Oberfläche auch sehen).",
        en: "List persons (only fields you also see in the interface).",
        path: "/api/masterdata/persons",
        scopes: &["masterdata.persons.read", "masterdata.persons.directory"],
        params: &[DEPARTMENT, q("status", Kind::String, "Status der Person", "Status of the person"), q("includeLeft", Kind::Boolean, "Auch ausgetretene Personen", "Include persons who left")],
    },
    Tool {
        name: "get_respiratory_protection_status",
        de: "Atemschutz-Status der Atemschutzgeräteträger (Ampel) anzeigen.",
        en: "Show the respiratory protection status of the wearers (traffic light).",
        path: "/api/respiratory-protection/status",
        scopes: &["respiratory-protection.read"],
        params: &[DEPARTMENT, q("color", Kind::String, "Nur diese Farbe (green, yellow, red)", "Only this colour (green, yellow, red)")],
    },
];

pub fn by_name(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|t| t.name == name)
}

impl Tool {
    /// Whether a token with these effective permissions may use the tool.
    pub fn allowed(&self, permissions: &std::collections::HashMap<String, Value>) -> bool {
        self.scopes.is_empty() || self.scopes.iter().any(|s| permissions.contains_key(*s))
    }

    /// JSON Schema of the arguments.
    pub fn input_schema(&self, german: bool) -> Value {
        let mut properties = Map::new();
        let mut required = Vec::new();
        for p in self.params {
            let mut schema = match p.kind {
                Kind::String => json!({ "type": "string", "maxLength": 100 }),
                Kind::Boolean => json!({ "type": "boolean" }),
                Kind::Id => json!({ "type": "string", "format": "uuid" }),
                Kind::Day => json!({ "type": "string", "format": "date" }),
                Kind::Limit => json!({ "type": "integer", "minimum": 1, "maximum": 100 }),
            };
            schema["description"] = json!(if german { p.de } else { p.en });
            properties.insert(p.name.to_string(), schema);
            if p.required {
                required.push(p.name);
            }
        }
        json!({ "type": "object", "properties": properties, "required": required, "additionalProperties": false })
    }

    /// Path and query string for the arguments; `Err` names the argument that is wrong.
    pub fn request_target(&self, arguments: &Map<String, Value>) -> Result<String, String> {
        for key in arguments.keys() {
            if !self.params.iter().any(|p| p.name == key) {
                return Err(format!("unknown argument {key}"));
            }
        }
        let mut path = self.path.to_string();
        let mut query: Vec<String> = Vec::new();
        for p in self.params {
            let value = match arguments.get(p.name) {
                None | Some(Value::Null) => {
                    if p.required {
                        return Err(format!("missing argument {}", p.name));
                    }
                    continue;
                }
                Some(v) => v,
            };
            let text = match (p.kind, value) {
                (Kind::Boolean, Value::Bool(b)) => b.to_string(),
                (Kind::Limit, Value::Number(n)) => match n.as_i64() {
                    Some(n) if (1..=100).contains(&n) => n.to_string(),
                    _ => return Err(format!("argument {} must be 1 to 100", p.name)),
                },
                (Kind::Id, Value::String(s)) => Uuid::parse_str(s).map_err(|_| format!("argument {} must be a UUID", p.name))?.to_string(),
                (Kind::Day, Value::String(s)) => {
                    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|_| format!("argument {} must be a day YYYY-MM-DD", p.name))?;
                    s.clone()
                }
                (Kind::String, Value::String(s)) if s.chars().count() <= 100 => s.clone(),
                _ => return Err(format!("argument {} has the wrong type", p.name)),
            };
            match p.place {
                Place::Path => path = path.replace(&format!("{{{}}}", p.name), &text),
                Place::Query => query.push(format!("{}={}", p.name, encode(&text))),
            }
        }
        Ok(if query.is_empty() { path } else { format!("{path}?{}", query.join("&")) })
    }
}

/// Percent-encoding of a query value (everything but unreserved characters).
fn encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn every_tool_reads_a_fixed_endpoint_a_token_may_reach() {
        for tool in TOOLS {
            assert!(tool.path.starts_with("/api/"), "{}", tool.name);
            assert!(forga_core::personal_tokens::path_allowed(&axum::http::Method::GET, tool.path), "{} {}", tool.name, tool.path);
            for scope in tool.scopes {
                assert!(!forga_core::personal_tokens::forbidden_permission(scope), "{} {}", tool.name, scope);
            }
            assert!(!tool.de.is_empty() && !tool.en.is_empty());
        }
        let mut names: Vec<_> = TOOLS.iter().map(|t| t.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), TOOLS.len());
    }

    #[test]
    fn arguments_are_checked_and_encoded() {
        let list = by_name("list_incidents").unwrap();
        assert_eq!(list.request_target(&args(json!({}))).unwrap(), "/api/incidents/incidents");
        assert_eq!(
            list.request_target(&args(json!({ "from": "2026-01-01", "mine": true, "limit": 5 }))).unwrap(),
            "/api/incidents/incidents?from=2026-01-01&mine=true&limit=5"
        );
        assert!(list.request_target(&args(json!({ "limit": 500 }))).is_err());
        assert!(list.request_target(&args(json!({ "from": "morgen" }))).is_err());
        assert!(list.request_target(&args(json!({ "unknown": 1 }))).is_err());
        let one = by_name("get_incident").unwrap();
        assert!(one.request_target(&args(json!({}))).is_err());
        // No path injection through the identifier.
        assert!(one.request_target(&args(json!({ "id": "../core/users" }))).is_err());
        let id = "0190c0de-0000-7000-8000-000000000001";
        assert_eq!(one.request_target(&args(json!({ "id": id }))).unwrap(), format!("/api/incidents/incidents/{id}"));
        let items = by_name("list_equipment").unwrap();
        assert_eq!(items.request_target(&args(json!({ "q": "a&b=c d" }))).unwrap(), "/api/equipment/items?q=a%26b%3Dc%20d");
    }

    #[test]
    fn only_tools_within_the_scopes_are_offered() {
        let mut held = std::collections::HashMap::new();
        held.insert("training.self".to_string(), json!("brigade"));
        let offered: Vec<_> = TOOLS.iter().filter(|t| t.allowed(&held)).map(|t| t.name).collect();
        assert_eq!(offered, vec!["list_my_tasks", "get_my_training"]);
    }
}
