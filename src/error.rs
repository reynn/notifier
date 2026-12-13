//! API error type with stable machine-readable codes.

use axum::{
    Json,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("{message}")]
    BadRequest { code: &'static str, message: String },

    #[error("missing or invalid bearer token")]
    Unauthorized,

    #[error("token lacks the required scope")]
    Forbidden,

    #[error("{message}")]
    NotFound { code: &'static str, message: String },

    #[error("{message}")]
    Conflict { code: &'static str, message: String },

    #[error("request body exceeds the configured size limit")]
    PayloadTooLarge,

    #[error("{message}")]
    Unprocessable { code: &'static str, message: String },

    #[error("rate limit exceeded")]
    TooManyRequests { retry_after_secs: u64 },

    #[error("internal error")]
    Internal(#[from] anyhow::Error),

    #[error("database unavailable")]
    Database(#[from] sqlx::Error),

    #[error("{message}")]
    Unavailable { message: String },
}

impl ApiError {
    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::BadRequest {
            code,
            message: message.into(),
        }
    }

    pub fn unauthorized() -> Self {
        Self::Unauthorized
    }

    pub fn forbidden() -> Self {
        Self::Forbidden
    }

    pub fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self::NotFound {
            code,
            message: message.into(),
        }
    }

    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::Conflict {
            code,
            message: message.into(),
        }
    }

    pub fn unprocessable(code: &'static str, message: impl Into<String>) -> Self {
        Self::Unprocessable {
            code,
            message: message.into(),
        }
    }

    pub fn payload_too_large() -> Self {
        Self::PayloadTooLarge
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::Unavailable {
            message: message.into(),
        }
    }

    fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            Self::BadRequest { code, .. } => (StatusCode::BAD_REQUEST, code),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            Self::Forbidden => (StatusCode::FORBIDDEN, "forbidden"),
            Self::NotFound { code, .. } => (StatusCode::NOT_FOUND, code),
            Self::Conflict { code, .. } => (StatusCode::CONFLICT, code),
            Self::PayloadTooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"),
            Self::Unprocessable { code, .. } => (StatusCode::UNPROCESSABLE_ENTITY, code),
            Self::TooManyRequests { .. } => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            Self::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
            Self::Database(_) => (StatusCode::SERVICE_UNAVAILABLE, "database_unavailable"),
            Self::Unavailable { .. } => (StatusCode::SERVICE_UNAVAILABLE, "not_ready"),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code) = self.status_and_code();

        match &self {
            Self::Internal(err) => tracing::error!(error = %err, code, "request failed"),
            Self::Database(err) => tracing::error!(error = %err, code, "request failed"),
            Self::Unavailable { message } => tracing::warn!(message, code, "request failed"),
            _ => tracing::debug!(code, status = %status, "request rejected"),
        }

        let detail = match &self {
            Self::Internal(_) | Self::Database(_) => code.replace('_', " "),
            Self::Unauthorized => "missing or invalid bearer token".to_string(),
            Self::Forbidden => "token lacks the required scope".to_string(),
            Self::PayloadTooLarge => "request body exceeds the configured size limit".to_string(),
            Self::TooManyRequests { .. } => "rate limit exceeded".to_string(),
            Self::BadRequest { message, .. }
            | Self::NotFound { message, .. }
            | Self::Conflict { message, .. }
            | Self::Unprocessable { message, .. }
            | Self::Unavailable { message } => message.clone(),
        };

        let body = Json(json!({ "error": { "code": code, "message": detail } }));

        match self {
            Self::TooManyRequests { retry_after_secs } => (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, retry_after_secs.to_string())],
                body,
            )
                .into_response(),
            _ => (status, body).into_response(),
        }
    }
}
