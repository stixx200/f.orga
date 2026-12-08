//! Describe context helpers for access reports (Nest `createDescribeContext`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Europe::Berlin;
use sqlx::{PgPool, Row};
use tokio::sync::Mutex;

use super::types::LocalizedText;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    De,
    En,
}

impl Language {
    pub fn parse(value: &str) -> Self {
        if value == "en" {
            Self::En
        } else {
            Self::De
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::De => "de",
            Self::En => "en",
        }
    }
}

/// Formats a day: `21.10.2026` (de) / `21 Oct 2026` (en).
pub fn format_report_day(day: &str, language: Language) -> String {
    let Some((year, month, date)) = parse_ymd(day) else {
        return day.to_string();
    };
    match language {
        Language::De => format!("{date:02}.{month:02}.{year}"),
        Language::En => {
            const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
            let m = MONTHS.get((month as usize).saturating_sub(1)).copied().unwrap_or("?");
            format!("{date} {m} {year}")
        }
    }
}

fn parse_ymd(day: &str) -> Option<(i32, u32, u32)> {
    let d = NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    Some((d.year(), d.month(), d.day()))
}

use chrono::{Datelike, TimeZone};

fn berlin_day_of(instant: DateTime<Utc>) -> String {
    Berlin.from_utc_datetime(&instant.naive_utc()).format("%Y-%m-%d").to_string()
}

fn berlin_time_of(instant: DateTime<Utc>) -> String {
    Berlin.from_utc_datetime(&instant.naive_utc()).format("%H:%M").to_string()
}

fn format_int_de(n: i64) -> String {
    let neg = n < 0;
    let s = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push('.');
        }
        out.push(c);
    }
    let mut digits: String = out.chars().rev().collect();
    if neg {
        digits.insert(0, '-');
    }
    digits
}

#[derive(Clone)]
struct AccountInfo {
    technical: bool,
    roles: Vec<LocalizedText>,
    token_name: Option<String>,
}

/// Formatting and resolving helpers handed to `describePerson`.
#[derive(Clone)]
pub struct DescribeContext {
    pub language: Language,
    pub as_of: DateTime<Utc>,
    pub person_id: String,
    pub person_name: String,
    pub own_user_ids: HashSet<String>,
    pool: PgPool,
    actors: Arc<Mutex<HashMap<String, String>>>,
    persons: Arc<Mutex<HashMap<String, String>>>,
}

pub fn create_describe_context(
    pool: PgPool,
    language: Language,
    as_of: DateTime<Utc>,
    person_id: String,
    person_name: String,
    own_user_ids: Vec<String>,
) -> DescribeContext {
    DescribeContext {
        language,
        as_of,
        person_id,
        person_name,
        own_user_ids: own_user_ids.into_iter().collect(),
        pool,
        actors: Arc::new(Mutex::new(HashMap::new())),
        persons: Arc::new(Mutex::new(HashMap::new())),
    }
}

impl DescribeContext {
    pub fn text(&self, value: &LocalizedText) -> String {
        value.get(self.language).to_string()
    }

    pub fn t(&self, de: &str, en: &str) -> String {
        match self.language {
            Language::De => de.to_string(),
            Language::En => en.to_string(),
        }
    }

    pub fn date(&self, value: Option<&str>) -> String {
        let Some(value) = value.filter(|v| !v.is_empty()) else {
            return "–".into();
        };
        if let Ok(instant) = DateTime::parse_from_rfc3339(value) {
            return format_report_day(&berlin_day_of(instant.with_timezone(&Utc)), self.language);
        }
        if value.len() >= 10 && &value[4..5] == "-" {
            return format_report_day(&value[..10], self.language);
        }
        "–".into()
    }

    pub fn date_time(&self, value: Option<&str>) -> String {
        let Some(value) = value.filter(|v| !v.is_empty()) else {
            return "–".into();
        };
        if let Ok(instant) = DateTime::parse_from_rfc3339(value) {
            let utc = instant.with_timezone(&Utc);
            return format!("{} {}", format_report_day(&berlin_day_of(utc), self.language), berlin_time_of(utc));
        }
        if value.len() == 10 {
            return format_report_day(value, self.language);
        }
        "–".into()
    }

