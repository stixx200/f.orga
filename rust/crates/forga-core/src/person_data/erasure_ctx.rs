//! Erasure context with retention holds (Nest `ErasureContext` / `ErasureService.context`).

use std::collections::HashMap;
use std::sync::Arc;

use sqlx::PgPool;

use super::types::{ErasureArea, LocalizedText};
use crate::retention::{self, add_years, Rule};
use crate::validate::berlin_today;

#[derive(Debug, Clone)]
pub struct RetentionHold {
    pub until: Option<String>,
    pub reason: LocalizedText,
}

#[derive(Debug, Clone)]
struct PeriodDef {
    name: LocalizedText,
    event: LocalizedText,
    default_years: Option<i64>,
}

/// Periods the erasure check asks for (definitions + settings years).
fn period_defs() -> HashMap<&'static str, PeriodDef> {
    let mut m = HashMap::new();
    m.insert(
        "masterdata.person-core",
        PeriodDef {
            name: LocalizedText::new("Grunddaten Ausgeschiedener", "Basic data of former members"),
            event: LocalizedText::new("Austritt", "Leaving"),
            default_years: None,
        },
    );
    m.insert(
        "masterdata.person-file",
        PeriodDef {
            name: LocalizedText::new("Personalakte Ausgeschiedener", "Personnel file of former members"),
            event: LocalizedText::new("Austritt", "Leaving"),
            default_years: None,
        },
    );
    m.insert(
        "core.audit",
        PeriodDef {
            name: LocalizedText::new("Audit-Log", "Audit log"),
            event: LocalizedText::new("Eintrag", "Entry"),
            default_years: Some(2),
        },
    );
    m.insert(
        "privacy.access-log",
        PeriodDef {
            name: LocalizedText::new("Leseprotokoll", "Read log"),
            event: LocalizedText::new("Tag des Zugriffs", "Day of the access"),
            default_years: Some(1),
        },
    );
    m.insert(
        "compensation.runs",
        PeriodDef {
            name: LocalizedText::new("Auszahlungsläufe der Entschädigung", "Compensation payout runs"),
            event: LocalizedText::new("Auszahlung", "Payout"),
            default_years: None,
        },
    );
    m.insert(
        "equipment.retired",
        PeriodDef {
            name: LocalizedText::new("Ausgesonderte Geräte", "Retired equipment"),
            event: LocalizedText::new("Aussonderung", "Retirement"),
            default_years: None,
        },
    );
    m
}

fn years_label(n: i64) -> LocalizedText {
    if n == 1 {
        LocalizedText::new("1 Jahr", "1 year")
    } else {
        LocalizedText::new(format!("{n} Jahre"), format!("{n} years"))
    }
}

#[derive(Clone)]
pub struct ErasureContext {
    pub today: String,
    rules: Arc<HashMap<String, Rule>>,
}

impl ErasureContext {
    /// Nest `retain(category, since)`: `None` if the period is over (area may be erased).
    pub fn retain(&self, category: &str, since: Option<&str>) -> Option<RetentionHold> {
        let def = period_defs().get(category)?.clone();
        let years = self
            .rules
            .get(category)
            .and_then(|r| r.years)
            .or(def.default_years);
        if since.is_none() {
            return Some(RetentionHold {
                until: None,
                reason: LocalizedText::new(
                    format!("{}: Frist beginnt mit {}", def.name.de, def.event.de),
                    format!("{}: period starts with {}", def.name.en, def.event.en),
                ),
            });
        }
        let since = since.unwrap();
        let Some(years) = years else {
            return Some(RetentionHold {
                until: None,
                reason: LocalizedText::new(
                    format!("{}: keine Frist festgelegt", def.name.de),
                    format!("{}: no period set", def.name.en),
                ),
            });
        };
        let until = add_years(&since[..since.len().min(10)], years)?;
        if until <= self.today {
            return None;
        }
        let length = years_label(years);
        Some(RetentionHold {
            until: Some(until),
            reason: LocalizedText::new(
                format!("{}: {} nach {}", def.name.de, length.de, def.event.de),
                format!("{}: {} after {}", def.name.en, length.en, def.event.en),
            ),
        })
    }
}

/// Builds the erasure context from settings `retention` (Nest `ErasureService.context`).
pub async fn erasure_context(pool: &PgPool) -> Result<ErasureContext, sqlx::Error> {
    let section = sqlx::query_scalar::<_, serde_json::Value>("select value from core.setting where section = 'retention'")
        .fetch_optional(pool)
        .await?;
    let rules = retention::parse_rules(section.as_ref());
    Ok(ErasureContext {
        today: berlin_today(),
        rules: Arc::new(rules),
    })
}

/// Latest end of the kept areas; `null` if one has no end yet (or nothing is kept).
pub fn restriction_end(areas: &[ErasureArea]) -> Option<String> {
    let kept: Vec<_> = areas.iter().filter(|a| a.outcome == super::types::ErasureOutcome::Keep).collect();
    if kept.is_empty() || kept.iter().any(|a| a.keep_until.is_none()) {
        return None;
    }
    kept.iter().filter_map(|a| a.keep_until.clone()).max()
}
