//! Discord webhook driver.
//!
//! Discord executes incoming webhooks as a POST with a `content` field. Pings
//! are suppressed with `allowed_mentions.parse = []`, so an event cannot
//! accidentally notify `@everyone` or a role. Content is limited to 2000
//! characters; longer renders are a permanent failure rather than a truncated
//! message.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::{StatusCode, header::CONTENT_TYPE};
use serde::Serialize;
use serde_json::Value;

use super::{ChannelDriver, DriverError, Receipt, RenderedMessage, ResolvedTarget, http};
use crate::domain::Channel;

/// Discord's maximum message content length, in Unicode scalar values.
pub const CONTENT_LIMIT: usize = 2000;

pub struct DiscordDriver {
    client: reqwest::Client,
    allow_private_addresses: bool,
}

impl DiscordDriver {
    /// Strict production driver: HTTPS only, public destinations only.
    pub fn new() -> Self {
        Self {
            client: http::client(),
            allow_private_addresses: false,
        }
    }

    /// Permissive driver for a local sink. Never use this in production.
    pub fn allowing_private_addresses() -> Self {
        Self {
            client: http::client(),
            allow_private_addresses: true,
        }
    }
}

impl Default for DiscordDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ChannelDriver for DiscordDriver {
    fn channel(&self) -> Channel {
        Channel::Discord
    }

    async fn send(
        &self,
        message: &RenderedMessage,
        target: &ResolvedTarget,
    ) -> Result<Receipt, DriverError> {
        let url_env = target.endpoint.webhook_url_env.as_deref().ok_or_else(|| {
            DriverError::permanent(
                "discord_url_missing",
                format!("endpoint '{}' has no webhook_url_env", target.endpoint_id),
            )
        })?;
        let url = std::env::var(url_env).map_err(|_| {
            DriverError::permanent(
                "discord_url_missing",
                format!(
                    "environment variable {url_env} is not set for endpoint '{}'",
                    target.endpoint_id
                ),
            )
        })?;

        if !self.allow_private_addresses {
            http::ensure_public_https(&url).await?;
        }

        let body = build_payload(&message.body)?;

        let response = self
            .client
            .post(&url)
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await;

        let response = match response {
            Ok(response) => response,
            Err(err) => {
                let code = if err.is_timeout() {
                    "discord_timeout"
                } else if err.is_connect() {
                    "discord_connect_error"
                } else {
                    "discord_transport_error"
                };
                return Err(DriverError::retryable(code, err.to_string()));
            }
        };

        let status = response.status();
        if status.is_success() {
            return Ok(Receipt::default());
        }

        let mut retry_after = http::retry_after(response.headers());
        // Discord puts a fractional delay in the JSON body for 429s.
        if status == StatusCode::TOO_MANY_REQUESTS
            && let Ok(text) = response.text().await
            && let Some(seconds) = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|value| value.get("retry_after").and_then(Value::as_f64))
        {
            let body_delay = Duration::from_secs_f64(seconds.max(0.0));
            retry_after = Some(retry_after.map_or(body_delay, |header| header.max(body_delay)));
        }

        Err(http::http_error(status, retry_after))
    }
}

#[derive(Serialize)]
struct Payload<'a> {
    content: &'a str,
    allowed_mentions: AllowedMentions,
}

#[derive(Serialize)]
struct AllowedMentions {
    parse: Vec<&'static str>,
}

fn build_payload(body: &str) -> Result<Vec<u8>, DriverError> {
    validate_content(body)?;
    let payload = Payload {
        content: body,
        allowed_mentions: AllowedMentions { parse: Vec::new() },
    };
    serde_json::to_vec(&payload)
        .map_err(|err| DriverError::permanent("discord_serialize_error", err.to_string()))
}

fn validate_content(body: &str) -> Result<(), DriverError> {
    if body.trim().is_empty() {
        return Err(DriverError::permanent(
            "discord_content_empty",
            "discord content must not be empty",
        ));
    }

    let length = body.chars().count();
    if length > CONTENT_LIMIT {
        return Err(DriverError::permanent(
            "discord_content_too_long",
            format!("discord content is {length} characters; the limit is {CONTENT_LIMIT}"),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ChannelKind, EndpointConfig};
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn payload_suppresses_mentions_and_keeps_content() {
        let body = build_payload("Build failed @everyone").expect("payload");
        let value: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(
            value,
            json!({
                "content": "Build failed @everyone",
                "allowed_mentions": { "parse": [] }
            })
        );
    }

    #[test]
    fn content_limit_is_enforced_as_permanent() {
        let at_limit = "x".repeat(CONTENT_LIMIT);
        assert!(build_payload(&at_limit).is_ok());

        let over = "x".repeat(CONTENT_LIMIT + 1);
        let err = build_payload(&over).expect_err("too long");
        assert_eq!(err.code, "discord_content_too_long");
        assert!(!err.retryable);

        let err = build_payload("   ").expect_err("empty");
        assert_eq!(err.code, "discord_content_empty");
        assert!(!err.retryable);
    }

    #[test]
    fn content_limit_counts_characters_not_bytes() {
        // 2000 multibyte characters are within the limit even though the UTF-8
        // byte length is larger.
        let body = "é".repeat(CONTENT_LIMIT);
        assert!(body.len() > CONTENT_LIMIT);
        assert!(build_payload(&body).is_ok());
    }

    fn endpoint() -> EndpointConfig {
        EndpointConfig {
            id: "discord-test".to_string(),
            app_id: "default".to_string(),
            channel: ChannelKind::Discord,
            webhook_url_env: Some("NOTIFIER_TEST_DISCORD_WEBHOOK_URL".to_string()),
            from: None,
            smtp_url_env: None,
            account_sid_env: None,
            auth_token_env: None,
            url: None,
            signing_secret_env: None,
        }
    }

    /// Real-provider check. Run manually with a disposable webhook:
    ///
    /// ```sh
    /// NOTIFIER_TEST_DISCORD_WEBHOOK_URL=https://discord.com/api/webhooks/... \
    ///   cargo test --lib posts_to_a_real_discord_webhook -- --ignored
    /// ```
    #[tokio::test]
    #[ignore = "posts to a real Discord webhook; set NOTIFIER_TEST_DISCORD_WEBHOOK_URL"]
    async fn posts_to_a_real_discord_webhook() {
        if std::env::var("NOTIFIER_TEST_DISCORD_WEBHOOK_URL").is_err() {
            eprintln!("NOTIFIER_TEST_DISCORD_WEBHOOK_URL is not set");
            return;
        }

        let target = ResolvedTarget {
            app_id: "default".to_string(),
            endpoint_id: "discord-test".to_string(),
            channel: Channel::Discord,
            recipient: None,
            endpoint: endpoint(),
        };
        let message = RenderedMessage {
            notification_id: Uuid::now_v7(),
            delivery_id: Uuid::now_v7(),
            event: "build_failed".to_string(),
            template_name: "build_failed".to_string(),
            template_version: 1,
            data: json!({ "repo": "notifier" }),
            subject: None,
            body: "Notifier phase 5 smoke".to_string(),
        };

        let receipt = DiscordDriver::new()
            .send(&message, &target)
            .await
            .expect("discord accepts the webhook");
        assert!(receipt.provider_ref.is_none());
    }
}
