//! Cost-recovery settings (`cost-recovery.general`) as Nest `CostRecoverySettings` defaults them.

use forga_core::error::ApiResult;
use serde_json::{json, Value};
use sqlx::PgPool;

use crate::calculation::round2;

const DEFAULT_REASONING: &str =
    "Die Feuerwehr wurde am {date} zu einem Einsatz in {location} gerufen. Der Einsatz ist nach {basis} kostenersatzpflichtig.";
const DEFAULT_REMINDER_TEXT: &str =
    "Mit dem Kostenbescheid {number} vom {issuedOn} wurden Kosten von {total} festgesetzt, fällig am {dueOn}. Bis heute ist ein Betrag von {open} offen. Bitte überweisen Sie den offenen Betrag bis zum {newDueOn}. Sollten Sie inzwischen gezahlt haben, betrachten Sie dieses Schreiben bitte als gegenstandslos.";

#[derive(Debug, Clone)]
pub struct Offense {
    pub key: String,
    pub name_de: String,
    pub name_en: String,
    pub legal_basis: String,
}

#[derive(Debug, Clone)]
pub struct RateEntry {
    pub key: String,
    pub valid_from: String,
    pub amount: f64,
}

#[derive(Debug, Clone)]
pub struct Material {
    pub key: String,
    pub name: String,
    pub unit: String,
    pub price: f64,
}

#[derive(Debug, Clone)]
pub struct ReminderSettings {
    pub title: String,
    pub text: String,
    pub days: i64,
}

#[derive(Debug, Clone)]
pub struct HandoverSettings {
    pub format: String,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub offenses: Vec<Offense>,
    pub vehicle_rates: Vec<RateEntry>,
    pub personnel_rates: Vec<RateEntry>,
    pub materials: Vec<Material>,
    pub rounding: String,
    pub vehicle_rounding: Option<String>,
    pub charge_standby: bool,
    pub guests: String,
    pub authority: String,
    pub authority_address: String,
    pub statute: String,
    pub default_legal_basis: String,
    pub regulation: String,
    pub joint_liability: String,
    pub bank_account: String,
    pub budget_account: String,
    pub due_days: i64,
    pub cash_reference_required: bool,
    pub four_eyes: bool,
    pub handover: HandoverSettings,
    pub signer: String,
    pub reasoning: String,
    pub remedy: String,
    pub reminder: ReminderSettings,
}

impl Config {
    pub fn missing_configuration(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.offenses.is_empty() {
            missing.push("offenses");
        }
        if self.default_legal_basis.trim().is_empty() {
            missing.push("defaultLegalBasis");
        }
        if self.regulation.trim().is_empty() {
            missing.push("regulation");
        }
        if self.remedy.trim().is_empty() {
            missing.push("remedy");
        }
        missing
    }

    pub fn personnel_rate_on(&self, kind: &str, date: &str) -> Option<f64> {
        latest_amount(&self.personnel_rates, kind, date)
    }

    pub fn vehicle_rate_on(&self, category: &str, date: &str) -> Option<f64> {
        latest_amount(&self.vehicle_rates, category, date)
    }

    pub fn vehicle_rounding(&self) -> &str {
        self.vehicle_rounding.as_deref().unwrap_or(&self.rounding)
    }

    pub fn offense(&self, key: &str) -> Option<&Offense> {
        self.offenses.iter().find(|o| o.key == key)
    }
}

fn latest_amount(rates: &[RateEntry], key: &str, date: &str) -> Option<f64> {
    rates
        .iter()
        .filter(|r| r.key == key && r.valid_from.as_str() <= date)
        .max_by(|a, b| a.valid_from.cmp(&b.valid_from))
        .map(|r| r.amount)
}

