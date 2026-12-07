//! MP-Feuer HTTP routes (runs, mappings, exports; writes and the background worker in `write`).

mod archive;
mod audit_references;
mod export;
mod person_data;
mod readers;
mod write;

/// Registers MP-Feuer `describePerson` / erasure handlers.
pub fn register_person_data() {
    person_data::register_person_data();
}

/// Nest `ExportRegistry.register('mp-feuer', …)`.
pub fn register_export() {
    export::register_export();
}

/// Registers MP-Feuer audit reference resolvers.
pub fn register_audit_references() {
    audit_references::register_audit_references();
}

/// Nest MP-Feuer history permissions.
pub fn register_history() {
    forga_core::history_api::register_permission("mp_feuer.run", "mp-feuer.read");
    forga_core::history_api::register_permission("mp_feuer.mapping", "mp-feuer.read");
}

use forga_core::auth::AuthState;
use forga_core::import_run::ImportRunners;
use axum::Router;

/// `runners`: the import runners the worker feeds the rows of a run into (same set as the table import).
pub fn routes(auth: AuthState, runners: ImportRunners) -> Router {
    write::routes(auth, runners, forga_core::jobs::MpFeuerRuns::new())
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
        let _ = super::routes(auth, forga_core::import_run::ImportRunners::default());
    }
}
