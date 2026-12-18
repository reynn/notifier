//! Shared library for the notifier API, worker, and migration binaries.

pub mod api;
pub mod auth;
pub mod config;
pub mod db;
pub mod domain;
pub mod error;
pub mod metrics;
pub mod providers;
pub mod queue;
pub mod rate_limit;
pub mod routing;
pub mod shutdown;
pub mod store;
pub mod telemetry;
pub mod templates;

/// Embedded migrations. `notifier-migrate` applies them; the API and worker
/// only verify that all of them have been applied.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");
