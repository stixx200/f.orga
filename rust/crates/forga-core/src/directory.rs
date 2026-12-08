//! Sign-in with a classic Windows Active Directory (only in the Rust backend, see
//! `rust-port-abweichungen.md`): user name and password are checked by an LDAP(S) bind against a domain
//! controller. There is no Kerberos or NTLM single sign-on.
//!
//! The configuration is the settings section `directory` of `core.setting` (no schema change): servers,
//! transport security, search base, the service account that looks up the user entry, an optional group whose
//! members may sign in and the f.orga accounts that are verified by the directory. The password of the service
//! account is stored encrypted like the SMTP and OIDC secrets.
//!
//! Safety rules this module keeps:
//! - an empty password never reaches the server (a simple bind with an empty password is an anonymous bind and
//!   "succeeds" on most servers);
//! - user input goes into the search filter and into DNs only escaped (RFC 4515 / RFC 4514);
//! - the certificate of the server is always verified; plain `ldap://` needs the explicit switch `allowInsecure`;
//! - passwords are never logged and the errors toward the client do not tell whether an account exists.

use std::sync::Arc;
use std::time::Duration;

use ldap3::{LdapConnAsync, LdapConnSettings, Scope, SearchEntry};
use serde_json::Value;
use sqlx::PgPool;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::crypto::{decrypt_secret, server_key};

const ENCRYPTED_PREFIX: &str = "enc:";
/// Default filter: users of Active Directory by their logon name.
pub const DEFAULT_USER_FILTER: &str = "(&(objectClass=user)(sAMAccountName={username}))";
/// `userAccountControl` bit "account is disabled".
const UAC_ACCOUNT_DISABLE: u64 = 0x2;
/// Matching rule "in chain": membership including nested groups.
const MATCHING_RULE_IN_CHAIN: &str = "1.2.840.113556.1.4.1941";

/// Which f.orga accounts are verified by the directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Only the accounts of the list `users`.
    Listed,
    /// All accounts except administrator accounts (they stay local).
    AllUnprivileged,
}

#[derive(Debug, Clone)]
pub struct DirectorySettings {
    pub enabled: bool,
    pub urls: Vec<String>,
    pub start_tls: bool,
    pub allow_insecure: bool,
    pub ca_pem: String,
    pub base_dn: String,
    pub bind_dn: String,
    pub bind_password: String,
    pub user_filter: String,
    /// NetBIOS name of the domain (`EXAMPLE` for `EXAMPLE\name`).
    pub domain: String,
    /// UPN suffix (`example.local` for `name@example.local`).
    pub upn_suffix: String,
    pub group_dn: String,
    pub nested_groups: bool,
    pub timeout: Duration,
    pub mode: Mode,
    pub users: Vec<Uuid>,
}

/// What a successful verification returns about the directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryIdentity {
    pub dn: String,
    pub sam_account_name: String,
    pub user_principal_name: Option<String>,
    pub mail: Option<String>,
    pub display_name: Option<String>,
}

/// Why a verification failed. Toward the client all of these are `auth.invalidCredentials`; they differ in the
/// audit log and the server log only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectoryError {
    /// Wrong password, unknown account, empty password.
    InvalidCredentials,
    /// The account is disabled in the directory.
    Disabled,
    /// The account is not a member of the group that may sign in.
    NotInGroup,
    /// More than one entry matches the filter.
    Ambiguous,
    /// No server could be reached or answered in time.
    Unreachable(String),
    /// The settings are unusable (e.g. the service account cannot bind).
    Misconfigured(String),
}

