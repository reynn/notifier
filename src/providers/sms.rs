//! Twilio SMS driver.
//!
//! One rendered notification becomes one Messages API call. The account SID and
//! auth token are resolved from environment variables named by the endpoint;
//! the recipient must already be E.164. HTTP `408`, `429`, and `5xx` are
//! retryable, any other `4xx` is permanent, and a permanent failure dead-letters
//! the SMS. There is no automatic fallback to another channel.

use async_trait::async_trait;
use reqwest::{StatusCode, header::HeaderMap};
use serde_json::Value;

use super::{ChannelDriver, DriverError, Receipt, RenderedMessage, ResolvedTarget, http};
use crate::{domain::Channel, routing::is_e164};

const TWILIO_API: &str = "https://api.twilio.com/2010-04-01/Accounts";

pub struct SmsDriver {
    client: reqwest::Client,
}

impl SmsDriver {
    pub fn new() -> Self {
        Self {
            client: http::client(),
        }
    }
}

impl Default for SmsDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ChannelDriver for SmsDriver {
    fn channel(&self) -> Channel {
        Channel::Sms
    }

    async fn send(
        &self,
        message: &RenderedMessage,
        target: &ResolvedTarget,
    ) -> Result<Receipt, DriverError> {
        let recipient = target.recipient.as_deref().ok_or_else(|| {
            DriverError::permanent(
                "sms_recipient_missing",
                format!(
                    "delivery for endpoint '{}' has no recipient",
                    target.endpoint_id
                ),
            )
        })?;
        if !is_e164(recipient) {
            return Err(DriverError::permanent(
                "sms_recipient_invalid",
                "recipient is not a valid E.164 phone number",
            ));
        }

        let from = target.endpoint.from.as_deref().ok_or_else(|| {
            DriverError::permanent(
                "sms_from_missing",
                format!("endpoint '{}' has no from number", target.endpoint_id),
            )
        })?;

        let sid_name = target.endpoint.account_sid_env.as_deref().ok_or_else(|| {
            DriverError::permanent(
                "sms_account_sid_missing",
                format!("endpoint '{}' has no account_sid_env", target.endpoint_id),
            )
        })?;
        let token_name = target.endpoint.auth_token_env.as_deref().ok_or_else(|| {
            DriverError::permanent(
                "sms_auth_token_missing",
                format!("endpoint '{}' has no auth_token_env", target.endpoint_id),
            )
        })?;

        let account_sid = resolve_secret(sid_name, "sms_account_sid_missing", target)?;
        let auth_token = resolve_secret(token_name, "sms_auth_token_missing", target)?;

        let response = self
            .client
            .post(messages_url(&account_sid))
            .basic_auth(&account_sid, Some(&auth_token))
            .form(&form(from, recipient, &message.body))
            .send()
            .await;

        let response = match response {
            Ok(response) => response,
            Err(err) => {
                let code = if err.is_timeout() {
                    "sms_timeout"
                } else if err.is_connect() {
                    "sms_connect_error"
                } else {
                    "sms_transport_error"
                };
                return Err(DriverError::retryable(code, err.to_string()));
            }
        };

        let status = response.status();
        if status.is_success() {
            // reqwest is built without the JSON feature; parse the text body.
            let provider_ref = response
                .text()
                .await
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|value| value.get("sid").and_then(Value::as_str).map(str::to_string));
            return Ok(Receipt { provider_ref });
        }

        Err(classify_failure(status, response.headers()))
    }
}

fn resolve_secret(
    name: &str,
    code: &'static str,
    target: &ResolvedTarget,
) -> Result<String, DriverError> {
    std::env::var(name).map_err(|_| {
        DriverError::permanent(
            code,
            format!(
                "environment variable {name} is not set for endpoint '{}'",
                target.endpoint_id
            ),
        )
    })
}

fn messages_url(account_sid: &str) -> String {
    format!("{TWILIO_API}/{account_sid}/Messages.json")
}

fn form<'a>(from: &'a str, recipient: &'a str, body: &'a str) -> [(&'static str, &'a str); 3] {
    [("From", from), ("To", recipient), ("Body", body)]
}

