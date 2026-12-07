//! Column suggestions matching Nest `ImportRegistry.suggest`.

use serde_json::Value;

use crate::import_normalize::normalize_heading;

/// Suggests a header column for every profile field (aliases, DE/EN label, key).
pub fn suggest_mapping(profile: &Value, headers: &[String]) -> Value {
    let by_normalized: std::collections::HashMap<String, String> = headers
        .iter()
        .map(|h| (normalize_heading(h), h.clone()))
        .collect();
    let fields = profile
        .get("fields")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = serde_json::Map::new();
    for field in fields {
        let key = field
            .get("key")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut candidates: Vec<String> = field
            .get("aliases")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|a| a.as_str().map(str::to_string))
            .collect();
        if let Some(de) = field.pointer("/label/de").and_then(|v| v.as_str()) {
            candidates.push(de.to_string());
        }
        if let Some(en) = field.pointer("/label/en").and_then(|v| v.as_str()) {
            candidates.push(en.to_string());
        }
        candidates.push(key.clone());
        let matched = candidates
            .into_iter()
            .map(|c| normalize_heading(&c))
            .find_map(|c| by_normalized.get(&c).cloned());
        out.insert(key, matched.map(Value::String).unwrap_or(Value::Null));
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_german_alias() {
        let profile = json!({
            "fields": [{
                "key": "personnelNumber",
                "label": {"de": "Personalnummer", "en": "Personnel number"},
                "aliases": ["Pers.-Nr.", "PersNr"]
            }]
        });
        let mapping = suggest_mapping(&profile, &["Pers.-Nr.".into(), "Name".into()]);
        assert_eq!(
            mapping.get("personnelNumber").and_then(|v| v.as_str()),
            Some("Pers.-Nr.")
        );
    }
}