impl DirectoryError {
    /// Short key for the audit log.
    pub fn key(&self) -> &'static str {
        match self {
            Self::InvalidCredentials => "invalid-credentials",
            Self::Disabled => "disabled",
            Self::NotInGroup => "not-in-group",
            Self::Ambiguous => "ambiguous",
            Self::Unreachable(_) => "unreachable",
            Self::Misconfigured(_) => "misconfigured",
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// Settings

fn string_of(obj: &Value, key: &str) -> String {
    obj.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

impl DirectorySettings {
    /// Reads the stored section (the secret still encrypted: it is decrypted here with the server key).
    pub fn from_value(value: Option<&Value>, secret_key: Option<&str>) -> Self {
        let empty = Value::Null;
        let v = value.unwrap_or(&empty);
        let urls = v
            .get("urls")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        let raw_password = v.get("bindPassword").and_then(Value::as_str).unwrap_or("");
        let bind_password = match raw_password.strip_prefix(ENCRYPTED_PREFIX) {
            Some(payload) => server_key(secret_key).and_then(|key| decrypt_secret(payload, &key)).unwrap_or_default(),
            None => raw_password.to_string(),
        };
        let filter = string_of(v, "userFilter");
        let timeout = v.get("timeoutSeconds").and_then(Value::as_u64).unwrap_or(10).clamp(2, 60);
        let users = v
            .get("users")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).filter_map(|s| Uuid::parse_str(s).ok()).collect())
            .unwrap_or_default();
        Self {
            enabled: v.get("enabled").and_then(Value::as_bool).unwrap_or(false),
            urls,
            start_tls: v.get("startTls").and_then(Value::as_bool).unwrap_or(true),
            allow_insecure: v.get("allowInsecure").and_then(Value::as_bool).unwrap_or(false),
            ca_pem: v.get("caPem").and_then(Value::as_str).unwrap_or("").to_string(),
            base_dn: string_of(v, "baseDn"),
            bind_dn: string_of(v, "bindDn"),
            bind_password,
            user_filter: if filter.is_empty() { DEFAULT_USER_FILTER.to_string() } else { filter },
            domain: string_of(v, "domain"),
            upn_suffix: string_of(v, "upnSuffix").trim_start_matches('@').to_string(),
            group_dn: string_of(v, "groupDn"),
            nested_groups: v.get("nestedGroups").and_then(Value::as_bool).unwrap_or(false),
            timeout: Duration::from_secs(timeout),
            mode: if v.get("mode").and_then(Value::as_str) == Some("all") { Mode::AllUnprivileged } else { Mode::Listed },
            users,
        }
    }

    /// Loads the settings of the database.
    pub async fn load(pool: &PgPool, secret_key: Option<&str>) -> Result<Self, sqlx::Error> {
        let stored: Option<Value> = sqlx::query_scalar("select value from core.setting where section = 'directory'")
            .fetch_optional(pool)
            .await?;
        Ok(Self::from_value(stored.as_ref(), secret_key))
    }

    /// Whether the directory is switched on and could be used at all.
    pub fn usable(&self) -> bool {
        self.enabled && self.problems().is_empty()
    }

    /// Why the settings cannot work (checked at the test and before every verification).
    pub fn problems(&self) -> Vec<&'static str> {
        let mut problems = Vec::new();
        if self.urls.is_empty() {
            problems.push("directory.noServer");
        }
        for url in &self.urls {
            let lower = url.to_ascii_lowercase();
            if !(lower.starts_with("ldaps://") || lower.starts_with("ldap://")) {
                problems.push("directory.badUrl");
            } else if lower.starts_with("ldap://") && !self.start_tls && !self.allow_insecure {
                problems.push("directory.insecureTransport");
            }
        }
        let service_account = !self.bind_dn.is_empty();
        if service_account {
            if self.bind_password.is_empty() {
                problems.push("directory.noBindPassword");
            }
            if self.base_dn.is_empty() {
                problems.push("directory.noBaseDn");
            }
            if !self.user_filter.contains("{username}") {
                problems.push("directory.badFilter");
            }
        } else {
            // Without a service account the user binds with the name the domain knows.
            if self.upn_suffix.is_empty() && self.domain.is_empty() {
                problems.push("directory.noDomain");
            }
            if !self.group_dn.is_empty() {
                problems.push("directory.groupNeedsServiceAccount");
            }
        }
        problems.sort_unstable();
        problems.dedup();
        problems
    }

