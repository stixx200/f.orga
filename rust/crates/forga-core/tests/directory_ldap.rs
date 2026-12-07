//! The directory sign-in against a small LDAP server that behaves like an Active Directory (logon names,
//! `userAccountControl`, `memberOf`, nested groups, TLS with its own CA). This is no real Active Directory: it
//! checks the protocol steps of `forga_core::directory`, not the quirks of a domain controller.

use std::convert::TryFrom;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use forga_core::directory::{authenticate, parse_login_name, test_connection, DirectoryError, DirectorySettings};
use futuresx::{SinkExt, StreamExt};
use ldap3_proto::simple::*;
use ldap3_proto::LdapCodec;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio_util::codec::{FramedRead, FramedWrite};

const BASE: &str = "DC=example,DC=local";
const SERVICE_DN: &str = "CN=svc-forga,OU=Dienstkonten,DC=example,DC=local";
const SERVICE_PW: &str = "service-secret";
const GROUP_DN: &str = "CN=f.orga,OU=Gruppen,DC=example,DC=local";
const OUTER_GROUP_DN: &str = "CN=Feuerwehr,OU=Gruppen,DC=example,DC=local";

#[derive(Clone)]
struct Account {
    dn: &'static str,
    sam: &'static str,
    upn: &'static str,
    password: &'static str,
    uac: u32,
    member_of: Vec<&'static str>,
    /// Groups through nesting (what the matching rule "in chain" finds).
    chain: Vec<&'static str>,
}

fn accounts() -> Vec<Account> {
    vec![
        Account { dn: "CN=Max Muster,OU=Benutzer,DC=example,DC=local", sam: "mmuster", upn: "mmuster@example.local", password: "Sommer-2026!", uac: 512, member_of: vec![GROUP_DN], chain: vec![GROUP_DN] },
        Account { dn: "CN=Erika Gesperrt,OU=Benutzer,DC=example,DC=local", sam: "egesperrt", upn: "egesperrt@example.local", password: "Sommer-2026!", uac: 514, member_of: vec![GROUP_DN], chain: vec![GROUP_DN] },
        Account { dn: "CN=Nora Fremd,OU=Benutzer,DC=example,DC=local", sam: "nfremd", upn: "nfremd@example.local", password: "Sommer-2026!", uac: 512, member_of: vec![], chain: vec![] },
        Account { dn: "CN=Gabi Geschachtelt,OU=Benutzer,DC=example,DC=local", sam: "ggeschachtelt", upn: "ggeschachtelt@example.local", password: "Sommer-2026!", uac: 512, member_of: vec![OUTER_GROUP_DN], chain: vec![OUTER_GROUP_DN, GROUP_DN] },
        // Two entries with the same logon name: the filter is ambiguous.
        Account { dn: "CN=Doppel A,OU=Benutzer,DC=example,DC=local", sam: "doppel", upn: "doppel-a@example.local", password: "Sommer-2026!", uac: 512, member_of: vec![], chain: vec![] },
        Account { dn: "CN=Doppel B,OU=Archiv,DC=example,DC=local", sam: "doppel", upn: "doppel-b@example.local", password: "Sommer-2026!", uac: 512, member_of: vec![], chain: vec![] },
    ]
}

#[derive(Default)]
struct Stats {
    /// Binds with an empty password (a real server treats them as anonymous and accepts them).
    empty_binds: AtomicUsize,
    binds: AtomicUsize,
}

fn eq(value: &str, other: &str) -> bool {
    value.eq_ignore_ascii_case(other)
}

fn matches(filter: &LdapFilter, a: &Account) -> bool {
    match filter {
        LdapFilter::And(list) => list.iter().all(|f| matches(f, a)),
        LdapFilter::Or(list) => list.iter().any(|f| matches(f, a)),
        LdapFilter::Not(inner) => !matches(inner, a),
        LdapFilter::Equality(attr, value) => match attr.to_ascii_lowercase().as_str() {
            "objectclass" => eq(value, "user") || eq(value, "person"),
            "samaccountname" => eq(value, a.sam),
            "userprincipalname" => eq(value, a.upn),
            "distinguishedname" => eq(value, a.dn),
            _ => false,
        },
        LdapFilter::Present(attr) => matches!(attr.to_ascii_lowercase().as_str(), "objectclass" | "samaccountname"),
        LdapFilter::Extensible(rule) => {
            // memberOf:1.2.840.113556.1.4.1941:=<group dn>
            rule.matching_rule.as_deref() == Some("1.2.840.113556.1.4.1941")
                && rule.type_.as_deref().is_some_and(|t| eq(t, "memberOf"))
                && a.chain.iter().any(|g| eq(g, &rule.match_value))
        }
        _ => false,
    }
}

