//! Signed generic webhook driver.
//!
//! This is the reference provider: it renders a stable JSON envelope, signs the
//! exact bytes it sends, and classifies HTTP outcomes the way the worker's
//! retry policy expects. Redirects are disabled and production destinations
//! must be HTTPS and resolve to a public address.

use async_trait::async_trait;
use chrono::Utc;
use hmac::{Hmac, Mac};
use reqwest::{Client, header::CONTENT_TYPE};
use serde::Serialize;
use sha2::Sha256;
use uuid::Uuid;

use super::{ChannelDriver, DriverError, Receipt, RenderedMessage, ResolvedTarget, http};
use crate::domain::Channel;

const DELIVERY_HEADER: &str = "x-notifier-delivery-id";
const TIMESTAMP_HEADER: &str = "x-notifier-timestamp";
const SIGNATURE_HEADER: &str = "x-notifier-signature";
const SIGNATURE_VERSION: &str = "v1";

/// Deployment policy for outbound webhook destinations.
#[derive(Debug, Clone, Copy, Default)]
pub struct WebhookPolicy {
    /// Allow HTTP and loopback/private destinations. Intended only for local
    /// sinks in tests and development; production keeps this false.
    pub allow_private_addresses: bool,
}

pub struct WebhookDriver {
    client: Client,
    policy: WebhookPolicy,
}

impl WebhookDriver {
    /// Strict production driver: HTTPS only, public destinations only.
    pub fn new() -> Self {
        Self::with_policy(WebhookPolicy::default())
    }

    /// Permissive driver for a local sink. Never use this in production.
    pub fn allowing_private_addresses() -> Self {
        Self::with_policy(WebhookPolicy {
            allow_private_addresses: true,
        })
    }

    pub fn with_policy(policy: WebhookPolicy) -> Self {
        Self {
            client: http::client(),
            policy,
        }
    }
}

impl Default for WebhookDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ChannelDriver for WebhookDriver {
    fn channel(&self) -> Channel {
        Channel::Webhook
    }

    async fn send(
        &self,
        message: &RenderedMessage,
        target: &ResolvedTarget,
    ) -> Result<Receipt, DriverError> {
        let url = target.endpoint.url.as_deref().ok_or_else(|| {
            DriverError::permanent(
                "webhook_url_missing",
                format!("endpoint '{}' has no url", target.endpoint_id),
            )
        })?;

        if !self.policy.allow_private_addresses {
            http::ensure_public_https(url).await?;
        }

        let secret_name = target
            .endpoint
            .signing_secret_env
            .as_deref()
            .ok_or_else(|| {
                DriverError::permanent(
                    "webhook_secret_missing",
                    format!(
                        "endpoint '{}' has no signing_secret_env",
                        target.endpoint_id
                    ),
                )
            })?;
        let secret = std::env::var(secret_name).map_err(|_| {
            DriverError::permanent(
                "webhook_secret_missing",
                format!(
                    "environment variable {secret_name} is not set for endpoint '{}'",
                    target.endpoint_id
                ),
            )
        })?;

        let timestamp = Utc::now().timestamp().to_string();
        let payload = Payload {
            event: "notification",
            notification_id: message.notification_id,
            delivery_id: message.delivery_id,
            event_name: &message.event,
            template: TemplateRef {
                name: &message.template_name,
                version: message.template_version,
            },
            data: &message.data,
            text: &message.body,
        };
        let body = serde_json::to_vec(&payload)
            .map_err(|err| DriverError::permanent("webhook_serialize_error", err.to_string()))?;
        let signature = signature_header(secret.as_bytes(), &timestamp, &body);

        let response = self
            .client
            .post(url)
            .header(CONTENT_TYPE, "application/json")
            .header(DELIVERY_HEADER, message.delivery_id.to_string())
            .header(TIMESTAMP_HEADER, &timestamp)
            .header(SIGNATURE_HEADER, signature)
            .body(body)
            .send()
            .await;

        let response = match response {
            Ok(response) => response,
            Err(err) => {
                let code = if err.is_timeout() {
                    "webhook_timeout"
                } else if err.is_connect() {
                    "webhook_connect_error"
                } else {
                    "webhook_transport_error"
                };
                return Err(DriverError::retryable(code, err.to_string()));
            }
        };

        let status = response.status();
        if status.is_success() {
            return Ok(Receipt::default());
        }

        Err(http::http_error(
            status,
            http::retry_after(response.headers()),
        ))
    }
}

#[derive(Serialize)]
struct Payload<'a> {
    event: &'static str,
    notification_id: Uuid,
    delivery_id: Uuid,
    event_name: &'a str,
    template: TemplateRef<'a>,
    data: &'a serde_json::Value,
    text: &'a str,
}

#[derive(Serialize)]
struct TemplateRef<'a> {
    name: &'a str,
    version: i32,
}

/// `v1=<hex hmac_sha256(secret, timestamp + "." + raw_body)>`.
fn signature_header(secret: &[u8], timestamp: &str, body: &[u8]) -> String {
    let mut message = Vec::with_capacity(timestamp.len() + 1 + body.len());
    message.extend_from_slice(timestamp.as_bytes());
    message.push(b'.');
    message.extend_from_slice(body);

    format!("{SIGNATURE_VERSION}={}", sign(secret, &message))
}

fn sign(secret: &[u8], message: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(message);
    hex::encode(mac.finalize().into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_matches_rfc4231_case_two() {
        // RFC 4231 test case 2: key "Jefe", data "what do ya want for nothing?".
        assert_eq!(
            sign(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn signature_covers_timestamp_and_exact_body() {
        let secret = b"secret";
        let timestamp = "1700000000";
        let body = br#"{"a":1}"#;

        let header = signature_header(secret, timestamp, body);
        assert!(header.starts_with("v1="));
        let expected = sign(secret, b"1700000000.{\"a\":1}");
        assert_eq!(header, format!("v1={expected}"));

        // A different timestamp changes the signature even with the same body.
        assert_ne!(header, signature_header(secret, "1700000001", body));
    }
}
