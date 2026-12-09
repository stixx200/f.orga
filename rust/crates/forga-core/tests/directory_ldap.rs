//! The directory sign-in against a small LDAP server that behaves like an Active Directory (logon names,
//! `userAccountControl`, `memberOf`, nested groups, TLS with its own CA). This is no real Active Directory: it
//! checks the protocol steps of `forga_core::directory`, not the quirks of a domain controller.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use forga_core::directory::{authenticate, lookup, parse_login_name, test_connection, DirectoryError, DirectorySettings};
use serde_json::{json, Value};

#[path = "support/fake_directory.rs"]
mod fake_directory;
use fake_directory::{start, BASE, GROUP_DN, SERVICE_DN, SERVICE_PW};

fn settings(url: &str, extra: Value) -> DirectorySettings {
    let mut value = json!({
        "enabled": true,
        "urls": [url],
        "startTls": false,
        "allowInsecure": true,
        "baseDn": BASE,
        "bindDn": SERVICE_DN,
        "bindPassword": SERVICE_PW,
        "domain": "EXAMPLE",
        "upnSuffix": "example.local",
        "timeoutSeconds": 5,
    });
    for (k, v) in extra.as_object().cloned().unwrap_or_default() {
        value[k] = v;
    }
    DirectorySettings::from_value(Some(&value), None)
}

fn name(input: &str) -> forga_core::directory::LoginName {
    parse_login_name(input).unwrap()
}

#[tokio::test]
async fn the_right_password_signs_in_in_all_three_forms() {
    let (addr, _) = start(None).await;
    let s = settings(&format!("ldap://{addr}"), json!({}));
    for form in ["mmuster", "EXAMPLE\\mmuster", "mmuster@example.local", "MMuster"] {
        let id = authenticate(&s, &name(form), "Sommer-2026!").await.unwrap_or_else(|e| panic!("{form}: {e:?}"));
        assert_eq!(id.sam_account_name, "mmuster");
        assert_eq!(id.user_principal_name.as_deref(), Some("mmuster@example.local"));
        assert_eq!(id.mail.as_deref(), Some("mmuster@example.org"));
        assert_eq!(id.dn, "CN=Max Muster,OU=Benutzer,DC=example,DC=local");
    }
}

#[tokio::test]
async fn wrong_password_unknown_account_and_other_domain_look_the_same() {
    let (addr, _) = start(None).await;
    let s = settings(&format!("ldap://{addr}"), json!({}));
    assert_eq!(authenticate(&s, &name("mmuster"), "falsch").await, Err(DirectoryError::InvalidCredentials));
    assert_eq!(authenticate(&s, &name("niemand"), "Sommer-2026!").await, Err(DirectoryError::InvalidCredentials));
    assert_eq!(authenticate(&s, &name("OTHER\\mmuster"), "Sommer-2026!").await, Err(DirectoryError::InvalidCredentials));
    assert_eq!(authenticate(&s, &name("mmuster@other.local"), "Sommer-2026!").await, Err(DirectoryError::InvalidCredentials));
}

