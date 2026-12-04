//! Shared person-data DTOs (Nest `PersonDataSection`, `ErasureArea`, anonymise context).

use serde::Serialize;
use serde_json::json;

/// Replaces names of anonymised persons in other records; reads the same in every language.
pub const ANONYMIZED_NAME: &str = "N. N.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalizedText {
    pub de: String,
    pub en: String,
}

impl LocalizedText {
    pub fn new(de: impl Into<String>, en: impl Into<String>) -> Self {
        Self { de: de.into(), en: en.into() }
    }

    pub fn get(&self, language: super::Language) -> &str {
        match language {
            super::Language::De => &self.de,
            super::Language::En => &self.en,
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        json!({ "de": self.de, "en": self.en })
    }
}

#[derive(Debug, Clone)]
pub struct PersonName {
    pub id: String,
    pub first_name: String,
    pub last_name: String,
}

#[derive(Debug, Clone)]
pub struct AnonymizeContext {
    pub names: Vec<String>,
    pub persons: Vec<PersonName>,
    pub user_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ErasureOutcome {
    Delete,
    Anonymize,
    Keep,
}

impl ErasureOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delete => "delete",
            Self::Anonymize => "anonymize",
            Self::Keep => "keep",
        }
    }
}

/// One row of the erasure check as a module reports it; `identity`: erasing it removes the person's name.
#[derive(Debug, Clone)]
pub struct ErasureAreaInput {
    pub key: String,
    pub title: LocalizedText,
    pub data: LocalizedText,
    pub count: i64,
    pub outcome: ErasureOutcome,
    pub keep_until: Option<String>,
    pub reason: Option<LocalizedText>,
    pub identity: bool,
}

impl ErasureAreaInput {
    pub fn into_area(self, module: &str) -> ErasureArea {
        ErasureArea {
            key: self.key,
            module: module.to_string(),
            title: self.title,
            data: self.data,
            count: self.count,
            outcome: self.outcome,
            keep_until: self.keep_until,
            reason: self.reason,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErasureArea {
    pub key: String,
    pub module: String,
    pub title: LocalizedText,
    pub data: LocalizedText,
    pub count: i64,
    pub outcome: ErasureOutcome,
    pub keep_until: Option<String>,
    pub reason: Option<LocalizedText>,
}

impl ErasureArea {
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "key": self.key,
            "module": self.module,
            "title": self.title.to_json(),
            "data": self.data.to_json(),
            "count": self.count,
            "outcome": self.outcome.as_str(),
            "keepUntil": self.keep_until,
            "reason": self.reason.as_ref().map(LocalizedText::to_json),
        })
    }
}

#[derive(Debug, Clone)]
pub enum PersonDataBlock {
    Fields {
        title: Option<String>,
        rows: Vec<(String, String)>,
    },
    Table {
        title: Option<String>,
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
        summary: Vec<String>,
    },
    Text {
        title: Option<String>,
        text: String,
    },
}

#[derive(Debug, Clone)]
pub struct PersonDataRecords {
    pub entity: String,
    pub ids: Vec<String>,
    pub label: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PersonDataSection {
    pub key: String,
    pub title: String,
    pub activity: String,
    pub categories: Vec<String>,
    pub health: bool,
    pub blocks: Vec<PersonDataBlock>,
    pub records: Vec<PersonDataRecords>,
    pub labels: Vec<(String, String)>,
}
