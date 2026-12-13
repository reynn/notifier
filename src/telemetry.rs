//! Structured logging setup shared by all binaries.

use std::env;

use tracing_subscriber::EnvFilter;

/// Initializes tracing. Logs are human-readable by default and JSON when
/// `NOTIFIER_LOG_FORMAT=json`, which is what containers use.
pub fn init(service: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let json = env::var("NOTIFIER_LOG_FORMAT")
        .map(|value| value.eq_ignore_ascii_case("json"))
        .unwrap_or(false);

    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true);

    if json {
        builder.json().with_current_span(true).init();
    } else {
        builder.init();
    }

    tracing::info!(service, "telemetry initialized");
}
