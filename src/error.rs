//! API error type with stable machine-readable codes.
//!
//! Phase 0 only uses a few variants; the shape is fixed now so later handlers
//! do not invent ad-hoc error responses.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("internal error")]
    Internal(#[from] anyhow::Error),

    #[error("database unavailable")]
    Database(#[from] sqlx::Error),

    #[error("{message}")]
    Unavailable { message: String },
}

impl ApiError {
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::Unavailable {
            message: message.into(),
        }
    }

    fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            Self::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
            Self::Database(_) => (StatusCode::SERVICE_UNAVAILABLE, "database_unavailable"),
            Self::Unavailable { .. } => (StatusCode::SERVICE_UNAVAILABLE, "not_ready"),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code) = self.status_and_code();
        // Log the cause, return only the stable code and a safe message.
        match &self {
            Self::Internal(err) => tracing::error!(error = %err, code, "request failed"),
            Self::Database(err) => tracing::error!(error = %err, code, "request failed"),
            Self::Unavailable { message } => tracing::warn!(message, code, "request failed"),
        }

        let detail = match &self {
            Self::Internal(_) | Self::Database(_) => code.replace('_', " "),
            Self::Unavailable { message } => message.clone(),
        };

        (
            status,
            Json(json!({ "error": { "code": code, "message": detail } })),
        )
            .into_response()
    }
}