    /// Whether an f.orga account is verified by the directory: the accounts of the list, or all accounts of the
    /// mode `all`. Administrator accounts (see `oidc::is_administrator_account`) stay local in every mode.
    pub fn binds_account(&self, user_id: Uuid, excluded: bool) -> bool {
        if !self.usable() || excluded {
            return false;
        }
        match self.mode {
            Mode::AllUnprivileged => true,
            Mode::Listed => self.users.contains(&user_id),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------
// Names and escaping

/// What the user typed as login name, split into the parts f.orga needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginName {
    /// Logon name (`sAMAccountName`), the part left of `@` or right of `\`.
    pub sam: String,
    /// The whole `name@suffix` if it was typed so.
    pub upn: Option<String>,
    /// The NetBIOS domain of `DOMAIN\name`.
    pub domain: Option<String>,
}

/// Characters that cannot be part of a logon name in Active Directory (`" / \ [ ] : ; | = , + * ? < >`) and
/// control characters; names with them are no directory logins.
fn invalid_in_sam(c: char) -> bool {
    c.is_control() || "\"/\\[]:;|=,+*?<>@".contains(c)
}

/// Splits the typed login name (`name`, `DOMAIN\name` or `name@domain`). `None` if it cannot be a logon name.
pub fn parse_login_name(input: &str) -> Option<LoginName> {
    let input = input.trim();
    if input.is_empty() || input.chars().count() > 256 || input.chars().any(char::is_control) {
        return None;
    }
    let (sam, upn, domain) = if let Some((domain, name)) = input.split_once('\\') {
        (name.to_string(), None, Some(domain.to_string()))
    } else if let Some((name, suffix)) = input.rsplit_once('@') {
        if suffix.is_empty() || suffix.contains('@') {
            return None;
        }
        (name.to_string(), Some(input.to_string()), None)
    } else {
        (input.to_string(), None, None)
    };
    if sam.is_empty() || sam.chars().any(invalid_in_sam) {
        return None;
    }
    if domain.as_deref().is_some_and(|d| d.is_empty() || d.chars().any(|c| invalid_in_sam(c) && c != '@')) {
        return None;
    }
    Some(LoginName { sam, upn, domain })
}

/// Escapes a value for a search filter (RFC 4515): `\`, `*`, `(`, `)` and NUL, non-ASCII bytes as `\xx`.
pub fn escape_filter_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'\\' | b'*' | b'(' | b')' | 0 => out.push_str(&format!("\\{byte:02x}")),
            0x80..=0xff => out.push_str(&format!("\\{byte:02x}")),
            _ => out.push(byte as char),
        }
    }
    out
}

/// Escapes a value for an attribute value of a DN (RFC 4514).
pub fn escape_dn_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let last = value.chars().count().saturating_sub(1);
    for (i, c) in value.chars().enumerate() {
        match c {
            '"' | '+' | ',' | ';' | '<' | '>' | '\\' | '=' => {
                out.push('\\');
                out.push(c);
            }
            '#' if i == 0 => out.push_str("\\#"),
            ' ' if i == 0 || i == last => out.push_str("\\ "),
            '\0' => out.push_str("\\00"),
            _ => out.push(c),
        }
    }
    out
}

/// The search filter of the user: the template with the escaped logon name.
pub fn user_filter(template: &str, sam: &str) -> String {
    template.replace("{username}", &escape_filter_value(sam))
}

// ---------------------------------------------------------------------------------------------------------
// LDAP

