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
mod kiosk_guard_tests {
    /// Nest `StepUpCheck`: public (kiosk) endpoints have no user session and cannot ask for the second factor, so they
    /// must not require a permission with step-up. The Rust kiosk authenticates by the device only; no handler of the
    /// kiosk may look at a user session, a permission or a step-up.
    #[test]
    fn kiosk_endpoints_require_no_user_permission_and_no_step_up() {
        for (file, source) in [
            ("kiosk/mod.rs", include_str!("kiosk/mod.rs")),
            ("kiosk/service.rs", include_str!("kiosk/service.rs")),
            ("kiosk/terminal_auth.rs", include_str!("kiosk/terminal_auth.rs")),
        ] {
            for forbidden in ["require_permission", "require_user", "step_up", "is_step_up_permission", "can_in(", "AuthedUser"] {
                assert!(!source.contains(forbidden), "{file} uses {forbidden}");
            }
        }
    }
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
