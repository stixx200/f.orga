//! Settings change listeners (Nest `SettingsService.onChange`): e.g. privacy notice republish when
//! `brigade` / `privacy.contacts` / `privacy.texts` change.
//!
//! Write-only SMTP/OIDC secrets are stored encrypted (`enc:` + AES-GCM) when `FORGA_SECRET_KEY` is set
//! (Nest `ENCRYPTED_SETTING_FIELDS` / `SettingsService.set` + bootstrap re-encrypt).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, RwLock};

use serde_json::{json, Value};
use sqlx::PgPool;
use tracing::info;

use crate::crypto::{decrypt_secret, encrypt_secret, server_key};
use crate::error::ApiResult;
use crate::history::{self, HistoryActor, HistoryEntry};

const ENCRYPTED_PREFIX: &str = "enc:";

/// Nest `ENCRYPTED_SETTING_FIELDS` — write-only fields stored with `FORGA_SECRET_KEY`.
pub fn encrypted_fields(section: &str) -> &'static [&'static str] {
    match section {
        "smtp" => &["password"],
        "oidc" => &["clientSecret"],
        "directory" => &["bindPassword"],
        _ => &[],
    }
}

/// Nest `SecretState`: how a write-only field is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretState {
    Encrypted,
    Plain,
    Unreadable,
    None,
}

/// Nest `SettingsService.secretState` (technical measures of the register).
pub async fn secret_state(
    pool: &PgPool,
    section: &str,
    field: &str,
    secret_key: Option<&str>,
) -> Result<SecretState, sqlx::Error> {
    let stored: Option<Value> = sqlx::query_scalar("select value from core.setting where section = $1")
        .bind(section)
        .fetch_optional(pool)
        .await?;
    let Some(Value::Object(obj)) = stored else {
        return Ok(SecretState::None);
    };
    let Some(raw) = obj.get(field).and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return Ok(SecretState::None);
    };
    if let Some(payload) = raw.strip_prefix(ENCRYPTED_PREFIX) {
        let readable = server_key(secret_key)
            .and_then(|key| decrypt_secret(payload, &key))
            .is_some();
        return Ok(if readable {
            SecretState::Encrypted
        } else {
            SecretState::Unreadable
        });
    }
    Ok(SecretState::Plain)
}

/// Nest `onApplicationBootstrap`: encrypt plain SMTP/OIDC secrets without history.
pub async fn encrypt_plain_secrets_on_bootstrap(pool: &PgPool, secret_key: Option<&str>) -> ApiResult<()> {
    let Some(key) = server_key(secret_key) else {
        return Ok(());
    };
    for (section, fields) in [("smtp", encrypted_fields("smtp")), ("oidc", encrypted_fields("oidc")), ("directory", encrypted_fields("directory"))] {
        let stored: Option<Value> = sqlx::query_scalar("select value from core.setting where section = $1")
            .bind(section)
            .fetch_optional(pool)
            .await?;
        let Some(Value::Object(mut obj)) = stored else {
            continue;
        };
        let mut plain_fields = Vec::new();
        for field in fields {
            let Some(raw) = obj.get(*field).and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            if raw.starts_with(ENCRYPTED_PREFIX) {
                continue;
            }
            let Some(encrypted) = encrypt_secret(raw, &key) else {
                continue;
            };
            obj.insert((*field).to_string(), Value::String(format!("{ENCRYPTED_PREFIX}{encrypted}")));
            plain_fields.push(*field);
        }
        if plain_fields.is_empty() {
            continue;
        }
        let value = Value::Object(obj);
        sqlx::query("update core.setting set value = $2 where section = $1")
            .bind(section)
            .bind(&value)
            .execute(pool)
            .await?;
        info!(
            "Encrypted the stored {} of the settings section {}.",
            plain_fields.join(", "),
            section
        );
    }
    Ok(())
}

fn encrypt_value_fields(section: &str, value: &mut Value, secret_key: Option<&str>) {
    let Some(key) = server_key(secret_key) else {
        return;
    };
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    for field in encrypted_fields(section) {
        let Some(plain) = obj.get(*field).and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        if plain.starts_with(ENCRYPTED_PREFIX) {
            continue;
        }
        if let Some(encrypted) = encrypt_secret(plain, &key) {
            obj.insert((*field).to_string(), Value::String(format!("{ENCRYPTED_PREFIX}{encrypted}")));
        }
    }
}

