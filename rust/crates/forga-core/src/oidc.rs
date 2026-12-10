//! Sign-in with an OpenID Connect provider (Nest `oidc.ts`): authorization code flow with PKCE, state and nonce.
//!
//! Only existing, active users can sign in. The first sign-in links the account by verified e-mail address, except for
//! administrator accounts (`core.*` rights) and with `matchBy: username`: these accounts are linked manually from the profile.
//! Pending sign-ins are kept in memory (one server instance, 10 minutes), like in Nest.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, TimeZone, Utc};
use openidconnect::core::{CoreAuthenticationFlow, CoreClient, CoreProviderMetadata};
use openidconnect::url::Url;
use openidconnect::{
    reqwest, AuthType, AuthorizationCode, ClientId, ClientSecret, CsrfToken, IssuerUrl, Nonce,
    PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope,
};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;

use axum::http::StatusCode;

use crate::auth::AuthState;
use crate::crypto::{decrypt_secret, server_key};
use crate::error::{ApiResult, ForgaError};
use crate::history::{self, HistoryActor};
use crate::password::generate_secret;

const USER: &str = "core.user";
const USER_HIDDEN: &[&str] = &["passwordHash"];

/// Nest HistorySubscriber on `User.oidcSubject` after `em.flush()` (manual / auto link).
async fn set_oidc_subject(
    pool: &sqlx::PgPool,
    actor: &HistoryActor,
    user_id: Uuid,
    subject: Option<&str>,
) -> Result<(), String> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|_| "auth.oidcFailed".to_string())?;
    let before = history::load_fields(&mut *tx, USER, user_id, &[], USER_HIDDEN)
        .await
        .map_err(|_| "auth.oidcFailed".to_string())?
        .unwrap_or_default();
    sqlx::query(r#"update core."user" set oidc_subject = $1 where id = $2"#)
        .bind(subject)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(|_| "auth.oidcFailed".to_string())?;
    if history::record_updated_skipping(&mut *tx, actor, USER, user_id, None, &before, &[], USER_HIDDEN)
        .await
        .map_err(|_| "auth.oidcFailed".to_string())?
    {
        history::bump_version(&mut *tx, USER, user_id)
            .await
            .map_err(|_| "auth.oidcFailed".to_string())?;
    }
    tx.commit()
        .await
        .map_err(|_| "auth.oidcFailed".to_string())?;
    Ok(())
}

/// Name of the cookie that carries the id of a pending sign-in.
pub const PENDING_COOKIE: &str = "forga_oidc";
/// Path of the pending cookie.
pub const PENDING_COOKIE_PATH: &str = "/api/core/oidc";
/// A started sign-in is valid this long.
pub const PENDING_SECONDS: u64 = 10 * 60;
const MAX_PENDING: usize = 1000;
/// Second factor at the provider is confirmed for this long after `auth_time` (Nest `STEP_UP_MS`).
const STEP_UP_SECONDS: i64 = 30 * 60;
/// `amr` values of the ID token that stand for a second factor at the provider.
const MFA_METHODS: [&str; 3] = ["mfa", "otp", "hwk"];

/// The provider's discovery document could not be loaded (wrong issuer, provider unreachable).
#[derive(Debug)]
pub struct OidcDiscoveryError;

/// Step-up at the provider: the user and session to confirm, and the page to return to.
#[derive(Debug, Clone)]
pub struct StepUpTarget {
    pub user_id: Uuid,
    pub session_id: String,
    pub return_to: String,
}

struct Pending {
    state: String,
    nonce: Nonce,
    verifier: String,
    expires_at: Instant,
    /// Set when a logged-in user links his own account (manual linking).
    link_user_id: Option<Uuid>,
    step_up: Option<StepUpTarget>,
}

/// Section `oidc` of `core.setting` (Nest `OidcSettings`), the client secret already decrypted.
#[derive(Debug, Clone)]
struct OidcSettings {
    enabled: bool,
    issuer: String,
    client_id: String,
    client_secret: Option<String>,
    scopes: String,
    match_by_email: bool,
    step_up_via_provider: bool,
}

struct Setup {
    settings: OidcSettings,
    metadata: CoreProviderMetadata,
    base_url: String,
}