fn tls_config(ca_pem: &str) -> Result<Option<Arc<rustls::ClientConfig>>, DirectoryError> {
    if ca_pem.trim().is_empty() {
        return Ok(None);
    }
    let mut roots = rustls::RootCertStore::empty();
    let mut reader = ca_pem.as_bytes();
    let mut count = 0;
    for cert in rustls_pemfile::certs(&mut reader) {
        let cert = cert.map_err(|_| DirectoryError::Misconfigured("directory.badCa".into()))?;
        roots.add(cert).map_err(|_| DirectoryError::Misconfigured("directory.badCa".into()))?;
        count += 1;
    }
    if count == 0 {
        return Err(DirectoryError::Misconfigured("directory.badCa".into()));
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| DirectoryError::Misconfigured("directory.badCa".into()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Some(Arc::new(config)))
}

fn conn_settings(settings: &DirectorySettings, url: &str) -> Result<LdapConnSettings, DirectoryError> {
    let mut conn = LdapConnSettings::new().set_conn_timeout(settings.timeout);
    if url.to_ascii_lowercase().starts_with("ldap://") && settings.start_tls {
        conn = conn.set_starttls(true);
    }
    if let Some(config) = tls_config(&settings.ca_pem)? {
        conn = conn.set_config(config);
    }
    // The certificate is verified in every case: `set_no_tls_verify` is never called.
    Ok(conn)
}

/// Connects to the first reachable server (the others are fallbacks).
async fn connect(settings: &DirectorySettings) -> Result<ldap3::Ldap, DirectoryError> {
    let mut last = String::from("no server");
    for url in &settings.urls {
        let conn_settings = conn_settings(settings, url)?;
        match tokio::time::timeout(settings.timeout, LdapConnAsync::with_settings(conn_settings, url)).await {
            Ok(Ok((conn, mut ldap))) => {
                ldap3::drive!(conn);
                ldap.with_timeout(settings.timeout);
                return Ok(ldap);
            }
            Ok(Err(e)) => {
                debug!("directory server {url} not reachable: {e}");
                last = format!("{url}: {e}");
            }
            Err(_) => last = format!("{url}: timeout"),
        }
    }
    Err(DirectoryError::Unreachable(last))
}

/// Simple bind that refuses an empty password before it reaches the server (an empty password makes an
/// unauthenticated bind that most servers accept).
async fn bind(ldap: &mut ldap3::Ldap, dn: &str, password: &str) -> Result<bool, DirectoryError> {
    if dn.is_empty() || password.is_empty() || password.contains('\0') {
        return Ok(false);
    }
    match ldap.simple_bind(dn, password).await {
        Ok(result) => Ok(result.rc == 0),
        Err(ldap3::LdapError::LdapResult { result }) => {
            debug!("directory bind refused, result code {}", result.rc);
            Ok(false)
        }
        Err(e) => Err(DirectoryError::Unreachable(e.to_string())),
    }
}

fn first(entry: &SearchEntry, attr: &str) -> Option<String> {
    entry.attrs.get(attr).and_then(|v| v.first()).cloned().filter(|s| !s.is_empty())
}

fn same_dn(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

/// The name the user binds with without a service account: `name@suffix` or `DOMAIN\name`.
fn direct_bind_name(settings: &DirectorySettings, login: &LoginName) -> Option<String> {
    if !settings.upn_suffix.is_empty() {
        if let Some(upn) = &login.upn {
            let suffix = upn.rsplit_once('@').map(|(_, s)| s).unwrap_or("");
            if !suffix.eq_ignore_ascii_case(&settings.upn_suffix) {
                return None;
            }
        }
        return Some(format!("{}@{}", login.sam, settings.upn_suffix));
    }
    if let Some(domain) = &login.domain {
        if !domain.eq_ignore_ascii_case(&settings.domain) {
            return None;
        }
    }
    (!settings.domain.is_empty()).then(|| format!("{}\\{}", settings.domain, login.sam))
}

/// Checks the typed name and password against the directory. The name must match the configured domain
/// (`DOMAIN\name`, `name@suffix`); the entry is looked up with the service account when one is set, and the
/// password is verified by a bind as the user.
pub async fn authenticate(settings: &DirectorySettings, login: &LoginName, password: &str) -> Result<DirectoryIdentity, DirectoryError> {
    // First of all: no network for an empty password.
    if password.is_empty() || password.contains('\0') {
        return Err(DirectoryError::InvalidCredentials);
    }
    if let Some(problem) = settings.problems().first() {
        return Err(DirectoryError::Misconfigured((*problem).to_string()));
    }
    if let Some(domain) = &login.domain {
        if !settings.domain.is_empty() && !domain.eq_ignore_ascii_case(&settings.domain) {
            return Err(DirectoryError::InvalidCredentials);
        }
    }
    if let (Some(upn), false) = (&login.upn, settings.upn_suffix.is_empty()) {
        let suffix = upn.rsplit_once('@').map(|(_, s)| s).unwrap_or("");
        if !suffix.eq_ignore_ascii_case(&settings.upn_suffix) {
            return Err(DirectoryError::InvalidCredentials);
        }
    }
    overall(settings, async {
        let mut ldap = connect(settings).await?;
        let result = verify(&mut ldap, settings, login, password).await;
        let _ = ldap.unbind().await;
        result
    })
    .await
}

/// ldap3 applies `with_timeout` to the next operation only; the whole exchange (connect, binds, searches) is
/// therefore bounded here, so that a server that stops answering never holds a request for long.
async fn overall<T>(settings: &DirectorySettings, work: impl std::future::Future<Output = Result<T, DirectoryError>>) -> Result<T, DirectoryError> {
    let steps = settings.urls.len().max(1) as u32 + 5;
    match tokio::time::timeout(settings.timeout * steps, work).await {
        Ok(result) => result,
        Err(_) => Err(DirectoryError::Unreachable("timeout".into())),
    }
}

/// More entries than this are never read from a search (the filter is meant to find one account).
const SEARCH_SIZE_LIMIT: i32 = 5;

/// A search with a size limit: `Ok(entries, truncated)`; the server stopping at the limit is not an error.
async fn limited_search(ldap: &mut ldap3::Ldap, settings: &DirectorySettings, filter: &str, attrs: Vec<&str>, limit: i32) -> Result<(Vec<SearchEntry>, bool), DirectoryError> {
    let ldap3::SearchResult(entries, result) = ldap
        .with_timeout(settings.timeout)
        .with_search_options(ldap3::SearchOptions::new().sizelimit(limit))
        .search(&settings.base_dn, Scope::Subtree, filter, attrs)
        .await
        .map_err(|e| DirectoryError::Unreachable(e.to_string()))?;
    // 4 = sizeLimitExceeded
    let truncated = result.rc == 4;
    if !truncated {
        result.success().map_err(|e| DirectoryError::Misconfigured(format!("search: {e}")))?;
    }
    Ok((entries.into_iter().map(SearchEntry::construct).collect(), truncated))
}

async fn verify(ldap: &mut ldap3::Ldap, settings: &DirectorySettings, login: &LoginName, password: &str) -> Result<DirectoryIdentity, DirectoryError> {
    if settings.bind_dn.is_empty() {
        // Direct bind with the name the domain knows.
        let name = direct_bind_name(settings, login).ok_or(DirectoryError::InvalidCredentials)?;
        if !bind(ldap, &name, password).await? {
            return Err(DirectoryError::InvalidCredentials);
        }
        return Ok(DirectoryIdentity {
            dn: name.clone(),
            sam_account_name: login.sam.clone(),
            user_principal_name: (!settings.upn_suffix.is_empty()).then(|| name),
            mail: None,
            display_name: None,
        });
    }

    // Service account: look up the entry.
    let entry = find_entry(ldap, settings, login).await?.ok_or(DirectoryError::InvalidCredentials)?;
    let uac = first(&entry, "userAccountControl").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    if uac & UAC_ACCOUNT_DISABLE != 0 {
        return Err(DirectoryError::Disabled);
    }
    if !settings.group_dn.is_empty() && !in_group(ldap, settings, &entry).await? {
        return Err(DirectoryError::NotInGroup);
    }
    // The password: a bind as the user (the service account is not needed any more).
    if !bind(ldap, &entry.dn, password).await? {
        return Err(DirectoryError::InvalidCredentials);
    }
    Ok(DirectoryIdentity {
        dn: entry.dn.clone(),
        sam_account_name: first(&entry, "sAMAccountName").unwrap_or_else(|| login.sam.clone()),
        user_principal_name: first(&entry, "userPrincipalName"),
        mail: first(&entry, "mail"),
        display_name: first(&entry, "displayName"),
    })
}

/// Binds the service account and searches the entry of the login name (`None` when nothing matches; more than one
/// match is an error). Referrals are not followed, entries without attributes (search continuation) are not users.
async fn find_entry(ldap: &mut ldap3::Ldap, settings: &DirectorySettings, login: &LoginName) -> Result<Option<SearchEntry>, DirectoryError> {
    if !bind(ldap, &settings.bind_dn, &settings.bind_password).await? {
        return Err(DirectoryError::Misconfigured("directory.serviceAccountRefused".into()));
    }
    let filter = user_filter(&settings.user_filter, &login.sam);
    let attrs = ["distinguishedName", "sAMAccountName", "userPrincipalName", "mail", "displayName", "userAccountControl", "memberOf"];
    let (mut entries, truncated) = limited_search(ldap, settings, &filter, attrs.to_vec(), SEARCH_SIZE_LIMIT).await?;
    entries.retain(|e| !e.dn.is_empty() && !e.attrs.is_empty());
    if truncated {
        return Err(DirectoryError::Ambiguous);
    }
    match entries.len() {
        0 => Ok(None),
        1 => Ok(Some(entries.remove(0))),
        _ => Err(DirectoryError::Ambiguous),
    }
}

/// What the lookup of an account reports (for the administrator who creates an f.orga account from it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupReport {
    pub found: bool,
    pub sam_account_name: Option<String>,
    pub user_principal_name: Option<String>,
    pub mail: Option<String>,
    pub display_name: Option<String>,
    /// The account is disabled in the directory.
    pub disabled: bool,
    /// Member of the group that may sign in; `None` when no group is set.
    pub in_group: Option<bool>,
}

/// Looks the account up with the service account (no password of the account is involved). Needs the service
/// account: without it the entry cannot be searched.
pub async fn lookup(settings: &DirectorySettings, login: &LoginName) -> Result<LookupReport, DirectoryError> {
    if let Some(problem) = settings.problems().first() {
        return Err(DirectoryError::Misconfigured((*problem).to_string()));
    }
    if settings.bind_dn.is_empty() {
        return Err(DirectoryError::Misconfigured("directory.lookupNeedsServiceAccount".into()));
    }
    overall(settings, async {
        let mut ldap = connect(settings).await?;
        let result = lookup_with(&mut ldap, settings, login).await;
        let _ = ldap.unbind().await;
        result
    })
    .await
}

async fn lookup_with(ldap: &mut ldap3::Ldap, settings: &DirectorySettings, login: &LoginName) -> Result<LookupReport, DirectoryError> {
    let Some(entry) = find_entry(ldap, settings, login).await? else {
        return Ok(LookupReport { found: false, sam_account_name: None, user_principal_name: None, mail: None, display_name: None, disabled: false, in_group: None });
    };
    let uac = first(&entry, "userAccountControl").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let in_group = if settings.group_dn.is_empty() { None } else { Some(in_group(ldap, settings, &entry).await?) };
    Ok(LookupReport {
        found: true,
        sam_account_name: first(&entry, "sAMAccountName"),
        user_principal_name: first(&entry, "userPrincipalName"),
        mail: first(&entry, "mail"),
        display_name: first(&entry, "displayName"),
        disabled: uac & UAC_ACCOUNT_DISABLE != 0,
        in_group,
    })
}

/// Membership in the group that may sign in: a direct entry of `memberOf`, or (setting `nestedGroups`) through
/// nested groups with the matching rule "in chain".
async fn in_group(ldap: &mut ldap3::Ldap, settings: &DirectorySettings, entry: &SearchEntry) -> Result<bool, DirectoryError> {
    let direct = entry.attrs.get("memberOf").map(|groups| groups.iter().any(|g| same_dn(g, &settings.group_dn))).unwrap_or(false);
    if direct || !settings.nested_groups {
        return Ok(direct);
    }
    let filter = format!("(memberOf:{MATCHING_RULE_IN_CHAIN}:={})", escape_filter_value(&settings.group_dn));
    let (found, _) = ldap
        .search(&entry.dn, Scope::Base, &filter, vec!["distinguishedName"])
        .await
        .map_err(|e| DirectoryError::Unreachable(e.to_string()))?
        .success()
        .map_err(|e| DirectoryError::Misconfigured(format!("group search: {e}")))?;
    Ok(!found.is_empty())
}

/// What the connection test reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestReport {
    pub server: String,
    pub secure: bool,
    pub service_account: bool,
    pub users_found: Option<usize>,
}

