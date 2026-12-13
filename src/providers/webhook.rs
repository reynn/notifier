//! Signed generic webhook driver.
//!
//! This is the reference provider: it renders a stable JSON envelope, signs the
//! exact bytes it sends, and classifies HTTP outcomes the way the worker's
//! retry policy expects. Redirects are disabled and production destinations
//! must be HTTPS and resolve to a public address.

use std::{net::IpAddr, time::Duration};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use reqwest::{
    Client, StatusCode, Url,
    header::{CONTENT_TYPE, HeaderMap, RETRY_AFTER},
    redirect::Policy,
};
use serde::Serialize;
use sha2::Sha256;
use uuid::Uuid;

use super::{ChannelDriver, DriverError, Receipt, RenderedMessage, ResolvedTarget};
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
        let client = Client::builder()
            .redirect(Policy::none())
            .build()
            .expect("reqwest client builds");
        Self { client, policy }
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
            ensure_public_https(url).await?;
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

        let retryable = status == StatusCode::REQUEST_TIMEOUT
            || status == StatusCode::TOO_MANY_REQUESTS
            || status.is_server_error();
        let code = status_code(status);
        let message = format!("webhook returned {status}");
        let mut error = if retryable {
            DriverError::retryable(code, message)
        } else {
            DriverError::permanent(code, message)
        };
        if let Some(after) = retry_after(response.headers()) {
            error = error.with_retry_after(after);
        }
        Err(error)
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

fn status_code(status: StatusCode) -> &'static str {
    match status.as_u16() {
        400 => "http_400",
        401 => "http_401",
        403 => "http_403",
        404 => "http_404",
        405 => "http_405",
        408 => "http_408",
        409 => "http_409",
        413 => "http_413",
        422 => "http_422",
        429 => "http_429",
        500 => "http_500",
        501 => "http_501",
        502 => "http_502",
        503 => "http_503",
        504 => "http_504",
        _ if status.is_server_error() => "http_5xx",
        _ => "http_4xx",
    }
}

/// `Retry-After` is either delay-seconds or an HTTP date. Only a longer wait
/// than the normal backoff is applied, in the worker.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();

    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }

    let at = DateTime::parse_from_rfc2822(value)
        .ok()
        .or_else(|| DateTime::parse_from_str(value, "%a, %d %b %Y %H:%M:%S GMT").ok())?;
    (at.with_timezone(&Utc) - Utc::now()).to_std().ok()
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

async fn ensure_public_https(raw: &str) -> Result<(), DriverError> {
    let url = Url::parse(raw)
        .map_err(|err| DriverError::permanent("webhook_url_invalid", err.to_string()))?;
    if url.scheme() != "https" {
        return Err(DriverError::permanent(
            "webhook_url_insecure",
            "webhook url must use https",
        ));
    }

    let host = url
        .host_str()
        .ok_or_else(|| DriverError::permanent("webhook_url_invalid", "webhook url has no host"))?;
    let port = url.port_or_known_default().unwrap_or(443);

    let addrs = tokio::net::lookup_host((host, port)).await.map_err(|err| {
        DriverError::retryable(
            "webhook_dns_error",
            format!("cannot resolve webhook host {host}: {err}"),
        )
    })?;

    let mut resolved = false;
    for addr in addrs {
        resolved = true;
        if is_blocked(addr.ip()) {
            return Err(DriverError::permanent(
                "webhook_destination_blocked",
                format!("webhook host {host} resolves to a non-public address"),
            ));
        }
    }

    if !resolved {
        return Err(DriverError::retryable(
            "webhook_dns_error",
            format!("webhook host {host} did not resolve"),
        ));
    }

    Ok(())
}

/// Rejects loopback, private, link-local, and other non-routable destinations.
/// This is a pre-flight check; DNS rebinding remains a residual risk.
fn is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_documentation()
                || octets[0] == 0
                || octets[0] >= 240 // 240.0.0.0/4 reserved
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0) // 192.0.0.0/24
                || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19)) // 198.18.0.0/15
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // fc00::/7 unique local
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // fe80::/10 link local
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| is_blocked(IpAddr::V4(v4)))
        }
    }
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

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "12".parse().unwrap());
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(12)));

        headers.insert(
            RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert!(
            retry_after(&headers).is_none(),
            "a past date yields no wait"
        );

        let future = (Utc::now() + chrono::Duration::seconds(30))
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        headers.insert(RETRY_AFTER, future.parse().unwrap());
        let wait = retry_after(&headers).expect("future date");
        assert!(wait.as_secs() >= 25 && wait.as_secs() <= 31, "{wait:?}");
    }

    #[test]
    fn blocks_private_and_loopback_destinations() {
        for ip in [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "0.0.0.0",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(is_blocked(ip.parse().unwrap()), "{ip} should be blocked");
        }

        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(!is_blocked(ip.parse().unwrap()), "{ip} should be allowed");
        }
    }

    #[tokio::test]
    async fn rejects_plain_http_and_invalid_urls() {
        let err = ensure_public_https("http://example.com/hook")
            .await
            .expect_err("http should fail");
        assert_eq!(err.code, "webhook_url_insecure");
        assert!(!err.retryable);

        let err = ensure_public_https("not a url")
            .await
            .expect_err("garbage should fail");
        assert_eq!(err.code, "webhook_url_invalid");
    }
}
