//! Calendar URL import (Nest `url-fetch.ts`): SSRF checks, fetch, display masking.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use reqwest::redirect::Policy;
use reqwest::Url;

/// Refused or failed URL import; `code` matches Nest `imports.*`.
#[derive(Debug, Clone)]
pub struct UrlImportError {
    pub code: &'static str,
    pub params: Option<serde_json::Value>,
}

impl UrlImportError {
    fn new(code: &'static str) -> Self {
        Self { code, params: None }
    }

    fn with_params(code: &'static str, params: serde_json::Value) -> Self {
        Self {
            code,
            params: Some(params),
        }
    }
}

/// Whether an IP is loopback, link-local, private, multicast, reserved or unspecified (Nest `isPrivateAddress`).
pub fn is_private_address(address: &str) -> bool {
    let Ok(ip) = address.parse::<IpAddr>() else {
        return true;
    };
    match ip {
        IpAddr::V4(v4) => ipv4_forbidden(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return ipv4_forbidden(v4);
            }
            ipv6_forbidden(v6)
        }
    }
}

fn ipv4_forbidden(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    // 0.0.0.0/8
    if o[0] == 0 {
        return true;
    }
    // 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16
    if ip.is_private() {
        return true;
    }
    // 100.64.0.0/10
    if o[0] == 100 && (o[1] & 0xc0) == 64 {
        return true;
    }
    // 127.0.0.0/8
    if ip.is_loopback() {
        return true;
    }
    // 169.254.0.0/16
    if ip.is_link_local() {
        return true;
    }
    // 192.0.0.0/24
    if o[0] == 192 && o[1] == 0 && o[2] == 0 {
        return true;
    }
    // 198.18.0.0/15
    if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
        return true;
    }
    // 224.0.0.0/4 multicast, 240.0.0.0/4 reserved/broadcast
    if o[0] >= 224 {
        return true;
    }
    false
}

fn ipv6_forbidden(ip: Ipv6Addr) -> bool {
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
        return true;
    }
    let s = ip.segments();
    // fe80::/10 link-local
    if (s[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // fec0::/10 site-local (deprecated)
    if (s[0] & 0xffc0) == 0xfec0 {
        return true;
    }
    // fc00::/7 unique local
    if (s[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // 64:ff9b:1::/48 local-use NAT64
    if s[0] == 0x64 && s[1] == 0xff9b && s[2] == 0x1 {
        return true;
    }
    false
}

/// Maps `webcal://` → `http://` and `webcals://` → `https://` (Nest `calendarUrl`).
fn rewrite_webcal(raw: &str) -> String {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    // Case-insensitive prefix replace like Nest `/^webcal(s?):\/\//i`.
    if bytes.len() >= 10 && trimmed[..10].eq_ignore_ascii_case("webcals://") {
        return format!("https://{}", &trimmed[10..]);
    }
    if bytes.len() >= 9 && trimmed[..9].eq_ignore_ascii_case("webcal://") {
        return format!("http://{}", &trimmed[9..]);
    }
    trimmed.to_string()
}

/// `https://` / `http://` / `webcal://` / `webcals://`.
pub fn calendar_url(raw: &str) -> Result<Url, UrlImportError> {
    let text = rewrite_webcal(raw);
    let url = Url::parse(&text).map_err(|_| UrlImportError::new("imports.urlInvalid"))?;
    let host_ok = url.host_str().map(|h| !h.is_empty()).unwrap_or(false);
    if (url.scheme() != "https" && url.scheme() != "http") || !host_ok || text.len() > 2048 {
        return Err(UrlImportError::new("imports.urlInvalid"));
    }
    Ok(url)
}

/// Scheme and host only; path/query/userinfo stay out (token safety). Nest `displayUrl`.
pub fn display_url(raw: &str) -> Result<String, UrlImportError> {
    let parsed = calendar_url(raw)?;
    let host = match parsed.port() {
        Some(port) => format!("{}:{port}", parsed.host_str().unwrap_or("")),
        None => parsed.host_str().unwrap_or("").to_string(),
    };
    let path = if parsed.path().len() > 1 || parsed.query().is_some() {
        "/…"
    } else {
        ""
    };
    Ok(format!("{}://{host}{path}", parsed.scheme()))
}

pub struct FetchedCalendar {
    pub text: String,
    pub url: Url,
}

fn allow_private_from_env() -> bool {
    std::env::var("FORGA_IMPORT_URL_ALLOW_PRIVATE")
        .map(|v| v == "true")
        .unwrap_or(false)
}

/// Fetches an iCalendar file server-side (Nest `fetchCalendar`).
pub async fn fetch_calendar(raw: &str) -> Result<FetchedCalendar, UrlImportError> {
    fetch_calendar_opts(raw, allow_private_from_env(), 15_000, 10 * 1024 * 1024, 3).await
}

pub async fn fetch_calendar_opts(
    raw: &str,
    allow_private: bool,
    timeout_ms: u64,
    max_bytes: usize,
    max_redirects: u32,
) -> Result<FetchedCalendar, UrlImportError> {
    let mut url = calendar_url(raw)?;
    for redirects in 0..=max_redirects {
        let (host, address) = allowed_address(&url, allow_private).await?;
        let port = url.port_or_known_default().unwrap_or(80);
        let socket = SocketAddr::new(address, port);
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_millis(timeout_ms))
            .resolve(&host, socket)
            .build()
            .map_err(|_| UrlImportError::new("imports.urlUnreachable"))?;

        let response = client
            .get(url.clone())
            .header("accept", "text/calendar, */*;q=0.5")
            .header("user-agent", "f.orga calendar import")
            .send()
            .await
            .map_err(|_| UrlImportError::new("imports.urlUnreachable"))?;

        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let Some(location) = location else {
                return Err(UrlImportError::with_params(
                    "imports.urlHttpStatus",
                    serde_json::json!({ "status": status }),
                ));
            };
            if redirects >= max_redirects {
                return Err(UrlImportError::new("imports.urlTooManyRedirects"));
            }
            url = Url::parse(&location)
                .or_else(|_| url.join(&location))
                .map_err(|_| UrlImportError::new("imports.urlInvalid"))
                .and_then(|u| calendar_url(u.as_str()))?;
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(UrlImportError::with_params(
                "imports.urlHttpStatus",
                serde_json::json!({ "status": status }),
            ));
        }
        if let Some(len) = response.content_length() {
            if len as usize > max_bytes {
                return Err(UrlImportError::new("imports.urlTooLarge"));
            }
        }
        let mut body = Vec::new();
        let mut response = response;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| UrlImportError::new("imports.urlUnreachable"))?
        {
            if body.len() + chunk.len() > max_bytes {
                return Err(UrlImportError::new("imports.urlTooLarge"));
            }
            body.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&body).into_owned();
        let trimmed = text.trim_start_matches('\u{feff}');
        let start = trimmed.trim_start();
        if !start.to_ascii_uppercase().starts_with("BEGIN:VCALENDAR") {
            return Err(UrlImportError::new("imports.urlNotCalendar"));
        }
        return Ok(FetchedCalendar { text, url });
    }
    Err(UrlImportError::new("imports.urlTooManyRedirects"))
}