/// Tests the settings: connect, bind the service account and search the base. No user password is involved.
pub async fn test_connection(settings: &DirectorySettings) -> Result<TestReport, DirectoryError> {
    if let Some(problem) = settings.problems().first() {
        return Err(DirectoryError::Misconfigured((*problem).to_string()));
    }
    overall(settings, test_connection_inner(settings)).await
}

async fn test_connection_inner(settings: &DirectorySettings) -> Result<TestReport, DirectoryError> {
    let mut ldap = connect(settings).await?;
    let server = settings.urls.first().cloned().unwrap_or_default();
    let secure = settings.urls.iter().all(|u| u.to_ascii_lowercase().starts_with("ldaps://") || settings.start_tls);
    let report = if settings.bind_dn.is_empty() {
        TestReport { server, secure, service_account: false, users_found: None }
    } else {
        if !bind(&mut ldap, &settings.bind_dn, &settings.bind_password).await? {
            let _ = ldap.unbind().await;
            return Err(DirectoryError::Misconfigured("directory.serviceAccountRefused".into()));
        }
        // How many users does the filter find for a wildcard-free probe: the search itself must work.
        let probe = user_filter(&settings.user_filter, "forga-directory-test");
        let (found, _) = limited_search(&mut ldap, settings, &probe, vec!["1.1"], SEARCH_SIZE_LIMIT).await?;
        TestReport { server, secure, service_account: true, users_found: Some(found.len()) }
    };
    let _ = ldap.unbind().await;
    Ok(report)
}

