//! HTTP surface for the API and worker health probes.
//!
//! Phase 0 exposes only unauthenticated liveness and readiness. Business
//! routes are added in later phases and hang off the same router.

use std::sync::Arc;
use std::time::Duration;

use axum::{Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::get};
use serde_json::{Map, json};
use sqlx::PgPool;
use tower_http::{
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    trace::TraceLayer,
};

use crate::{
    config::{Config, Role},
    db,
};

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub pool: PgPool,
    pub role: Role,
}

impl AppState {
    pub fn new(config: Arc<Config>, pool: PgPool, role: Role) -> Self {
        Self { config, pool, role }
    }
}

/// Router used by both processes. The API will add routes here in phase 1;
/// the worker only ever serves the two probes.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .with_state(state)
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(TraceLayer::new_for_http())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
}

/// Liveness only: the process event loop is running.
async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

/// Readiness: database reachable, schema current, configuration resolvable.
async fn readyz(State(state): State<AppState>) -> impl IntoResponse {
    let mut checks = Map::new();
    let mut ready = true;

    let config_problems = state.config.readiness_problems(state.role);
    if config_problems.is_empty() {
        checks.insert("config".to_string(), json!("ok"));
    } else {
        ready = false;
        checks.insert("config".to_string(), json!(config_problems));
    }

    let ping = tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&state.pool),
    )
    .await;

    let database_ok = match ping {
        Ok(Ok(_)) => {
            checks.insert("database".to_string(), json!("ok"));
            true
        }
        Ok(Err(err)) => {
            ready = false;
            checks.insert(
                "database".to_string(),
                json!(format!("query failed: {err}")),
            );
            false
        }
        Err(_) => {
            ready = false;
            checks.insert("database".to_string(), json!("ping timed out"));
            false
        }
    };

    if database_ok {
        match tokio::time::timeout(Duration::from_secs(2), db::schema_status(&state.pool)).await {
            Ok(Ok(())) => {
                checks.insert("schema".to_string(), json!("current"));
            }
            Ok(Err(err)) => {
                ready = false;
                checks.insert("schema".to_string(), json!(err));
            }
            Err(_) => {
                ready = false;
                checks.insert("schema".to_string(), json!("schema check timed out"));
            }
        }
    } else {
        checks.insert("schema".to_string(), json!("skipped: database unavailable"));
    }

    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    (
        status,
        Json(json!({
            "status": if ready { "ready" } else { "not_ready" },
            "role": match state.role { Role::Api => "api", Role::Worker => "worker" },
            "checks": checks,
        })),
    )
}