fn text_of(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn money_of(value: &Value, key: &str) -> f64 {
    value
        .get(key)
        .and_then(Value::as_f64)
        .map(round2)
        .unwrap_or(0.0)
}

pub async fn load_config(pool: &PgPool) -> ApiResult<Config> {
    let value: Option<Value> =
        sqlx::query_scalar(r#"select value from core.setting where section = 'cost-recovery.general'"#)
            .fetch_optional(pool)
            .await?;
    Ok(parse_config(value.unwrap_or_else(|| json!({}))))
}

pub fn parse_config(value: Value) -> Config {
    let offenses = value
        .get("offenses")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|o| {
                    let key = o.get("key").and_then(Value::as_str)?.to_string();
                    Some(Offense {
                        name_de: o
                            .get("name")
                            .and_then(|n| n.get("de"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        name_en: o
                            .get("name")
                            .and_then(|n| n.get("en"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        legal_basis: text_of(o, "legalBasis"),
                        key,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let vehicle_rates = value
        .get("vehicleRates")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|r| {
                    Some(RateEntry {
                        key: r.get("category").and_then(Value::as_str)?.to_string(),
                        valid_from: text_of(r, "validFrom"),
                        amount: money_of(r, "amount"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let personnel_rates = value
        .get("personnelRates")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|r| {
                    Some(RateEntry {
                        key: r.get("kind").and_then(Value::as_str)?.to_string(),
                        valid_from: text_of(r, "validFrom"),
                        amount: money_of(r, "amount"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let materials = value
        .get("materials")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|m| {
                    Some(Material {
                        key: m.get("key").and_then(Value::as_str)?.to_string(),
                        name: text_of(m, "name"),
                        unit: {
                            let unit = text_of(m, "unit");
                            if unit.is_empty() {
                                "Stück".into()
                            } else {
                                unit
                            }
                        },
                        price: money_of(m, "price"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let handover = value.get("handover").cloned().unwrap_or_else(|| json!({}));
    let reminder = value.get("reminder").cloned().unwrap_or_else(|| json!({}));
    let columns = handover
        .get("columns")
        .and_then(Value::as_array)
        .map(|cols| {
            cols.iter()
                .filter_map(|c| c.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| {
            vec![
                "number".into(),
                "cashReference".into(),
                "debtors".into(),
                "address".into(),
                "amount".into(),
                "dueOn".into(),
                "budgetAccount".into(),
                "incident".into(),
            ]
        });

    Config {
        offenses,
        vehicle_rates,
        personnel_rates,
        materials,
        rounding: {
            let r = text_of(&value, "rounding");
            if r.is_empty() {
                "half-then-hour".into()
            } else {
                r
            }
        },
        vehicle_rounding: value
            .get("vehicleRounding")
            .and_then(|v| if v.is_null() { None } else { v.as_str().map(str::to_string) }),
        charge_standby: value.get("chargeStandby").and_then(Value::as_bool).unwrap_or(false),
        guests: {
            let g = text_of(&value, "guests");
            if g.is_empty() {
                "none".into()
            } else {
                g
            }
        },
        authority: text_of(&value, "authority"),
        authority_address: text_of(&value, "authorityAddress"),
        statute: text_of(&value, "statute"),
        default_legal_basis: text_of(&value, "defaultLegalBasis"),
        regulation: text_of(&value, "regulation"),
        joint_liability: text_of(&value, "jointLiability"),
        bank_account: text_of(&value, "bankAccount"),
        budget_account: text_of(&value, "budgetAccount"),
        due_days: value.get("dueDays").and_then(Value::as_i64).unwrap_or(30),
        cash_reference_required: value
            .get("cashReferenceRequired")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        four_eyes: value.get("fourEyes").and_then(Value::as_bool).unwrap_or(false),
        handover: HandoverSettings {
            format: {
                let f = text_of(&handover, "format");
                if f.is_empty() {
                    "xlsx".into()
                } else {
                    f
                }
            },
            columns,
        },
        signer: text_of(&value, "signer"),
        reasoning: {
            let r = text_of(&value, "reasoning");
            if r.is_empty() {
                DEFAULT_REASONING.into()
            } else {
                r
            }
        },
        remedy: text_of(&value, "remedy"),
        reminder: ReminderSettings {
            title: {
                let t = text_of(&reminder, "title");
                if t.is_empty() {
                    "Zahlungserinnerung".into()
                } else {
                    t
                }
            },
            text: {
                let t = text_of(&reminder, "text");
                if t.is_empty() {
                    DEFAULT_REMINDER_TEXT.into()
                } else {
                    t
                }
            },
            days: reminder.get("days").and_then(Value::as_i64).unwrap_or(14),
        },
    }
}
