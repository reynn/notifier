//! Strict JSON body extractor.
//!
//! Rejections use the same error envelope as handlers: malformed JSON and
//! unknown fields are `400 invalid_json`, oversized bodies are
//! `413 payload_too_large`.

use axum::{
    body::Bytes,
    extract::{FromRequest, Request},
    http::StatusCode,
};
use serde::de::DeserializeOwned;

use crate::error::ApiError;

pub struct ApiJson<T>(pub T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(req, state).await.map_err(|rejection| {
            if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                ApiError::payload_too_large()
            } else {
                ApiError::bad_request("invalid_body", rejection.body_text())
            }
        })?;

        serde_json::from_slice(&bytes)
            .map(Self)
            .map_err(|err| ApiError::bad_request("invalid_json", err.to_string()))
    }
}
