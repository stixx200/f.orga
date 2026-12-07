//! Backup processor + technical measures for the processing register (Nest `backup.module` onModuleInit).

use chrono::{DateTime, Utc};
use forga_core::crypto::server_key;
use forga_core::register_meta::{self, MeasureContext};
use serde_json::{json, Value};
use crate::write::{backup_root, load_settings, settings_saved};

pub fn register() {
    register_meta::register_processors("backup", |pool| async move {
        if backup_root().is_none() || !settings_saved(&pool).await.unwrap_or(false) {
            return Ok(vec![]);
        }
        let loaded = load_settings(&pool).await.map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
        // Nest: root (without a trailing slash) and target folder.
        let root = backup_root().unwrap_or_default();
        let target = format!("{}/{}", root.trim_end_matches('/'), loaded.target_path());
        let encrypted = loaded.encryption();
        Ok(vec![json!({
            "id": "processor:backup",
            "name": {
                "de": format!("Sicherungsziel {target} ({}; Datenträger bzw. NAS, ggf. Dienstleister)", if encrypted { "verschlüsselt" } else { "unverschlüsselt" }),
                "en": format!("Backup target {target} ({}; disk or NAS, possibly a service provider)", if encrypted { "encrypted" } else { "unencrypted" }),
            },
            "note": "",
            "source": "processor",
        })])
    });
    register_meta::register_measures("backup", |pool, _ctx: MeasureContext| async move {
        let title = json!({ "de": "Datensicherung", "en": "Backup" });
        if backup_root().is_none() || !settings_saved(&pool).await.unwrap_or(false) {
            return Ok(vec![json!({
                "key": "backup.state",
                "title": title,
                "value": { "de": "nicht eingerichtet", "en": "not set up" },
                "tone": "warning",
            })]);
        }
        let loaded = load_settings(&pool).await.map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
        let passphrase_set = loaded
            .stored
            .get("passphraseEncrypted")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let passphrase_ok = passphrase_set
            && server_key(std::env::var("FORGA_SECRET_KEY").ok().as_deref()).is_some();
        let encrypted = loaded.encryption() && passphrase_ok;
        let mode = loaded.schedule_mode();
        let time = loaded.schedule_time();
        let when = match mode {
            "off" => json!({ "de": "nur von Hand", "en": "manual only" }),
            "weekdays" => json!({
                "de": format!("werktags {time}"),
                "en": format!("weekdays {time}"),
            }),
            _ => json!({
                "de": format!("täglich {time}"),
                "en": format!("daily {time}"),
            }),
        };
        let last: Option<DateTime<Utc>> = sqlx::query_scalar(
            r#"select started_at from backup.run
               where status in ('ok', 'missing') and trigger in ('scheduled', 'manual', 'safety')
                 and deleted_at is null
               order by started_at desc limit 1"#,
        )
        .fetch_optional(&pool)
        .await?;
        let last_day = last.map(|t| t.format("%Y-%m-%d").to_string());
        let stale_hours = loaded.settings["notify"]["staleHours"].as_i64().unwrap_or(36);
        let stale = match last {
            Some(at) => (Utc::now() - at).num_hours() >= stale_hours,
            None => true,
        };
        Ok(vec![json!({
            "key": "backup.state",
            "title": title,
            "value": {
                "de": format!(
                    "eingerichtet, {}; verschlüsselt (AES-256-GCM): {}; letzte erfolgreiche Sicherung: {}",
                    when.get("de").and_then(Value::as_str).unwrap_or(""),
                    if encrypted { "ja" } else { "nein" },
                    last_day.as_deref().unwrap_or("keine")
                ),
                "en": format!(
                    "set up, {}; encrypted (AES-256-GCM): {}; latest successful backup: {}",
                    when.get("en").and_then(Value::as_str).unwrap_or(""),
                    if encrypted { "yes" } else { "no" },
                    last_day.as_deref().unwrap_or("none")
                ),
            },
            "tone": if encrypted && !stale { "ok" } else { "warning" },
        })])
    });
}
