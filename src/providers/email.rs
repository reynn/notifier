//! SMTP email driver.
//!
//! One rendered notification becomes one plain-text email. The subject comes
//! from the pinned template, the body is the rendered plain-text body, and the
//! recipient is the address resolved by routing. SMTP 4xx replies are retryable;
//! 5xx replies, TLS failures, and malformed local configuration are permanent.
//!
//! Transports are cached per SMTP URL so the connection pool is reused across
//! deliveries. The URL is a deployment secret reference and is never logged.

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
};

use async_trait::async_trait;
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor, message::Mailbox,
    transport::smtp::Error as SmtpError,
};

use super::{ChannelDriver, DriverError, Receipt, RenderedMessage, ResolvedTarget};
use crate::{domain::Channel, routing::is_email};

pub struct EmailDriver {
    transports: Mutex<HashMap<String, AsyncSmtpTransport<Tokio1Executor>>>,
}

impl EmailDriver {
    pub fn new() -> Self {
        Self {
            transports: Mutex::new(HashMap::new()),
        }
    }

    /// Returns a cached transport for this URL, building it on first use.
    fn transport(&self, url: &str) -> Result<AsyncSmtpTransport<Tokio1Executor>, DriverError> {
        let mut transports = self
            .transports
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(transport) = transports.get(url) {
            return Ok(transport.clone());
        }

        let transport = AsyncSmtpTransport::<Tokio1Executor>::from_url(url)
            .map_err(|err| {
                DriverError::permanent("email_smtp_url_invalid", format!("invalid SMTP URL: {err}"))
            })?
            .build();
        transports.insert(url.to_string(), transport.clone());
        Ok(transport)
    }
}

impl Default for EmailDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ChannelDriver for EmailDriver {
    fn channel(&self) -> Channel {
        Channel::Email
    }

    async fn send(
        &self,
        message: &RenderedMessage,
        target: &ResolvedTarget,
    ) -> Result<Receipt, DriverError> {
        let from = target.endpoint.from.as_deref().ok_or_else(|| {
            DriverError::permanent(
                "email_from_missing",
                format!("endpoint '{}' has no from address", target.endpoint_id),
            )
        })?;

        let recipient = target.recipient.as_deref().ok_or_else(|| {
            DriverError::permanent(
                "email_recipient_missing",
                format!(
                    "delivery for endpoint '{}' has no recipient",
                    target.endpoint_id
                ),
            )
        })?;
        if !is_email(recipient) {
            return Err(DriverError::permanent(
                "email_recipient_invalid",
                "recipient is not a valid email address",
            ));
        }

        let subject = message.subject.as_deref().ok_or_else(|| {
            DriverError::permanent(
                "email_subject_missing",
                format!(
                    "template '{}' has no subject for the email channel",
                    message.template_name
                ),
            )
        })?;

        let url_env = target.endpoint.smtp_url_env.as_deref().ok_or_else(|| {
            DriverError::permanent(
                "email_smtp_url_missing",
                format!("endpoint '{}' has no smtp_url_env", target.endpoint_id),
            )
        })?;
        let url = std::env::var(url_env).map_err(|_| {
            DriverError::permanent(
                "email_smtp_url_missing",
                format!(
                    "environment variable {url_env} is not set for endpoint '{}'",
                    target.endpoint_id
                ),
            )
        })?;

        let email = build_message(from, recipient, subject, &message.body)?;
        let transport = self.transport(&url)?;

        match transport.send(email).await {
            Ok(_response) => Ok(Receipt::default()),
            Err(err) => Err(classify(&err)),
        }
    }
}

fn build_message(
    from: &str,
    recipient: &str,
    subject: &str,
    body: &str,
) -> Result<Message, DriverError> {
    let from: Mailbox = from.parse().map_err(|err| {
        DriverError::permanent(
            "email_from_invalid",
            format!("endpoint from address is invalid: {err}"),
        )
    })?;
    let recipient: Mailbox = recipient.parse().map_err(|err| {
        DriverError::permanent(
            "email_recipient_invalid",
            format!("recipient address is invalid: {err}"),
        )
    })?;

    Message::builder()
        .from(from)
        .to(recipient)
        .subject(subject.to_string())
        .body(body.to_string())
        .map_err(|err| DriverError::permanent("email_message_invalid", err.to_string()))
}