async fn allowed_address(url: &Url, allow_private: bool) -> Result<(String, IpAddr), UrlImportError> {
    let host = url
        .host_str()
        .ok_or_else(|| UrlImportError::new("imports.urlInvalid"))?;
    let host = host.trim_start_matches('[').trim_end_matches(']').to_string();
    let addresses: Vec<IpAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![ip]
    } else {
        let port = url.port_or_known_default().unwrap_or(80);
        match tokio::net::lookup_host((host.as_str(), port)).await {
            Ok(iter) => iter.map(|s| s.ip()).collect(),
            Err(_) => return Err(UrlImportError::new("imports.urlUnreachable")),
        }
    };
    if addresses.is_empty() {
        return Err(UrlImportError::new("imports.urlUnreachable"));
    }
    if !allow_private && addresses.iter().any(|a| is_private_address(&a.to_string())) {
        return Err(UrlImportError::with_params(
            "imports.urlForbidden",
            serde_json::json!({ "host": url.host_str().unwrap_or("") }),
        ));
    }
    Ok((host, addresses[0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_ipv4() {
        for a in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.178.1",
            "169.254.169.254",
            "0.0.0.0",
            "224.0.0.1",
            "100.64.0.1",
            "255.255.255.255",
        ] {
            assert!(is_private_address(a), "{a}");
        }
        for a in ["8.8.8.8", "172.32.0.1", "192.169.0.1"] {
            assert!(!is_private_address(a), "{a}");
        }
    }

    #[test]
    fn private_ipv6() {
        for a in [
            "::1",
            "::",
            "fe80::1",
            "fd12:3456::1",
            "fc00::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:7f00:1",
            "::ffff:c0a8:101",
        ] {
            assert!(is_private_address(a), "{a}");
        }
        assert!(!is_private_address("2a00:1450:4001:80b::200e"));
        assert!(!is_private_address("::ffff:8.8.8.8"));
        assert!(is_private_address("example.org"));
    }

    #[test]
    fn webcal_and_display() {
        assert_eq!(
            calendar_url("webcal://calendar.example.org/evd.ics").unwrap().as_str(),
            "http://calendar.example.org/evd.ics"
        );
        assert_eq!(
            calendar_url(" WEBCALS://calendar.example.org/evd.ics ").unwrap().scheme(),
            "https"
        );
        assert_eq!(
            display_url(
                "https://user:secret@calendar.google.com/calendar/ical/x/private-abc/basic.ics?token=1"
            )
            .unwrap(),
            "https://calendar.google.com/…"
        );
        assert_eq!(
            display_url("webcal://calendar.example.org:8443").unwrap(),
            "http://calendar.example.org:8443"
        );
        assert!(calendar_url("ftp://example.org/evd.ics").is_err());
    }
}
