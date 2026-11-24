//! Core runtime: config, database, auth, errors, HTTP routes (Phase 1).

pub mod auth;
pub mod config;
pub mod crypto;
pub mod db;
pub mod error;
pub mod import_normalize;
pub mod import_parse;
pub mod imports;
pub mod password;
pub mod rate_limits;
pub mod routes;
pub mod totp;

pub use config::Config;
pub use db::Db;
pub use error::{ApiResult, ForgaError};
pub use routes::router;
