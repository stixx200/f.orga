//! Environment configuration (same variables as Nest / docker/compose.yml).

use std::collections::HashSet;
use std::env;

#[derive(Debug, Clone)]
pub struct Config {
    pub database_url: String,
    pub stage: String,
    pub public_url: Option<String>,
    pub trust_proxy: Option<String>,
    pub secure_cookies: bool,
    pub secret_key: Option<String>,
    pub setup_token: Option<String>,
    pub listen: String,
    /// Modules served by this Rust process (strangler). Empty = core auth routes only.
    pub rust_modules: HashSet<String>,
    pub login_lock: bool,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let database_url = env::var("DATABASE_URL")
            .map_err(|_| anyhow::anyhow!("DATABASE_URL is required"))?;
        // Nest `forgaStage`: unset = development; an unknown value stops the start (a typo must not turn a
        // production system into a development one).
        let stage = env::var("FORGA_STAGE").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "development".into());
        if !["production", "test", "development"].contains(&stage.as_str()) {
            anyhow::bail!("FORGA_STAGE must be one of production, test, development, not \"{stage}\".");
        }
        let public_url = env::var("FORGA_PUBLIC_URL").ok().filter(|s| !s.is_empty());
        let trust_proxy = env::var("FORGA_TRUST_PROXY").ok().filter(|s| !s.is_empty());
        let secure_cookies = env::var("FORGA_SECURE_COOKIES")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);
        // Nest `CookiePolicy`: an https address makes cookies `Secure` too, but that address comes from the setting
        // `brigade.publicUrl` first (see `express_cookie_order`), not from the environment alone.
        let secret_key = env::var("FORGA_SECRET_KEY").ok().filter(|s| !s.is_empty());
        let setup_token = env::var("FORGA_SETUP_TOKEN").ok().filter(|s| !s.is_empty());
        let port = env::var("PORT").unwrap_or_else(|_| "3002".into());
        let listen = env::var("FORGA_LISTEN").unwrap_or_else(|_| format!("0.0.0.0:{port}"));
        let rust_modules = env::var("FORGA_RUST_MODULES")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let login_lock = env::var("FORGA_LOGIN_LOCK")
            .map(|v| v != "off")
            .unwrap_or(true);
        Ok(Self {
            database_url,
            stage,
            public_url,
            trust_proxy,
            secure_cookies,
            secret_key,
            setup_token,
            listen,
            rust_modules,
            login_lock,
        })
    }
}