/// SMTP 5xx replies, TLS failures, and local configuration are permanent.
/// 4xx replies and transport/IO errors are retryable; the worker owns backoff.
fn classify(err: &SmtpError) -> DriverError {
    if err.is_permanent() {
        DriverError::permanent("smtp_permanent", status_message(err, "permanent"))
    } else if err.is_transient() {
        DriverError::retryable("smtp_transient", status_message(err, "transient"))
    } else if err.is_tls() {
        DriverError::permanent("smtp_tls_error", "SMTP TLS negotiation failed")
    } else {
        DriverError::retryable("smtp_client_error", err.to_string())
    }
}

fn status_message(err: &SmtpError, kind: &str) -> String {
    match err.status() {
        Some(code) => format!("SMTP server returned {code} ({kind})"),
        None => format!("SMTP {kind} failure"),
    }
}

#[cfg(test)]
mod tests {
    use lettre::message::Mailbox;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };
    use uuid::Uuid;

    use super::*;
    use crate::config::{ChannelKind, EndpointConfig};

    fn endpoint(smtp_url_env: &str) -> EndpointConfig {
        EndpointConfig {
            id: "email-test".to_string(),
            app_id: "default".to_string(),
            channel: ChannelKind::Email,
            webhook_url_env: None,
            from: Some("Notifier <notify@example.com>".to_string()),
            smtp_url_env: Some(smtp_url_env.to_string()),
            account_sid_env: None,
            auth_token_env: None,
            url: None,
            signing_secret_env: None,
        }
    }

    fn target(smtp_url_env: &str, recipient: Option<&str>) -> ResolvedTarget {
        ResolvedTarget {
            app_id: "default".to_string(),
            endpoint_id: "email-test".to_string(),
            channel: Channel::Email,
            recipient: recipient.map(str::to_string),
            endpoint: endpoint(smtp_url_env),
        }
    }

    fn message(subject: Option<&str>) -> RenderedMessage {
        RenderedMessage {
            notification_id: Uuid::now_v7(),
            delivery_id: Uuid::now_v7(),
            event: "build_failed".to_string(),
            template_name: "build_failed".to_string(),
            template_version: 1,
            data: serde_json::json!({}),
            subject: subject.map(str::to_string),
            body: "Build notifier failed.".to_string(),
        }
    }

    /// Minimal SMTP server: greets, accepts one message, and replies to DATA
    /// with `reply`. It closes after the DATA reply so the pooled client does
    /// not block the test.
    async fn spawn_smtp(reply: u16) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind smtp");
        let addr = listener.local_addr().expect("local addr");

        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept smtp");
            let mut reader = BufReader::new(socket);
            reader
                .get_mut()
                .write_all(b"220 test ESMTP\r\n")
                .await
                .expect("greeting");

            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                let upper = line.to_ascii_uppercase();
                if upper.starts_with("EHLO") || upper.starts_with("HELO") {
                    reader
                        .get_mut()
                        .write_all(b"250 test\r\n")
                        .await
                        .expect("ehlo");
                } else if upper.starts_with("MAIL FROM") || upper.starts_with("RCPT TO") {
                    reader
                        .get_mut()
                        .write_all(b"250 OK\r\n")
                        .await
                        .expect("mail/rcpt");
                } else if upper.starts_with("DATA") {
                    reader
                        .get_mut()
                        .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                        .await
                        .expect("data");
                    loop {
                        let mut data = String::new();
                        if reader.read_line(&mut data).await.unwrap_or(0) == 0 {
                            return;
                        }
                        if data == ".\r\n" {
                            break;
                        }
                    }
                    reader
                        .get_mut()
                        .write_all(format!("{reply} test result\r\n").as_bytes())
                        .await
                        .expect("data reply");
                    return;
                } else if upper.starts_with("QUIT") {
                    reader
                        .get_mut()
                        .write_all(b"221 Bye\r\n")
                        .await
                        .expect("quit");
                    return;
                } else {
                    reader
                        .get_mut()
                        .write_all(b"250 OK\r\n")
                        .await
                        .expect("default reply");
                }
            }
        });

        addr
    }

    async fn deliver(reply: u16) -> Result<Receipt, DriverError> {
        let addr = spawn_smtp(reply).await;
        let env_name = format!("NOTIFIER_TEST_SMTP_{}", Uuid::now_v7().simple());
        // SAFETY: the variable name is unique to this test, so no other test
        // accesses the same key.
        unsafe { std::env::set_var(&env_name, format!("smtp://{addr}")) };

        let result = EmailDriver::new()
            .send(
                &message(Some("Build failed")),
                &target(&env_name, Some("recipient@example.com")),
            )
            .await;

        unsafe { std::env::remove_var(&env_name) };
        result
    }

    #[tokio::test]
    async fn accepts_a_250_reply() {
        let receipt = deliver(250).await.expect("email accepted");
        assert!(receipt.provider_ref.is_none());
    }

    #[tokio::test]
    async fn classifies_451_as_retryable() {
        let err = deliver(451).await.expect_err("transient failure");
        assert!(err.retryable);
        assert_eq!(err.code, "smtp_transient");
    }

    #[tokio::test]
    async fn classifies_550_as_permanent() {
        let err = deliver(550).await.expect_err("permanent failure");
        assert!(!err.retryable);
        assert_eq!(err.code, "smtp_permanent");
    }

    #[test]
    fn builds_a_plain_text_message_with_subject_and_body() {
        let email = build_message(
            "Notifier <notify@example.com>",
            "recipient@example.com",
            "Build failed",
            "Build notifier failed.",
        )
        .expect("message");
        let formatted = String::from_utf8(email.formatted()).expect("utf8 message");
        assert!(formatted.contains("Subject: Build failed"));
        assert!(formatted.contains("To: recipient@example.com"));
        assert!(formatted.contains("Build notifier failed."));
    }

    #[test]
    fn rejects_invalid_addresses() {
        let err = build_message("not an address", "recipient@example.com", "s", "b")
            .expect_err("invalid from");
        assert_eq!(err.code, "email_from_invalid");
        assert!(!err.retryable);

        let err = build_message("a@example.com", "not an address", "s", "b")
            .expect_err("invalid recipient");
        assert_eq!(err.code, "email_recipient_invalid");
        assert!(!err.retryable);
    }

    #[tokio::test]
    async fn rejects_missing_subject_before_contacting_the_server() {
        let env_name = format!("NOTIFIER_TEST_SMTP_{}", Uuid::now_v7().simple());
        let err = EmailDriver::new()
            .send(
                &message(None),
                &target(&env_name, Some("recipient@example.com")),
            )
            .await
            .expect_err("missing subject");
        assert_eq!(err.code, "email_subject_missing");
        assert!(!err.retryable);
    }

    #[test]
    fn mailbox_parse_accepts_a_display_name() {
        let mailbox: Mailbox = "Notifier <notify@example.com>".parse().expect("mailbox");
        assert_eq!(mailbox.email.to_string(), "notify@example.com");
    }

    /// Real-provider check. Run manually with a disposable inbox:
    ///
    /// ```sh
    /// NOTIFIER_TEST_SMTP_URL=smtp://user:pass@smtp.example.com:587 \
    /// NOTIFIER_TEST_EMAIL_TO=you@example.com \
    ///   cargo test --lib sends_to_a_real_smtp_server -- --ignored
    /// ```
    #[tokio::test]
    #[ignore = "sends a real email; set NOTIFIER_TEST_SMTP_URL and NOTIFIER_TEST_EMAIL_TO"]
    async fn sends_to_a_real_smtp_server() {
        let (Ok(url), Ok(recipient)) = (
            std::env::var("NOTIFIER_TEST_SMTP_URL"),
            std::env::var("NOTIFIER_TEST_EMAIL_TO"),
        ) else {
            eprintln!("NOTIFIER_TEST_SMTP_URL or NOTIFIER_TEST_EMAIL_TO is not set");
            return;
        };

        // Use the URL directly by pointing the endpoint at a variable holding it.
        let env_name = format!("NOTIFIER_TEST_REAL_SMTP_{}", Uuid::now_v7().simple());
        // SAFETY: unique name for this test.
        unsafe { std::env::set_var(&env_name, url) };

        let result = EmailDriver::new()
            .send(
                &message(Some("Notifier phase 6 smoke")),
                &target(&env_name, Some(&recipient)),
            )
            .await;

        unsafe { std::env::remove_var(&env_name) };
        result.expect("smtp accepts the message");
    }
}