/// What a finished callback means.
#[derive(Debug)]
pub enum Completed {
    SignIn {
        user_id: Uuid,
        elevated_until: Option<DateTime<Utc>>,
    },
    Linked {
        user_id: Uuid,
    },
    StepUp {
        target: StepUpTarget,
        elevated_until: DateTime<Utc>,
    },
}

/// In-memory state of the OIDC flows (pending sign-ins, cached discovery).
#[derive(Default)]
pub struct OidcState {
    pending: Mutex<HashMap<String, Pending>>,
    cached: Mutex<Option<(String, CoreProviderMetadata)>>,
}

fn is_local(url: &Url) -> bool {
    url.scheme() == "http"
        && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]" | "::1"))
}

fn http_client() -> Result<reqwest::Client, OidcDiscoveryError> {
    // Following redirects opens the client up to SSRF vulnerabilities.
    reqwest::ClientBuilder::new()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| OidcDiscoveryError)
}

/// `amr` with a second factor and a still valid `auth_time` + 30 minutes (Nest `providerElevation`).
pub fn provider_elevation(claims: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let has_mfa = claims
        .get("amr")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .any(|m| MFA_METHODS.contains(&m))
        })
        .unwrap_or(false);
    let auth_time = claims.get("auth_time").and_then(|v| v.as_f64())?;
    if !has_mfa {
        return None;
    }
    let until = Utc
        .timestamp_millis_opt((auth_time * 1000.0) as i64 + STEP_UP_SECONDS * 1000)
        .single()?;
    (until > now).then_some(until)
}

/// Groups of rights of the administration of f.orga itself (role editor: "Berechtigungen · Verwaltung", "· Datenschutz",
/// "· Datensicherung"): the modules `core`, `privacy` and `backup`.
const ADMINISTRATION_MODULES: [&str; 3] = ["core.", "privacy.", "backup."];

/// Rights of those groups that do not make an administrator: reading the audit log (commanders) and the self-service
/// rights (personal tokens, consents, mail on a failed backup).
const NOT_ADMINISTRATOR_RIGHTS: [&str; 4] = ["core.audit.read", "core.tokens.personal", "privacy.consents", "backup.notify"];

/// Administrator account of f.orga: it holds at least one right of the groups Verwaltung (`core.*`), Datenschutz
/// (`privacy.*`) or Datensicherung (`backup.*`) other than `NOT_ADMINISTRATOR_RIGHTS`; the role Administrator with `*`
/// expands to all rights. Whether a right needs the second factor does not matter. Such accounts always stay on the
/// local sign-in (user name, password and second factor): they are never linked automatically to an OIDC account and
/// never verified by the directory (Active Directory), so f.orga stays reachable without an external service. All
/// other roles (commanders, department commanders, breathing apparatus officers, members, module managers, also with
/// brigade-wide `….manage` rights) can sign in with the directory. Not to be confused with
/// `auth::is_privileged_account` (step-up of any module, session rules).
pub(crate) fn is_administrator_account(grants: &HashMap<String, Value>) -> bool {
    grants.keys().any(|id| {
        ADMINISTRATION_MODULES.iter().any(|prefix| id.starts_with(prefix)) && !NOT_ADMINISTRATOR_RIGHTS.contains(&id.as_str())
    })
}

impl OidcState {
    pub fn new() -> Self {
        Self::default()
    }