#[tokio::test]
async fn an_empty_password_is_never_sent_to_the_server() {
    let (addr, stats) = start(None).await;
    let s = settings(&format!("ldap://{addr}"), json!({}));
    assert_eq!(authenticate(&s, &name("mmuster"), "").await, Err(DirectoryError::InvalidCredentials));
    assert_eq!(stats.empty_binds.load(Ordering::SeqCst), 0);
    // The server would have accepted it as an anonymous bind: it did not get the chance.
    assert_eq!(stats.binds.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_service_account_with_an_empty_password_is_refused_by_the_settings() {
    let (addr, stats) = start(None).await;
    let s = settings(&format!("ldap://{addr}"), json!({ "bindPassword": "" }));
    assert!(matches!(authenticate(&s, &name("mmuster"), "Sommer-2026!").await, Err(DirectoryError::Misconfigured(_))));
    assert_eq!(stats.empty_binds.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_wrong_service_account_is_a_settings_problem() {
    let (addr, _) = start(None).await;
    let s = settings(&format!("ldap://{addr}"), json!({ "bindPassword": "nope" }));
    assert!(matches!(authenticate(&s, &name("mmuster"), "Sommer-2026!").await, Err(DirectoryError::Misconfigured(_))));
}

#[tokio::test]
async fn a_disabled_account_cannot_sign_in() {
    let (addr, _) = start(None).await;
    let s = settings(&format!("ldap://{addr}"), json!({}));
    assert_eq!(authenticate(&s, &name("egesperrt"), "Sommer-2026!").await, Err(DirectoryError::Disabled));
}

#[tokio::test]
async fn an_ambiguous_filter_is_refused() {
    let (addr, _) = start(None).await;
    let s = settings(&format!("ldap://{addr}"), json!({}));
    assert_eq!(authenticate(&s, &name("doppel"), "Sommer-2026!").await, Err(DirectoryError::Ambiguous));
}

#[tokio::test]
async fn only_members_of_the_group_sign_in() {
    let (addr, _) = start(None).await;
    let s = settings(&format!("ldap://{addr}"), json!({ "groupDn": GROUP_DN }));
    assert!(authenticate(&s, &name("mmuster"), "Sommer-2026!").await.is_ok());
    assert_eq!(authenticate(&s, &name("nfremd"), "Sommer-2026!").await, Err(DirectoryError::NotInGroup));
    // A member of an outer group counts only with the nested lookup.
    assert_eq!(authenticate(&s, &name("ggeschachtelt"), "Sommer-2026!").await, Err(DirectoryError::NotInGroup));
    let nested = settings(&format!("ldap://{addr}"), json!({ "groupDn": GROUP_DN, "nestedGroups": true }));
    assert!(authenticate(&nested, &name("ggeschachtelt"), "Sommer-2026!").await.is_ok());
    assert_eq!(authenticate(&nested, &name("nfremd"), "Sommer-2026!").await, Err(DirectoryError::NotInGroup));
}

#[tokio::test]
async fn a_name_cannot_break_out_of_the_filter() {
    let (addr, _) = start(None).await;
    let s = settings(&format!("ldap://{addr}"), json!({}));
    // Parentheses are legal in a logon name and must stay inside the value.
    for attempt in ["x)(sAMAccountName=mmuster", "mmuster)", "(mmuster"] {
        match parse_login_name(attempt) {
            Some(login) => assert_eq!(authenticate(&s, &login, "Sommer-2026!").await, Err(DirectoryError::InvalidCredentials), "{attempt}"),
            None => {}
        }
    }
    // The wildcard and the equals sign are not allowed in a name at all.
    assert!(parse_login_name("*").is_none());
    assert!(parse_login_name("mmuster*").is_none());
}

#[tokio::test]
async fn without_a_service_account_the_user_binds_directly() {
    let (addr, _) = start(None).await;
    let s = settings(&format!("ldap://{addr}"), json!({ "bindDn": "", "bindPassword": "" }));
    assert!(authenticate(&s, &name("mmuster"), "Sommer-2026!").await.is_ok());
    assert_eq!(authenticate(&s, &name("mmuster"), "falsch").await, Err(DirectoryError::InvalidCredentials));
    // The domain controller refuses the bind of a disabled account.
    assert_eq!(authenticate(&s, &name("egesperrt"), "Sommer-2026!").await, Err(DirectoryError::InvalidCredentials));
    let by_domain = settings(&format!("ldap://{addr}"), json!({ "bindDn": "", "bindPassword": "", "upnSuffix": "" }));
    assert!(authenticate(&by_domain, &name("EXAMPLE\\mmuster"), "Sommer-2026!").await.is_ok());
}

#[tokio::test]
async fn the_second_server_takes_over_when_the_first_is_down() {
    let (addr, _) = start(None).await;
    let s = settings("ldap://127.0.0.1:1", json!({ "urls": ["ldap://127.0.0.1:1", format!("ldap://{addr}")] }));
    assert!(authenticate(&s, &name("mmuster"), "Sommer-2026!").await.is_ok());
}

#[tokio::test]
async fn a_server_that_stops_answering_does_not_hold_the_request() {
    // After the service account bind and the search, the bind as the user is never answered.
    let (addr, stats) = start(None).await;
    stats.hang_after.store(2, Ordering::SeqCst);
    let s = settings(&format!("ldap://{addr}"), json!({ "timeoutSeconds": 2 }));
    let started = std::time::Instant::now();
    let result = authenticate(&s, &name("mmuster"), "Sommer-2026!").await;
    assert!(matches!(result, Err(DirectoryError::Unreachable(_))), "{result:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(20));

    // The same for the lookup and the connection test: the server hangs from the second operation on.
    stats.operations.store(0, Ordering::SeqCst);
    stats.hang_after.store(1, Ordering::SeqCst);
    let started = std::time::Instant::now();
    assert!(matches!(lookup(&s, &name("mmuster")).await, Err(DirectoryError::Unreachable(_))));
    stats.operations.store(0, Ordering::SeqCst);
    assert!(matches!(test_connection(&s).await, Err(DirectoryError::Unreachable(_))));
    assert!(started.elapsed() < std::time::Duration::from_secs(40));
}

#[tokio::test]
async fn a_server_that_accepts_the_connection_and_never_answers_is_unreachable() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    let s = settings(&format!("ldap://{addr}"), json!({ "timeoutSeconds": 2 }));
    assert!(matches!(authenticate(&s, &name("mmuster"), "Sommer-2026!").await, Err(DirectoryError::Unreachable(_))));
}

#[tokio::test]
async fn the_connection_test_reports_the_search() {
    let (addr, _) = start(None).await;
    let s = settings(&format!("ldap://{addr}"), json!({}));
    let report = test_connection(&s).await.unwrap();
    assert!(report.service_account);
    assert_eq!(report.users_found, Some(0));
    assert!(!report.secure);
    let wrong = settings(&format!("ldap://{addr}"), json!({ "bindPassword": "nope" }));
    assert!(matches!(test_connection(&wrong).await, Err(DirectoryError::Misconfigured(_))));
}

// --- TLS ---------------------------------------------------------------------------------------------------

struct Pki {
    ca_pem: String,
    acceptor: tokio_rustls::TlsAcceptor,
}

fn pki(subject_alt: &str) -> Pki {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.distinguished_name.push(DnType::CommonName, "Test CA of the fire brigade");
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::new(ca_params, ca_key);
    let server_key = KeyPair::generate().unwrap();
    let server_params = CertificateParams::new(vec![subject_alt.to_string()]).unwrap();
    let server = server_params.signed_by(&server_key, &issuer).unwrap();
    let chain = vec![server.der().clone()];
    let key = tokio_rustls::rustls::pki_types::PrivateKeyDer::try_from(server_key.serialize_der()).unwrap();
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let config = tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
    Pki { ca_pem: ca.pem(), acceptor: tokio_rustls::TlsAcceptor::from(Arc::new(config)) }
}

#[tokio::test]
async fn ldaps_with_the_own_ca_works_and_without_it_the_certificate_is_refused() {
    let pki = pki("localhost");
    let (addr, _) = start(Some(pki.acceptor.clone())).await;
    let url = format!("ldaps://localhost:{}", addr.port());
    let with_ca = settings(&url, json!({ "caPem": pki.ca_pem }));
    assert!(authenticate(&with_ca, &name("mmuster"), "Sommer-2026!").await.is_ok());
    assert!(test_connection(&with_ca).await.unwrap().secure);
    // The same server without the CA: the certificate is not trusted, no sign-in.
    let without_ca = settings(&url, json!({}));
    assert!(matches!(authenticate(&without_ca, &name("mmuster"), "Sommer-2026!").await, Err(DirectoryError::Unreachable(_))));
    // Another CA does not help either.
    let other = self::pki("localhost");
    let wrong_ca = settings(&url, json!({ "caPem": other.ca_pem }));
    assert!(matches!(authenticate(&wrong_ca, &name("mmuster"), "Sommer-2026!").await, Err(DirectoryError::Unreachable(_))));
}

#[tokio::test]
async fn the_certificate_must_match_the_name_of_the_server() {
    // The certificate is for another host name than the one the URL names.
    let pki = pki("dc-other.example.local");
    let (addr, _) = start(Some(pki.acceptor.clone())).await;
    let s = settings(&format!("ldaps://localhost:{}", addr.port()), json!({ "caPem": pki.ca_pem }));
    assert!(matches!(authenticate(&s, &name("mmuster"), "Sommer-2026!").await, Err(DirectoryError::Unreachable(_))));
}

#[tokio::test]
async fn the_lookup_reports_the_account_without_a_password() {
    let (addr, stats) = start(None).await;
    let s = settings(&format!("ldap://{addr}"), json!({}));
    let report = lookup(&s, &name("EXAMPLE\\mmuster")).await.unwrap();
    assert!(report.found);
    assert_eq!(report.sam_account_name.as_deref(), Some("mmuster"));
    assert_eq!(report.user_principal_name.as_deref(), Some("mmuster@example.local"));
    assert_eq!(report.mail.as_deref(), Some("mmuster@example.org"));
    assert_eq!(report.display_name.as_deref(), Some("MMUSTER"));
    assert!(!report.disabled);
    assert_eq!(report.in_group, None);
    // Only the service account bound: no password of the account was involved.
    assert_eq!(stats.empty_binds.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_lookup_tells_disabled_and_group_membership_and_unknown_accounts() {
    let (addr, _) = start(None).await;
    let s = settings(&format!("ldap://{addr}"), json!({ "groupDn": GROUP_DN }));
    assert!(lookup(&s, &name("egesperrt")).await.unwrap().disabled);
    assert_eq!(lookup(&s, &name("mmuster")).await.unwrap().in_group, Some(true));
    assert_eq!(lookup(&s, &name("nfremd")).await.unwrap().in_group, Some(false));
    let unknown = lookup(&s, &name("niemand")).await.unwrap();
    assert!(!unknown.found);
    assert_eq!(unknown.display_name, None);
    assert_eq!(lookup(&s, &name("doppel")).await, Err(DirectoryError::Ambiguous));
}

#[tokio::test]
async fn the_lookup_needs_the_service_account_and_a_name_cannot_break_out_of_the_filter() {
    let (addr, _) = start(None).await;
    let direct = settings(&format!("ldap://{addr}"), json!({ "bindDn": "", "bindPassword": "" }));
    assert!(matches!(lookup(&direct, &name("mmuster")).await, Err(DirectoryError::Misconfigured(code)) if code == "directory.lookupNeedsServiceAccount"));
    let s = settings(&format!("ldap://{addr}"), json!({}));
    for attempt in ["x)(sAMAccountName=mmuster", "mmuster)", "(mmuster"] {
        if let Some(login) = parse_login_name(attempt) {
            assert!(!lookup(&s, &login).await.unwrap().found, "{attempt}");
        }
    }
}