/// `408`, `429`, and `5xx` are retryable; other statuses are permanent. A
/// `Retry-After` header extends the worker's backoff.
fn classify_failure(status: StatusCode, headers: &HeaderMap) -> DriverError {
    http::http_error(status, http::retry_after(headers))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use uuid::Uuid;

    use super::*;
    use crate::config::{ChannelKind, EndpointConfig};

    fn endpoint() -> EndpointConfig {
        EndpointConfig {
            id: "sms-test".to_string(),
            app_id: "default".to_string(),
            channel: ChannelKind::Sms,
            webhook_url_env: None,
            from: Some("+15550000000".to_string()),
            smtp_url_env: None,
            account_sid_env: Some("NOTIFIER_TEST_TWILIO_ACCOUNT_SID".to_string()),
            auth_token_env: Some("NOTIFIER_TEST_TWILIO_AUTH_TOKEN".to_string()),
            url: None,
            signing_secret_env: None,
        }
    }

    fn message() -> RenderedMessage {
        RenderedMessage {
            notification_id: Uuid::now_v7(),
            delivery_id: Uuid::now_v7(),
            event: "build_failed".to_string(),
            template_name: "build_failed".to_string(),
            template_version: 1,
            data: serde_json::json!({}),
            subject: None,
            body: "Build notifier failed.".to_string(),
        }
    }

    #[test]
    fn builds_the_messages_url_and_form() {
        assert_eq!(
            messages_url("AC123"),
            "https://api.twilio.com/2010-04-01/Accounts/AC123/Messages.json"
        );
        assert_eq!(
            form("+15550000000", "+15551234567", "Build failed"),
            [
                ("From", "+15550000000"),
                ("To", "+15551234567"),
                ("Body", "Build failed")
            ]
        );
    }

    #[test]
    fn validates_e164_recipients() {
        for number in ["+15551234567", "+442071838750", "+8613800138000"] {
            assert!(is_e164(number), "{number} should be valid");
        }
        for number in ["5551234567", "+0123456789", "+1555", "+15551234567890123"] {
            assert!(!is_e164(number), "{number} should be invalid");
        }
    }

    #[tokio::test]
    async fn rejects_invalid_recipients_as_permanent() {
        let target = ResolvedTarget {
            app_id: "default".to_string(),
            endpoint_id: "sms-test".to_string(),
            channel: Channel::Sms,
            recipient: Some("not-a-number".to_string()),
            endpoint: endpoint(),
        };
        let err = SmsDriver::new()
            .send(&message(), &target)
            .await
            .expect_err("invalid recipient");
        assert_eq!(err.code, "sms_recipient_invalid");
        assert!(!err.retryable);
    }

    #[test]
    fn honors_retry_after_on_429() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "9".parse().unwrap());

        let err = classify_failure(StatusCode::TOO_MANY_REQUESTS, &headers);
        assert!(err.retryable);
        assert_eq!(err.code, "http_429");
        assert_eq!(err.retry_after, Some(Duration::from_secs(9)));
    }

    #[test]
    fn classifies_http_failures() {
        let headers = HeaderMap::new();

        let err = classify_failure(StatusCode::INTERNAL_SERVER_ERROR, &headers);
        assert!(err.retryable);
        assert_eq!(err.code, "http_500");

        let err = classify_failure(StatusCode::BAD_REQUEST, &headers);
        assert!(!err.retryable);
        assert_eq!(err.code, "http_400");
    }

    /// Real-provider check. Run manually with a Twilio test number:
    ///
    /// ```sh
    /// NOTIFIER_TEST_TWILIO_ACCOUNT_SID=AC... \
    /// NOTIFIER_TEST_TWILIO_AUTH_TOKEN=... \
    /// NOTIFIER_TEST_TWILIO_FROM=+15550000000 \
    /// NOTIFIER_TEST_TWILIO_TO=+15551234567 \
    ///   cargo test --lib sends_to_a_real_twilio_number -- --ignored
    /// ```
    #[tokio::test]
    #[ignore = "sends a real SMS; set the NOTIFIER_TEST_TWILIO_* variables"]
    async fn sends_to_a_real_twilio_number() {
        let (Ok(_sid), Ok(_token), Ok(from), Ok(recipient)) = (
            std::env::var("NOTIFIER_TEST_TWILIO_ACCOUNT_SID"),
            std::env::var("NOTIFIER_TEST_TWILIO_AUTH_TOKEN"),
            std::env::var("NOTIFIER_TEST_TWILIO_FROM"),
            std::env::var("NOTIFIER_TEST_TWILIO_TO"),
        ) else {
            eprintln!("one or more NOTIFIER_TEST_TWILIO_* variables are not set");
            return;
        };

        let mut endpoint = endpoint();
        endpoint.from = Some(from);
        let target = ResolvedTarget {
            app_id: "default".to_string(),
            endpoint_id: "sms-test".to_string(),
            channel: Channel::Sms,
            recipient: Some(recipient),
            endpoint,
        };

        let receipt = SmsDriver::new()
            .send(&message(), &target)
            .await
            .expect("twilio accepts the message");
        assert!(
            receipt.provider_ref.is_some(),
            "expected a Twilio message sid"
        );
    }
}