fn entry(a: &Account) -> LdapSearchResultEntry {
    let attr = |name: &str, values: Vec<String>| LdapPartialAttribute { atype: name.to_string(), vals: values.into_iter().map(String::into_bytes).collect() };
    LdapSearchResultEntry {
        dn: a.dn.to_string(),
        attributes: vec![
            attr("objectClass", vec!["top".into(), "person".into(), "user".into()]),
            attr("sAMAccountName", vec![a.sam.to_string()]),
            attr("userPrincipalName", vec![a.upn.to_string()]),
            attr("mail", vec![format!("{}@example.org", a.sam)]),
            attr("displayName", vec![a.sam.to_uppercase()]),
            attr("userAccountControl", vec![a.uac.to_string()]),
            attr("memberOf", a.member_of.iter().map(|g| g.to_string()).collect()),
        ],
    }
}

async fn serve_client<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(stream: S, stats: Arc<Stats>) {
    let (r, w) = tokio::io::split(stream);
    let mut reqs = FramedRead::new(r, LdapCodec::default());
    let mut resp = FramedWrite::new(w, LdapCodec::default());
    while let Some(msg) = reqs.next().await {
        let Ok(op) = msg.map_err(|_| ()).and_then(ServerOps::try_from) else { return };
        let out: Vec<LdapMsg> = match op {
            ServerOps::SimpleBind(b) => {
                stats.binds.fetch_add(1, Ordering::SeqCst);
                if b.pw.is_empty() {
                    stats.empty_binds.fetch_add(1, Ordering::SeqCst);
                    // Like a real server: an unauthenticated bind succeeds.
                    vec![b.gen_success()]
                } else if (eq(&b.dn, SERVICE_DN) && b.pw == SERVICE_PW) || accounts().iter().any(|a| (eq(&b.dn, a.dn) || eq(&b.dn, a.upn) || eq(&b.dn, &format!("EXAMPLE\\{}", a.sam))) && b.pw == a.password && a.uac & 2 == 0) {
                    vec![b.gen_success()]
                } else {
                    vec![b.gen_invalid_cred()]
                }
            }
            ServerOps::Search(s) => {
                let mut out: Vec<LdapMsg> = accounts()
                    .iter()
                    .filter(|a| match s.scope {
                        LdapSearchScope::Base => eq(&s.base, a.dn),
                        _ => s.base.to_ascii_lowercase().ends_with(&BASE.to_ascii_lowercase()),
                    })
                    .filter(|a| matches(&s.filter, a))
                    .map(|a| s.gen_result_entry(entry(a)))
                    .collect();
                out.push(s.gen_success());
                out
            }
            ServerOps::Unbind(_) => return,
            ServerOps::Abandon { .. } => continue,
            ServerOps::Compare(c) => vec![c.gen_compare_false()],
            ServerOps::Whoami(w) => vec![w.gen_success("")],
        };
        for m in out {
            if resp.send(m).await.is_err() {
                return;
            }
        }
        if resp.flush().await.is_err() {
            return;
        }
    }
}

/// Starts the server on a free port; with `tls` the connections are wrapped in TLS with the given acceptor.
async fn start(tls: Option<tokio_rustls::TlsAcceptor>) -> (SocketAddr, Arc<Stats>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stats = Arc::new(Stats::default());
    let shared = stats.clone();
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else { continue };
            let stats = shared.clone();
            match tls.clone() {
                Some(acceptor) => {
                    tokio::spawn(async move {
                        if let Ok(stream) = acceptor.accept(socket).await {
                            serve_client(stream, stats).await;
                        }
                    });
                }
                None => {
                    tokio::spawn(serve_client(socket, stats));
                }
            }
        }
    });
    (addr, stats)
}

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
    let server_key = KeyPair::generate().unwrap();
    let server_params = CertificateParams::new(vec![subject_alt.to_string()]).unwrap();
    let server = server_params.signed_by(&server_key, &ca, &ca_key).unwrap();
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