/// Nest `SECRET_SETTING_FIELDS` — write-only keys never leave the server (responses / history).
fn secret_fields(section: &str) -> &'static [&'static str] {
    match section {
        "smtp" => &["password"],
        "oidc" => &["clientSecret"],
        // The password of the service account of the directory (Active Directory): never in the history either.
        "directory" => &["bindPassword"],
        "backup.general" => &["passphraseEncrypted"],
        _ => &[],
    }
}

/// Nest `withoutSecrets`: mask secret setting fields as `••••••` before history write.
pub(crate) fn without_secrets(section: &str, value: &Value) -> Value {
    let secrets = secret_fields(section);
    if secrets.is_empty() {
        return value.clone();
    }
    let Some(obj) = value.as_object() else {
        return value.clone();
    };
    Value::Object(
        obj.iter()
            .map(|(key, v)| {
                let masked = secrets.contains(&key.as_str()) && !v.is_null() && v != &json!("");
                (
                    key.clone(),
                    if masked {
                        Value::String("••••••".into())
                    } else {
                        v.clone()
                    },
                )
            })
            .collect(),
    )
}

type BoxFut = Pin<Box<dyn Future<Output = ()> + Send>>;
type Listener = Arc<dyn Fn(PgPool, String) -> BoxFut + Send + Sync>;

fn listeners() -> &'static RwLock<Vec<(Vec<&'static str>, Listener)>> {
    static L: OnceLock<RwLock<Vec<(Vec<&'static str>, Listener)>>> = OnceLock::new();
    L.get_or_init(Default::default)
}

/// Nest `SettingsService.onChange(sections, listener)`.
pub fn on_change<F, Fut>(sections: &'static [&'static str], f: F)
where
    F: Fn(PgPool, String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    listeners().write().expect("settings listeners").push((
        sections.to_vec(),
        Arc::new(move |pool, section| Box::pin(f(pool, section))),
    ));
}

pub(crate) async fn notify(pool: &PgPool, section: &str) {
    let matched: Vec<Listener> = listeners()
        .read()
        .expect("settings listeners")
        .iter()
        .filter(|(sections, _)| sections.iter().any(|s| *s == section))
        .map(|(_, l)| l.clone())
        .collect();
    for listener in matched {
        listener(pool.clone(), section.to_string()).await;
    }
}

/// Writes a settings section like Nest `SettingsService.set` (history + listeners). Secret fields keep
/// their stored value when the new value is empty; SMTP/OIDC secrets are encrypted when a server key is set.
pub async fn set_section(
    pool: &PgPool,
    actor: &HistoryActor,
    section: &str,
    mut value: Value,
    secret_fields: &[&str],
    secret_key: Option<&str>,
) -> ApiResult<()> {
    let mut tx = pool.begin().await?;
    let before: Option<Value> = sqlx::query_scalar("select value from core.setting where section = $1 for update")
        .bind(section)
        .fetch_optional(&mut *tx)
        .await?;
    if let Some(next) = value.as_object_mut() {
        if let Some(Value::Object(old)) = before.as_ref() {
            for field in secret_fields {
                let empty = next
                    .get(*field)
                    .and_then(Value::as_str)
                    .map(|s| s.is_empty())
                    .unwrap_or(true);
                if empty {
                    if let Some(stored) = old.get(*field) {
                        next.insert((*field).to_string(), stored.clone());
                    }
                }
            }
        }
    }
    encrypt_value_fields(section, &mut value, secret_key);
    let changes = match &before {
        None => {
            sqlx::query("insert into core.setting (section, value, version) values ($1, $2, 1)")
                .bind(section)
                .bind(&value)
                .execute(&mut *tx)
                .await?;
            Some(json!({
                "value": {
                    "old": Value::Null,
                    "new": without_secrets(section, &value),
                }
            }))
        }
        Some(old) if old == &value => None,
        Some(old) => {
            sqlx::query("update core.setting set value = $2, version = version + 1 where section = $1")
                .bind(section)
                .bind(&value)
                .execute(&mut *tx)
                .await?;
            Some(json!({
                "value": {
                    "old": without_secrets(section, old),
                    "new": without_secrets(section, &value),
                }
            }))
        }
    };
    let changed = changes.is_some();
    if let Some(changes) = changes {
        history::record_history(
            &mut tx,
            actor,
            HistoryEntry {
                entity: "core.setting",
                entity_id: section.to_string(),
                parent: None,
                action: if before.is_none() {
                    history::CREATED
                } else {
                    history::UPDATED
                },
                changes,
            },
        )
        .await?;
    }
    tx.commit().await?;
    if changed {
        notify(pool, section).await;
    }
    Ok(())
}