/// Logs a failed verification for the server log (without any password).
pub fn log_failure(login: &LoginName, error: &DirectoryError) {
    match error {
        DirectoryError::Unreachable(detail) => warn!("Directory login of {}: server not reachable ({detail})", login.sam),
        DirectoryError::Misconfigured(detail) => warn!("Directory login of {}: settings unusable ({detail})", login.sam),
        DirectoryError::Ambiguous => warn!("Directory login of {}: the filter matches more than one entry", login.sam),
        other => debug!("Directory login of {} refused: {}", login.sam, other.key()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(value: Value) -> DirectorySettings {
        DirectorySettings::from_value(Some(&value), None)
    }

    #[test]
    fn login_names_in_all_three_forms() {
        assert_eq!(parse_login_name("mmuster"), Some(LoginName { sam: "mmuster".into(), upn: None, domain: None }));
        assert_eq!(
            parse_login_name(" EXAMPLE\\mmuster "),
            Some(LoginName { sam: "mmuster".into(), upn: None, domain: Some("EXAMPLE".into()) })
        );
        assert_eq!(
            parse_login_name("mmuster@example.local"),
            Some(LoginName { sam: "mmuster".into(), upn: Some("mmuster@example.local".into()), domain: None })
        );
    }

    #[test]
    fn names_with_forbidden_characters_are_no_logins() {
        for bad in ["", "   ", "a,b", "a=b", "a*b", "a/b", "a\u{0}b", "@example.local", "a@", "a@b@c", "\\name", "DOM\\", "a\nb", "a;b"] {
            assert_eq!(parse_login_name(bad), None, "{bad:?}");
        }
        // A parenthesis is legal in a logon name; the filter escaping takes care of it.
        assert!(parse_login_name("a(b)").is_some());
        assert_eq!(parse_login_name(&"a".repeat(300)), None);
    }

    #[test]
    fn filter_values_are_escaped() {
        assert_eq!(escape_filter_value("a*)(uid=*"), "a\\2a\\29\\28uid=\\2a");
        assert_eq!(escape_filter_value("back\\slash"), "back\\5cslash");
        assert_eq!(escape_filter_value("nul\0"), "nul\\00");
        assert_eq!(escape_filter_value("Müller"), "M\\c3\\bcller");
        // A name cannot break out of the template.
        assert_eq!(user_filter("(&(objectClass=user)(sAMAccountName={username}))", "x)(objectClass=*"), "(&(objectClass=user)(sAMAccountName=x\\29\\28objectClass=\\2a))");
    }

    #[test]
    fn dn_values_are_escaped() {
        assert_eq!(escape_dn_value("Müller, Max"), "Müller\\, Max");
        assert_eq!(escape_dn_value("#hash"), "\\#hash");
        assert_eq!(escape_dn_value(" lead and trail "), "\\ lead and trail\\ ");
        assert_eq!(escape_dn_value("a+b=c;d\"e<f>g\\h"), "a\\+b\\=c\\;d\\\"e\\<f\\>g\\\\h");
    }

    #[test]
    fn settings_are_checked() {
        let s = settings(json!({}));
        assert!(!s.usable());
        assert_eq!(s.problems(), vec!["directory.noDomain", "directory.noServer"]);

        // Plain ldap:// is refused unless StartTLS or the explicit switch is set.
        let plain = settings(json!({ "enabled": true, "urls": ["ldap://dc1"], "startTls": false, "upnSuffix": "example.local" }));
        assert_eq!(plain.problems(), vec!["directory.insecureTransport"]);
        let insecure = settings(json!({ "enabled": true, "urls": ["ldap://dc1"], "startTls": false, "allowInsecure": true, "upnSuffix": "example.local" }));
        assert!(insecure.problems().is_empty());
        let starttls = settings(json!({ "enabled": true, "urls": ["ldap://dc1"], "startTls": true, "upnSuffix": "example.local" }));
        assert!(starttls.usable());

        // The service account needs password, base and a filter with the placeholder.
        let account = settings(json!({ "enabled": true, "urls": ["ldaps://dc1"], "bindDn": "CN=svc,DC=example,DC=local", "userFilter": "(sAMAccountName=x)" }));
        assert_eq!(account.problems(), vec!["directory.badFilter", "directory.noBaseDn", "directory.noBindPassword"]);
        // A group needs the service account.
        let group = settings(json!({ "enabled": true, "urls": ["ldaps://dc1"], "domain": "EXAMPLE", "groupDn": "CN=f,DC=x" }));
        assert_eq!(group.problems(), vec!["directory.groupNeedsServiceAccount"]);
        assert_eq!(settings(json!({ "urls": ["http://dc1"], "domain": "E" })).problems(), vec!["directory.badUrl"]);
    }

    #[test]
    fn only_administrators_are_excluded_from_the_directory() {
        let grant = |ids: &[&str]| -> std::collections::HashMap<String, Value> { ids.iter().map(|i| ((*i).to_string(), json!("brigade"))).collect() };
        // Administrator (`*` expands to every right, including core.*).
        let admin: std::collections::HashMap<String, Value> = crate::auth::grants_from_assignments(
            &[crate::auth::RoleGrantInput { permissions: vec!["*".into()], permissions_all_departments: vec![], department_id: None }],
            &std::collections::HashMap::new(),
        );
        assert!(crate::oidc::is_administrator_account(&admin));
        assert!(crate::oidc::is_administrator_account(&grant(&["core.users.manage"])));
        // Commander-like roles and brigade-wide module management may use the directory.
        assert!(!crate::oidc::is_administrator_account(&grant(&["masterdata.persons.read", "incidents.read", "clothing.manage"])));
        assert!(!crate::oidc::is_administrator_account(&grant(&[])));
    }

    #[test]
    fn which_accounts_the_directory_verifies() {
        let id = Uuid::from_u128(1);
        let other = Uuid::from_u128(2);
        let listed = settings(json!({ "enabled": true, "urls": ["ldaps://dc1"], "domain": "E", "users": [id.to_string()] }));
        assert!(listed.binds_account(id, false));
        assert!(!listed.binds_account(other, false));
        // Accounts with administrative rights stay local, also when they are in the list.
        assert!(!listed.binds_account(id, true));
        let all = settings(json!({ "enabled": true, "urls": ["ldaps://dc1"], "domain": "E", "mode": "all" }));
        assert!(all.binds_account(other, false));
        assert!(!all.binds_account(other, true));
        // Switched off or unusable: nobody.
        let off = settings(json!({ "enabled": false, "urls": ["ldaps://dc1"], "domain": "E", "mode": "all" }));
        assert!(!off.binds_account(other, false));
    }

    #[test]
    fn direct_bind_names() {
        let by_upn = settings(json!({ "upnSuffix": "example.local", "domain": "EXAMPLE" }));
        let by_domain = settings(json!({ "domain": "EXAMPLE" }));
        let sam = |s: &str| LoginName { sam: s.into(), upn: None, domain: None };
        assert_eq!(direct_bind_name(&by_upn, &sam("max")).as_deref(), Some("max@example.local"));
        assert_eq!(direct_bind_name(&by_domain, &sam("max")).as_deref(), Some("EXAMPLE\\max"));
        let foreign = parse_login_name("max@other.local").unwrap();
        assert_eq!(direct_bind_name(&by_upn, &foreign), None);
        let own = parse_login_name("max@EXAMPLE.local").unwrap();
        assert_eq!(direct_bind_name(&by_upn, &own).as_deref(), Some("max@example.local"));
        let other_domain = parse_login_name("OTHER\\max").unwrap();
        assert_eq!(direct_bind_name(&by_domain, &other_domain), None);
    }

    #[tokio::test]
    async fn an_empty_password_never_reaches_a_server() {
        // The server is not reachable at all: the answer must still be "invalid credentials", not "unreachable".
        let s = settings(json!({ "enabled": true, "urls": ["ldaps://127.0.0.1:1"], "domain": "EXAMPLE" }));
        let login = parse_login_name("max").unwrap();
        assert_eq!(authenticate(&s, &login, "").await, Err(DirectoryError::InvalidCredentials));
        assert_eq!(authenticate(&s, &login, "pass\0word").await, Err(DirectoryError::InvalidCredentials));
    }

    #[tokio::test]
    async fn a_domain_of_another_name_is_refused_before_connecting() {
        let s = settings(json!({ "enabled": true, "urls": ["ldaps://127.0.0.1:1"], "domain": "EXAMPLE", "upnSuffix": "example.local" }));
        let other = parse_login_name("OTHER\\max").unwrap();
        assert_eq!(authenticate(&s, &other, "secret").await, Err(DirectoryError::InvalidCredentials));
        let foreign_upn = parse_login_name("max@other.local").unwrap();
        assert_eq!(authenticate(&s, &foreign_upn, "secret").await, Err(DirectoryError::InvalidCredentials));
    }

    #[tokio::test]
    async fn unreachable_servers_are_reported_as_such() {
        let s = settings(json!({ "enabled": true, "urls": ["ldap://127.0.0.1:1"], "startTls": false, "allowInsecure": true, "domain": "EXAMPLE", "timeoutSeconds": 2 }));
        let login = parse_login_name("max").unwrap();
        assert!(matches!(authenticate(&s, &login, "secret").await, Err(DirectoryError::Unreachable(_))));
    }

    #[test]
    fn a_bad_ca_is_refused() {
        assert!(matches!(tls_config("not a certificate"), Err(DirectoryError::Misconfigured(_))));
        assert!(matches!(tls_config(""), Ok(None)));
    }
}
