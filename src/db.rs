//! Postgres pool creation and schema readiness checks.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::Context;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};

use crate::{MIGRATOR, config::Config};

/// Connects to Postgres using `DATABASE_URL` (or the configured env name).
pub async fn connect(config: &Config) -> anyhow::Result<PgPool> {
    let url = config.database_url()?;
    let options: PgConnectOptions = url
        .parse()
        .context("DATABASE_URL is not a valid Postgres URL")?;

    let pool = PgPoolOptions::new()
        .max_connections(config.database.max_connections)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with(options)
        .await
        .context("cannot connect to Postgres")?;

    tracing::info!(
        max_connections = config.database.max_connections,
        "postgres pool ready"
    );
    Ok(pool)
}

/// Verifies every embedded migration has been applied successfully.
///
/// This is a readiness check, not a migration path: neither the API nor the
/// worker applies schema changes at startup.
pub async fn schema_status(pool: &PgPool) -> Result<(), String> {
    let applied: Vec<i64> = sqlx::query_scalar(
        "SELECT version FROM _sqlx_migrations WHERE success = true ORDER BY version",
    )
    .fetch_all(pool)
    .await
    .map_err(|err| format!("migration history unavailable: {err}"))?;

    let applied: HashSet<i64> = applied.into_iter().collect();
    let mut missing: Vec<i64> = MIGRATOR
        .iter()
        .map(|migration| migration.version)
        .filter(|version| !applied.contains(version))
        .collect();
    missing.sort_unstable();

    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!("pending migrations: {missing:?}"))
    }
}

/// Applies all embedded migrations. `notifier-migrate` is the only caller.
///
/// Returns the number of embedded migrations; sqlx skips ones already recorded,
/// so a second run is a no-op.
pub async fn migrate(pool: &PgPool) -> anyhow::Result<usize> {
    MIGRATOR.run(pool).await.context("migration run failed")?;
    Ok(MIGRATOR.iter().count())
}
