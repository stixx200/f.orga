//! A small LDAP server that behaves like an Active Directory (logon names, `userAccountControl`, `memberOf`, nested
//! groups). Used by the tests of the directory sign-in and by the example `fake_directory` that the integration
//! tests of the server start.

use std::convert::TryFrom;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futuresx::{SinkExt, StreamExt};
use ldap3_proto::simple::*;
use ldap3_proto::LdapCodec;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio_util::codec::{FramedRead, FramedWrite};

pub const BASE: &str = "DC=example,DC=local";
pub const SERVICE_DN: &str = "CN=svc-forga,OU=Dienstkonten,DC=example,DC=local";
pub const SERVICE_PW: &str = "service-secret";
pub const GROUP_DN: &str = "CN=f.orga,OU=Gruppen,DC=example,DC=local";
pub const OUTER_GROUP_DN: &str = "CN=Feuerwehr,OU=Gruppen,DC=example,DC=local";

#[derive(Clone)]
pub struct Account {
    pub dn: &'static str,
    pub sam: &'static str,
    pub upn: &'static str,
    pub password: &'static str,
    pub uac: u32,
    pub member_of: Vec<&'static str>,
    /// Groups through nesting (what the matching rule "in chain" finds).
    pub chain: Vec<&'static str>,
}

pub fn accounts() -> Vec<Account> {
    vec![
        Account { dn: "CN=Max Muster,OU=Benutzer,DC=example,DC=local", sam: "mmuster", upn: "mmuster@example.local", password: "Sommer-2026!", uac: 512, member_of: vec![GROUP_DN], chain: vec![GROUP_DN] },
        Account { dn: "CN=Erika Gesperrt,OU=Benutzer,DC=example,DC=local", sam: "egesperrt", upn: "egesperrt@example.local", password: "Sommer-2026!", uac: 514, member_of: vec![GROUP_DN], chain: vec![GROUP_DN] },
        Account { dn: "CN=Nora Fremd,OU=Benutzer,DC=example,DC=local", sam: "nfremd", upn: "nfremd@example.local", password: "Sommer-2026!", uac: 512, member_of: vec![], chain: vec![] },
        Account { dn: "CN=Gabi Geschachtelt,OU=Benutzer,DC=example,DC=local", sam: "ggeschachtelt", upn: "ggeschachtelt@example.local", password: "Sommer-2026!", uac: 512, member_of: vec![OUTER_GROUP_DN], chain: vec![OUTER_GROUP_DN, GROUP_DN] },
        // An account of the directory that no f.orga account carries.
        Account { dn: "CN=Ivy Intern,OU=Benutzer,DC=example,DC=local", sam: "ivy", upn: "ivy@example.local", password: "Sommer-2026!", uac: 512, member_of: vec![], chain: vec![] },
        // Two entries with the same logon name: the filter is ambiguous.
        Account { dn: "CN=Doppel A,OU=Benutzer,DC=example,DC=local", sam: "doppel", upn: "doppel-a@example.local", password: "Sommer-2026!", uac: 512, member_of: vec![], chain: vec![] },
        Account { dn: "CN=Doppel B,OU=Archiv,DC=example,DC=local", sam: "doppel", upn: "doppel-b@example.local", password: "Sommer-2026!", uac: 512, member_of: vec![], chain: vec![] },
    ]
}

#[derive(Default)]
pub struct Stats {
    /// Binds with an empty password (a real server treats them as anonymous and accepts them).
    pub empty_binds: AtomicUsize,
    pub binds: AtomicUsize,
    /// Operations seen so far (all connections).
    pub operations: AtomicUsize,
    /// From this many operations on the server stops answering (0: never): a domain controller that hangs.
    pub hang_after: AtomicUsize,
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

pub async fn serve_client<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(stream: S, stats: Arc<Stats>) {
    let (r, w) = tokio::io::split(stream);
    let mut reqs = FramedRead::new(r, LdapCodec::default());
    let mut resp = FramedWrite::new(w, LdapCodec::default());
    while let Some(msg) = reqs.next().await {
        let Ok(op) = msg.map_err(|_| ()).and_then(ServerOps::try_from) else { return };
        let seen = stats.operations.fetch_add(1, Ordering::SeqCst);
        let hang = stats.hang_after.load(Ordering::SeqCst);
        if hang > 0 && seen >= hang {
            std::future::pending::<()>().await;
        }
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
pub async fn start(tls: Option<tokio_rustls::TlsAcceptor>) -> (SocketAddr, Arc<Stats>) {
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

