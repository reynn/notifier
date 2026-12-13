//! Shared library for the notifier API, worker, and migration binaries.

pub mod api;
pub mod config;
pub mod db;
pub mod error;
pub mod shutdown;
pub mod telemetry;

/// Embedded migrations. `notifier-migrate` applies them; the API and worker
/// only verify that all of them have been applied.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");
