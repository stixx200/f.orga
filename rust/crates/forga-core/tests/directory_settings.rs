//! The settings section `directory`: validation on write, defaults on read, the secret stays out of the view.

use forga_core::settings_defaults::{apply, is_known_section, parse};
use serde_json::json;

#[test]
fn the_section_is_known_and_has_defaults() {
    assert!(is_known_section("directory"));
    let view = apply("directory", None).unwrap();
    assert_eq!(view["enabled"], false);
    assert_eq!(view["startTls"], true);
    assert_eq!(view["allowInsecure"], false);
    assert_eq!(view["mode"], "listed");
    assert_eq!(view["timeoutSeconds"], 10);
    assert_eq!(view["userFilter"], "(&(objectClass=user)(sAMAccountName={username}))");
    assert_eq!(view["urls"], json!([]));
    assert_eq!(view["users"], json!([]));
    // The view never carries the password of the service account.
    assert!(view.get("bindPassword").is_none());
}

#[test]
fn a_valid_section_is_accepted_and_keeps_the_write_only_secret() {
    let body = json!({
        "enabled": true,
        "urls": ["ldaps://dc1.example.local:636", "ldaps://dc2.example.local:636"],
        "baseDn": "DC=example,DC=local",
        "bindDn": "CN=svc-forga,OU=Dienstkonten,DC=example,DC=local",
        "bindPassword": "service-secret",
        "domain": "EXAMPLE",
        "upnSuffix": "example.local",
        "groupDn": "CN=f.orga,OU=Gruppen,DC=example,DC=local",
        "nestedGroups": true,
        "mode": "all",
    });
    let stored = parse("directory", &body).unwrap();
    assert_eq!(stored["mode"], "all");
    assert_eq!(stored["bindPassword"], "service-secret");
    assert_eq!(stored["urls"].as_array().unwrap().len(), 2);
}

#[test]
fn invalid_sections_are_refused() {
    let paths = |body: serde_json::Value| -> Vec<String> {
        parse("directory", &body).unwrap_err().iter().map(|i| i["path"].as_str().unwrap_or("").to_string()).collect()
    };
    // A filter without the place for the logon name.
    assert!(paths(json!({ "userFilter": "(sAMAccountName=*)" })).contains(&"userFilter".to_string()));
    // Plain LDAP without StartTLS and without the explicit switch.
    assert!(paths(json!({ "urls": ["ldap://dc1"], "startTls": false })).contains(&"allowInsecure".to_string()));
    assert!(parse("directory", &json!({ "urls": ["ldap://dc1"], "startTls": false, "allowInsecure": true })).is_ok());
    assert!(parse("directory", &json!({ "urls": ["ldap://dc1"], "startTls": true })).is_ok());
    // Other schemes.
    assert!(paths(json!({ "urls": ["http://dc1"] })).contains(&"urls.0".to_string()));
    // Ranges and values.
    assert!(!paths(json!({ "timeoutSeconds": 1 })).is_empty());
    assert!(!paths(json!({ "mode": "everybody" })).is_empty());
}

#[test]
fn switched_on_the_section_needs_what_the_directory_cannot_work_without() {
    let paths = |body: serde_json::Value| -> Vec<String> {
        parse("directory", &body).err().unwrap_or_default().iter().map(|i| i["path"].as_str().unwrap_or("").to_string()).collect()
    };
    // Switched off, anything incomplete may be saved.
    assert!(paths(json!({ "enabled": false, "urls": [] })).is_empty());
    assert!(paths(json!({ "enabled": true, "urls": [] })).contains(&"urls".to_string()));
    // A service account needs the search base.
    let missing = paths(json!({ "enabled": true, "urls": ["ldaps://dc1"], "bindDn": "CN=svc", "bindPassword": "x" }));
    assert_eq!(missing, vec!["baseDn".to_string()]);
    // Without a service account the domain or the UPN suffix is needed.
    assert!(paths(json!({ "enabled": true, "urls": ["ldaps://dc1"] })).contains(&"domain".to_string()));
    assert!(paths(json!({ "enabled": true, "urls": ["ldaps://dc1"], "upnSuffix": "example.local" })).is_empty());
}
