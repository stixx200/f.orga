//! Info-terminal HTTP routes (terminal list/writes in `write`; kiosk in `kiosk`).

mod audit_references;
mod kiosk;
mod write;

/// Nest info-terminal history permissions.
pub fn register_history() {
    forga_core::history_api::register_permission("info_terminal.terminal", "info-terminal.read");
}

/// Registers info-terminal audit reference resolvers.
pub fn register_audit_references() {
    audit_references::register_audit_references();
}

use axum::Router;
use forga_core::auth::AuthState;

pub fn routes(auth: AuthState) -> Router {
    Router::new()
        .merge(write::routes(auth.clone()))
        .merge(kiosk::routes(auth))
}

#[cfg(test)]
mod router_tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use forga_core::auth::AuthState;
    use forga_core::{Config, Db};

    /// Building the router panics when two routes overlap (e.g. a read and a write handler of one path).
    #[tokio::test]
    async fn router_builds() {
        let pool = sqlx::PgPool::connect_lazy("postgres://forga:forga@127.0.0.1:1/forga").expect("lazy pool");
        let auth = AuthState {
            db: Db { pool },
            config: Arc::new(Config {
                database_url: String::new(),
                stage: "test".into(),
                public_url: None,
                trust_proxy: None,
                secure_cookies: false,
                secret_key: None,
                setup_token: None,
                listen: String::new(),
                rust_modules: HashSet::new(),
                login_lock: false,
            }),
        };
        let _ = super::routes(auth);
    }
}