    pub fn date_of(&self, instant: DateTime<Utc>) -> String {
        format_report_day(&berlin_day_of(instant), self.language)
    }

    pub fn date_time_of(&self, instant: DateTime<Utc>) -> String {
        format!("{} {}", format_report_day(&berlin_day_of(instant), self.language), berlin_time_of(instant))
    }

    pub fn time(&self, value: Option<&str>) -> String {
        let Some(value) = value.filter(|v| !v.is_empty()) else {
            return "–".into();
        };
        if let Ok(instant) = DateTime::parse_from_rfc3339(value) {
            return berlin_time_of(instant.with_timezone(&Utc));
        }
        "–".into()
    }

    pub fn time_of(&self, instant: DateTime<Utc>) -> String {
        berlin_time_of(instant)
    }

    /// EUR amount: `12,50 €` (de) / `€12.50` (en); empty for missing values.
    pub fn money(&self, amount: Option<f64>) -> String {
        let Some(amount) = amount.filter(|n| n.is_finite()) else {
            return "–".into();
        };
        let cents = (amount * 100.0).round() as i64;
        let neg = cents < 0;
        let abs = cents.unsigned_abs();
        let whole = abs / 100;
        let frac = abs % 100;
        let body = match self.language {
            Language::De => format!("{whole},{frac:02}\u{00a0}€"),
            Language::En => format!("€{whole}.{frac:02}"),
        };
        if neg {
            format!("-{body}")
        } else {
            body
        }
    }

    pub fn number(&self, value: f64, fraction_digits: Option<usize>) -> String {
        match fraction_digits {
            None => {
                let rounded = value.round() as i64;
                match self.language {
                    Language::De => format_int_de(rounded),
                    Language::En => rounded.to_string(),
                }
            }
            Some(digits) => {
                let factor = 10f64.powi(digits as i32);
                let scaled = (value * factor).round() / factor;
                let s = format!("{scaled:.digits$}");
                match self.language {
                    Language::De => s.replace('.', ","),
                    Language::En => s,
                }
            }
        }
    }

    pub fn yes_no(&self, value: Option<bool>) -> String {
        match value {
            None => "–".into(),
            Some(true) => self.t("ja", "yes"),
            Some(false) => self.t("nein", "no"),
        }
    }

    pub fn iban(&self, value: Option<&str>) -> String {
        let compact = value.unwrap_or("").replace(char::is_whitespace, "");
        if compact.is_empty() {
            return "–".into();
        }
        let suffix = &compact[compact.len().saturating_sub(4)..];
        self.t(&format!("IBAN endet auf {suffix}"), &format!("IBAN ending in {suffix}"))
    }

    pub fn value(&self, value: Option<&str>) -> String {
        match value {
            Some(v) if !v.is_empty() => v.to_string(),
            _ => "–".into(),
        }
    }