    async fn settings(&self, auth: &AuthState) -> ApiResult<Option<(OidcSettings, String)>> {
        let oidc: Option<Value> =
            sqlx::query_scalar(r#"select value from core.setting where section = 'oidc'"#)
                .fetch_optional(&auth.db.pool)
                .await?;
        let brigade: Option<Value> =
            sqlx::query_scalar(r#"select value from core.setting where section = 'brigade'"#)
                .fetch_optional(&auth.db.pool)
                .await?;
        let Some(oidc) = oidc else { return Ok(None) };
        let text = |key: &str| {
            oidc.get(key)
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        let stored_secret = oidc
            .get("clientSecret")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        // Write-only field, stored as `enc:v1.…` with FORGA_SECRET_KEY; unreadable (other key) counts as empty.
        let client_secret = match stored_secret.strip_prefix("enc:") {
            Some(enc) => server_key(auth.config.secret_key.as_deref())
                .and_then(|key| decrypt_secret(enc, &key)),
            None => Some(stored_secret.to_string()),
        }
        .filter(|s| !s.is_empty());
        let scopes = {
            let s = text("scopes");
            if s.is_empty() {
                "openid email profile".to_string()
            } else {
                s
            }
        };
        let settings = OidcSettings {
            enabled: oidc.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false),
            issuer: text("issuer"),
            client_id: text("clientId"),
            client_secret,
            scopes,
            match_by_email: oidc.get("matchBy").and_then(|v| v.as_str()).unwrap_or("email") == "email",
            step_up_via_provider: oidc
                .get("stepUpViaProvider")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        };
        // The redirect address comes from the configuration, never from request headers.
        let base_url = brigade
            .as_ref()
            .and_then(|b| b.get("publicUrl"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or(auth.config.public_url.as_deref())
            .unwrap_or("")
            .trim_end_matches('/')
            .to_string();
        Ok(Some((settings, base_url)))
    }

    /// `None` if sign-in is switched off or incomplete; `Err` if the provider cannot be reached.
    async fn config(&self, auth: &AuthState) -> Result<Option<Setup>, SetupError> {
        let Some((settings, base_url)) = self.settings(auth).await.map_err(|_| SetupError::Other)? else {
            return Ok(None);
        };
        if !settings.enabled
            || settings.issuer.is_empty()
            || settings.client_id.is_empty()
            || base_url.is_empty()
        {
            return Ok(None);
        }
        let metadata = self
            .discover(&settings)
            .await
            .map_err(|_| SetupError::Discovery)?;
        Ok(Some(Setup {
            settings,
            metadata,
            base_url,
        }))
    }

    /// For the test button of the settings: loads the provider's configuration with the stored settings
    /// (Nest `OidcService.test`). Does not require `enabled`.
    pub async fn test(&self, auth: &AuthState) -> ApiResult<(String, String)> {
        let Some((settings, base_url)) = self.settings(auth).await? else {
            return Err(ForgaError::bad_request("auth.oidcIncomplete"));
        };
        if settings.issuer.is_empty() || settings.client_id.is_empty() {
            return Err(ForgaError::bad_request("auth.oidcIncomplete"));
        }
        if base_url.is_empty() {
            return Err(ForgaError::bad_request("auth.oidcNoPublicUrl"));
        }
        let metadata = self
            .discover(&settings)
            .await
            .map_err(|_| ForgaError::new(StatusCode::BAD_GATEWAY, "auth.oidcDiscoveryFailed"))?;
        Ok((
            metadata.issuer().as_str().to_string(),
            format!("{base_url}/api/core/oidc/callback"),
        ))
    }

    async fn discover(&self, settings: &OidcSettings) -> Result<CoreProviderMetadata, OidcDiscoveryError> {
        let key = format!(
            "{}|{}|{}",
            settings.issuer,
            settings.client_id,
            settings.client_secret.as_deref().unwrap_or("")
        );
        if let Some((cached_key, metadata)) = self.cached.lock().unwrap().as_ref() {
            if *cached_key == key {
                return Ok(metadata.clone());
            }
        }
        let url = Url::parse(&settings.issuer).map_err(|_| OidcDiscoveryError)?;
        // Plain-HTTP issuers are accepted only on the local machine (development, tests).
        if url.scheme() != "https" && !is_local(&url) {
            tracing::warn!("OIDC discovery failed: insecure issuer {}", settings.issuer);
            return Err(OidcDiscoveryError);
        }
        // Keep the issuer as configured: `Url` would add a trailing slash to a host-only issuer and the exact comparison
        // with the discovery document (as in openid-client) would fail.
        let issuer = IssuerUrl::new(settings.issuer.clone()).map_err(|_| OidcDiscoveryError)?;
        let http = http_client()?;
        let metadata = CoreProviderMetadata::discover_async(issuer, &http)
            .await
            .map_err(|err| {
                tracing::warn!("OIDC discovery failed: {err}");
                OidcDiscoveryError
            })?;
        *self.cached.lock().unwrap() = Some((key, metadata.clone()));
        Ok(metadata)
    }

    fn client(setup: &Setup) -> Result<CoreClient<
        openidconnect::EndpointSet,
        openidconnect::EndpointNotSet,
        openidconnect::EndpointNotSet,
        openidconnect::EndpointNotSet,
        openidconnect::EndpointMaybeSet,
        openidconnect::EndpointMaybeSet,
    >, OidcDiscoveryError> {
        let redirect = RedirectUrl::new(format!("{}/api/core/oidc/callback", setup.base_url))
            .map_err(|_| OidcDiscoveryError)?;
        // Nest: ClientSecretPost with a secret, a public client without.
        Ok(CoreClient::from_provider_metadata(
            setup.metadata.clone(),
            ClientId::new(setup.settings.client_id.clone()),
            setup.settings.client_secret.clone().map(ClientSecret::new),
        )
        .set_auth_type(AuthType::RequestBody)
        .set_redirect_uri(redirect))
    }

    /// Starts a sign-in (or, with `link_user_id`, the linking of a logged-in user; with `step_up` a new sign-in that
    /// confirms the session): returns the provider URL and the value of the pending cookie.
    /// `Ok(None)`: sign-in is switched off or incomplete.
    pub async fn start(
        &self,
        auth: &AuthState,
        link_user_id: Option<Uuid>,
        step_up: Option<StepUpTarget>,
    ) -> Result<Option<(String, String)>, OidcDiscoveryError> {
        let setup = match self.config(auth).await {
            Ok(Some(setup)) => setup,
            Ok(None) => return Ok(None),
            Err(_) => return Err(OidcDiscoveryError),
        };
        if step_up.is_some() && !setup.settings.step_up_via_provider {
            return Ok(None);
        }
        let client = Self::client(&setup)?;
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let mut request = client
            .authorize_url(
                CoreAuthenticationFlow::AuthorizationCode,
                CsrfToken::new_random,
                Nonce::new_random,
            )
            .set_pkce_challenge(challenge);
        // `openid` is always sent by the library.
        for scope in setup.settings.scopes.split_whitespace().filter(|s| *s != "openid") {
            request = request.add_scope(Scope::new(scope.to_string()));
        }
        if step_up.is_some() {
            // Step-up: the provider must ask again instead of reusing its own session.
            request = request
                .add_extra_param("prompt", "login")
                .add_extra_param("max_age", "0");
        }
        let (url, state, nonce) = request.url();
        let id = generate_secret();
        {
            let mut pending = self.pending.lock().unwrap();
            let now = Instant::now();
            pending.retain(|_, p| p.expires_at > now);
            if pending.len() >= MAX_PENDING {
                if let Some(oldest) = pending
                    .iter()
                    .min_by_key(|(_, p)| p.expires_at)
                    .map(|(k, _)| k.clone())
                {
                    pending.remove(&oldest);
                }
            }
            pending.insert(
                id.clone(),
                Pending {
                    state: state.secret().clone(),
                    nonce,
                    verifier: verifier.secret().clone(),
                    expires_at: now + Duration::from_secs(PENDING_SECONDS),
                    link_user_id,
                    step_up,
                },
            );
        }
        Ok(Some((url.to_string(), id)))
    }

    /// Completes a sign-in; returns what to do or an error code (`auth.oidc…`).
    pub async fn complete(
        &self,
        auth: &AuthState,
        id: Option<&str>,
        query: &HashMap<String, String>,
    ) -> Result<Completed, String> {
        let pending = id.and_then(|id| self.pending.lock().unwrap().remove(id));
        let pending = match pending {
            Some(p) if p.expires_at > Instant::now() => p,
            _ => return Err("auth.oidcExpired".into()),
        };
        let setup = match self.config(auth).await {
            Ok(Some(setup)) => setup,
            Ok(None) => return Err("auth.oidcDisabled".into()),
            Err(SetupError::Discovery) => return Err("auth.oidcDiscoveryFailed".into()),
            Err(SetupError::Other) => return Err("auth.oidcFailed".into()),
        };

        let failed = |what: &str| {
            tracing::warn!("OIDC sign-in failed: {what}");
            "auth.oidcFailed".to_string()
        };
        if let Some(error) = query.get("error") {
            return Err(failed(error));
        }
        if query.get("state").map(String::as_str) != Some(pending.state.as_str()) {
            return Err(failed("state mismatch"));
        }
        let Some(code) = query.get("code").filter(|c| !c.is_empty()) else {
            return Err(failed("no code"));
        };
        let client = Self::client(&setup).map_err(|_| failed("client"))?;
        let http = http_client().map_err(|_| failed("http client"))?;
        let tokens = client
            .exchange_code(AuthorizationCode::new(code.clone()))
            .map_err(|e| failed(&e.to_string()))?
            .set_pkce_verifier(PkceCodeVerifier::new(pending.verifier.clone()))
            .request_async(&http)
            .await
            .map_err(|e| failed(&e.to_string()))?;
        let Some(id_token) = tokens.extra_fields().id_token() else {
            return Err(failed("no ID token"));
        };
        // Signature, issuer, audience, expiry and nonce are verified here.
        let verified = id_token
            .claims(&client.id_token_verifier(), &pending.nonce)
            .map_err(|e| failed(&e.to_string()))?;
        let subject = format!("{}|{}", verified.issuer().as_str(), verified.subject().as_str());
        // Remaining claims (`amr`, `auth_time`, `email`, …) come from the payload of the verified token.
        let claims = jwt_payload(&Some(id_token.to_string()))
            .ok_or_else(|| failed("unreadable ID token"))?;
        let now = Utc::now();
        // Step-up demands a fresh sign-in (`max_age=0`, tolerance 30 s like openid-client).
        if pending.step_up.is_some() {
            let fresh = claims
                .get("auth_time")
                .and_then(|v| v.as_f64())
                .map(|t| t + 30.0 >= now.timestamp() as f64)
                .unwrap_or(false);
            if !fresh {
                return Err(failed("auth_time too old"));
            }
        }
        let elevated_until = provider_elevation(&claims, now);

        let db = |_| "auth.oidcFailed".to_string();
        let linked: Option<(Uuid, bool, bool)> = sqlx::query(
            r#"select id, active, technical from core."user" where oidc_subject = $1"#,
        )
        .bind(&subject)
        .fetch_optional(&auth.db.pool)
        .await
        .map_err(db)?
        .map(|r| (r.get("id"), r.get("active"), r.get("technical")));

        if let Some(target) = pending.step_up {
            // The provider account must be the one linked to the user whose session is confirmed.
            match linked {
                Some((user_id, true, _)) if user_id == target.user_id => {}
                _ => return Err("auth.oidcStepUpOtherAccount".into()),
            }
            let Some(elevated_until) = elevated_until else {
                return Err("auth.oidcNoSecondFactor".into());
            };
            return Ok(Completed::StepUp {
                target,
                elevated_until,
            });
        }

        if let Some(link_user_id) = pending.link_user_id {
            // Manual linking by the logged-in user: the provider account must not belong to someone else.
            if matches!(linked, Some((user_id, _, _)) if user_id != link_user_id) {
                return Err("auth.oidcLinkedElsewhere".into());
            }
            let own: Option<Uuid> = sqlx::query_scalar(
                r#"select id from core."user" where id = $1 and active = true and technical = false"#,
            )
            .bind(link_user_id)
            .fetch_optional(&auth.db.pool)
            .await
            .map_err(db)?;
            if own.is_none() {
                return Err("auth.oidcUnknownUser".into());
            }
            // Manual link: Nest flush historises `oidcSubject`; actor is the linking user when a session cookie is present.
            set_oidc_subject(
                &auth.db.pool,
                &HistoryActor::user(link_user_id.to_string()),
                link_user_id,
                Some(&subject),
            )
            .await?;
            return Ok(Completed::Linked {
                user_id: link_user_id,
            });
        }

        let user_id = match linked {
            Some((user_id, active, technical)) => {
                if !active || technical {
                    return Err("auth.oidcUnknownUser".into());
                }
                user_id
            }
            None => {
                // The username at the provider is neither unique nor verified: with `matchBy: username` accounts
                // are only linked manually from the profile.
                if !setup.settings.match_by_email {
                    return Err("auth.oidcLinkManually".into());
                }
                // Only addresses the provider has verified, otherwise anybody could claim the address of a user.
                let email = match (
                    claims.get("email").and_then(|v| v.as_str()),
                    claims.get("email_verified").and_then(|v| v.as_bool()),
                ) {
                    (Some(email), Some(true)) => Some(email.to_lowercase()),
                    _ => None,
                };
                let candidates: Vec<(Uuid, bool)> = match email {
                    Some(email) => sqlx::query(
                        r#"select id, active from core."user"
                           where oidc_subject is null and technical = false and lower(email) = $1"#,
                    )
                    .bind(email)
                    .fetch_all(&auth.db.pool)
                    .await
                    .map_err(db)?
                    .into_iter()
                    .map(|r| (r.get("id"), r.get("active")))
                    .collect(),
                    None => vec![],
                };
                // Ambiguous e-mail addresses are not linked.
                let [(candidate, active)] = candidates.as_slice() else {
                    return Err("auth.oidcUnknownUser".into());
                };
                if !active {
                    return Err("auth.oidcUnknownUser".into());
                }
                // Administrator accounts are never linked automatically: a matching e-mail address at the provider
                // must not be enough to take them over. Their owners link them from the profile.
                let grants = auth.held_permissions(*candidate).await.map_err(|_| "auth.oidcFailed".to_string())?;
                if is_administrator_account(&grants) {
                    return Err("auth.oidcLinkManually".into());
                }
                // Auto-link on first OIDC sign-in: public callback → Nest UserContext has no user (system actor).
                set_oidc_subject(
                    &auth.db.pool,
                    &HistoryActor::system(),
                    *candidate,
                    Some(&subject),
                )
                .await?;
                *candidate
            }
        };
        Ok(Completed::SignIn {
            user_id,
            elevated_until,
        })
    }
}

enum SetupError {
    Discovery,
    Other,
}

/// Payload (claims) of a JWT as JSON; the signature was verified by the OIDC library before.
fn jwt_payload(token: &Option<String>) -> Option<Value> {
    let payload = token.as_deref()?.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_elevation_needs_mfa_and_fresh_auth_time() {
        let now = Utc::now();
        let t = now.timestamp() as f64;
        assert!(provider_elevation(&json!({ "amr": ["pwd", "otp"], "auth_time": t }), now).is_some());
        assert!(provider_elevation(&json!({ "amr": ["pwd"], "auth_time": t }), now).is_none());
        assert!(provider_elevation(&json!({ "amr": ["mfa"] }), now).is_none());
        assert!(provider_elevation(&json!({ "amr": ["mfa"], "auth_time": t - 3600.0 }), now).is_none());
    }

    #[test]
    fn only_administrator_accounts_are_not_linked_automatically() {
        let mut grants = HashMap::new();
        grants.insert("training.read".to_string(), json!("brigade"));
        grants.insert("training.settings.manage".to_string(), json!(["d1"]));
        assert!(!is_administrator_account(&grants));
        // A brigade-wide management right of a module is no administrator.
        grants.insert("clothing.manage".to_string(), json!("brigade"));
        assert!(!is_administrator_account(&grants));
        let mut core = HashMap::new();
        core.insert("core.users.manage".to_string(), json!("brigade"));
        assert!(is_administrator_account(&core));
    }

    #[test]
    fn only_administration_rights_make_an_administrator() {
        let held = |ids: &[&str]| ids.iter().map(|id| (id.to_string(), json!("brigade"))).collect::<HashMap<_, _>>();
        for id in ["core.users.manage", "core.roles.manage", "core.settings.manage", "core.data.export", "privacy.manage", "backup.manage"] {
            assert!(is_administrator_account(&held(&[id])), "{id}");
        }
        // Commander (audit log), self-service rights and all other modules: the directory may verify the account.
        for id in ["core.audit.read", "core.tokens.personal", "privacy.consents", "backup.notify", "equipment.manage", "masterdata.persons.write", "incidents.reports.release", "compensation.runs"] {
            assert!(!is_administrator_account(&held(&[id])), "{id}");
        }
        assert!(!is_administrator_account(&held(&["core.audit.read", "privacy.consents", "core.tokens.personal", "masterdata.persons.read"])));
        // One administration right among harmless ones is enough.
        assert!(is_administrator_account(&held(&["core.audit.read", "core.users.manage"])));
    }

    #[test]
    fn jwt_payload_decodes_claims() {
        let payload = URL_SAFE_NO_PAD.encode(br#"{"sub":"x","amr":["mfa"]}"#);
        let token = Some(format!("h.{payload}.s"));
        assert_eq!(jwt_payload(&token).unwrap()["sub"], "x");
    }
}
