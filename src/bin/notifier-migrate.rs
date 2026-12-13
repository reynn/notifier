//! Migration binary.
//!
//! Applies the embedded schema and seed migrations under sqlx's advisory lock,
//! then exits. Neither the API nor the worker runs migrations automatically.

use anyhow::Context;
use notifier::{config::Config, db, telemetry};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    telemetry::init("notifier-migrate");

    let config = Config::load().context("configuration rejected")?;
    let pool = db::connect(&config).await?;

    let executed = db::migrate(&pool).await?;
    tracing::info!(executed, "migrations applied");

    db::schema_status(&pool)
        .await
        .map_err(anyhow::Error::msg)
        .context("schema is not current after migrating")?;

    pool.close().await;
    tracing::info!("notifier-migrate finished");
    Ok(())
}