    async fn load_account(&self, user_id: &str) -> Option<AccountInfo> {
        let user = sqlx::query(
            r#"select id, technical, display_name from core."user" where id::text = $1"#,
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .ok()??;
        let technical: bool = user.get("technical");
        let roles = sqlx::query(
            r#"select r.name from core.role_assignment a
               join core.role r on r.id = a.role_id
               where a.user_id::text = $1
               order by r.name->>'de'"#,
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .ok()
        .unwrap_or_default();
        let role_texts = roles
            .into_iter()
            .filter_map(|r| {
                let name: serde_json::Value = r.get("name");
                Some(LocalizedText::new(
                    name.get("de")?.as_str()?.to_string(),
                    name.get("en").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                ))
            })
            .collect();
        let token_name = if technical {
            sqlx::query_scalar::<_, String>(
                r#"select name from core.api_token where user_id::text = $1 order by created_at asc limit 1"#,
            )
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await
            .ok()
            .flatten()
            .or_else(|| Some(user.get::<String, _>("display_name")))
        } else {
            None
        };
        Some(AccountInfo { technical, roles: role_texts, token_name })
    }

    fn function_of(&self, account: Option<&AccountInfo>) -> String {
        let Some(account) = account else {
            return self.t("Benutzer der Feuerwehr", "user of the brigade");
        };
        let mut roles: Vec<String> = account.roles.iter().map(|r| self.text(r)).collect();
        roles.sort();
        roles.dedup();
        if roles.is_empty() {
            self.t("Benutzer der Feuerwehr", "user of the brigade")
        } else {
            roles.join(", ")
        }
    }

    /// Who did something: „Sie selbst“ for the person, otherwise the function (roles), never a name of someone else.
    pub async fn actor(&self, user_id: Option<&str>) -> String {
        let Some(user_id) = user_id.filter(|id| !id.is_empty()) else {
            return self.t("automatisch (System)", "automatically (system)");
        };
        if self.own_user_ids.contains(user_id) {
            return self.t("Sie selbst", "you");
        }
        {
            let cache = self.actors.lock().await;
            if let Some(cached) = cache.get(user_id) {
                return cached.clone();
            }
        }
        let account = self.load_account(user_id).await;
        let label = if account.as_ref().is_some_and(|a| a.technical) {
            match account.as_ref().and_then(|a| a.token_name.as_deref()) {
                Some(name) => self.t(&format!("Schnittstelle „{name}“"), &format!("interface \"{name}\"")),
                None => self.t("Schnittstelle", "interface"),
            }
        } else {
            self.function_of(account.as_ref())
        };
        self.actors.lock().await.insert(user_id.to_string(), label.clone());
        label
    }

    /// Another person as function (roles of their account) or „andere Person“; the person itself by name.
    pub async fn person(&self, other_id: Option<&str>) -> String {
        let Some(other_id) = other_id.filter(|id| !id.is_empty()) else {
            return "–".into();
        };
        if other_id == self.person_id {
            return self.person_name.clone();
        }
        {
            let cache = self.persons.lock().await;
            if let Some(cached) = cache.get(other_id) {
                return cached.clone();
            }
        }
        let account = sqlx::query_scalar::<_, String>(
            r#"select id::text from core."user" where person_id = $1 and active = true limit 1"#,
        )
        .bind(other_id)
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten();
        let label = match account {
            Some(user_id) => {
                let info = self.load_account(&user_id).await;
                self.function_of(info.as_ref())
            }
            None => self.t("andere Person", "another person"),
        };
        self.persons.lock().await.insert(other_id.to_string(), label.clone());
        label
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;
    use std::time::Duration;

    /// A context whose database is unreachable: lookups of other accounts fall back to the generic texts.
    fn ctx(language: Language) -> DescribeContext {
        let pool = PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        create_describe_context(pool, language, Utc::now(), "p".into(), "Erika Beispiel".into(), vec!["u".into()])
    }

    fn instant(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text).unwrap().with_timezone(&Utc)
    }

    #[tokio::test]
    async fn formats_dates_money_booleans_and_bank_accounts_per_language() {
        let de = ctx(Language::De);
        assert_eq!(de.date(Some("2026-10-21")), "21.10.2026");
        assert_eq!(de.date_of(instant("2026-10-21T22:30:00Z")), "22.10.2026");
        assert_eq!(de.date_time_of(instant("2026-10-21T11:05:00Z")), "21.10.2026 13:05");
        assert_eq!(de.money(Some(12.5)), "12,50\u{00a0}€");
        assert_eq!(de.yes_no(Some(true)), "ja");
        assert_eq!(de.iban(Some("DE02 1203 0000 0000 2020 51")), "IBAN endet auf 2051");
        assert_eq!(de.value(Some("")), "–");
        let en = ctx(Language::En);
        assert_eq!(en.date(Some("2026-10-21")), "21 Oct 2026");
        assert_eq!(en.yes_no(Some(false)), "no");
        assert_eq!(en.money(Some(12.5)), "€12.50");
    }

    #[tokio::test]
    async fn names_the_person_itself_own_changes_as_you_and_nobody_else_by_name() {
        let de = ctx(Language::De);
        assert_eq!(de.person(Some("p")).await, "Erika Beispiel");
        assert_eq!(de.person(Some("q")).await, "andere Person");
        assert_eq!(de.actor(Some("u")).await, "Sie selbst");
        assert_eq!(de.actor(None).await, "automatisch (System)");
    }
}
