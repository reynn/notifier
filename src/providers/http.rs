//! Shared HTTP helpers for provider drivers.
//!
//! Drivers own their payloads and provider-specific error codes; this module
//! owns the common safety posture (no redirects, HTTPS and public destinations)
//! and the HTTP retry classification the worker expects.

use std::{net::IpAddr, time::Duration};

use chrono::{DateTime, Utc};
use reqwest::{
    Client, StatusCode, Url,
    header::{HeaderMap, RETRY_AFTER},
    redirect::Policy,
};

use super::DriverError;

/// Builds a client that never follows redirects. A provider response is
/// evaluated as-is.
pub(crate) fn client() -> Client {
    Client::builder()
        .redirect(Policy::none())
        .build()
        .expect("reqwest client builds")
}

/// Rejects non-HTTPS URLs and destinations that resolve to a non-public
/// address. This is a pre-flight check; DNS rebinding remains a residual risk.
pub(crate) async fn ensure_public_https(raw: &str) -> Result<(), DriverError> {
    let url =
        Url::parse(raw).map_err(|err| DriverError::permanent("url_invalid", err.to_string()))?;
    if url.scheme() != "https" {
        return Err(DriverError::permanent(
            "url_insecure",
            "destination url must use https",
        ));
    }

    let host = url
        .host_str()
        .ok_or_else(|| DriverError::permanent("url_invalid", "destination url has no host"))?;
    let port = url.port_or_known_default().unwrap_or(443);

    let addrs = tokio::net::lookup_host((host, port)).await.map_err(|err| {
        DriverError::retryable(
            "dns_error",
            format!("cannot resolve destination host {host}: {err}"),
        )
    })?;

    let mut resolved = false;
    for addr in addrs {
        resolved = true;
        if is_blocked(addr.ip()) {
            return Err(DriverError::permanent(
                "destination_blocked",
                format!("destination host {host} resolves to a non-public address"),
            ));
        }
    }

    if !resolved {
        return Err(DriverError::retryable(
            "dns_error",
            format!("destination host {host} did not resolve"),
        ));
    }

    Ok(())
}

/// Classifies a non-success HTTP response. `408`, `429`, and `5xx` are
/// retryable; other statuses are permanent.
pub(crate) fn http_error(status: StatusCode, retry_after: Option<Duration>) -> DriverError {
    let retryable = status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error();
    let code = status_code(status);
    let message = format!("provider returned {status}");
    let error = if retryable {
        DriverError::retryable(code, message)
    } else {
        DriverError::permanent(code, message)
    };
    match retry_after {
        Some(after) => error.with_retry_after(after),
        None => error,
    }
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
pub(crate) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();

    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }

    let at = DateTime::parse_from_rfc2822(value)
        .ok()
        .or_else(|| DateTime::parse_from_str(value, "%a, %d %b %Y %H:%M:%S GMT").ok())?;
    (at.with_timezone(&Utc) - Utc::now()).to_std().ok()
}

/// Rejects loopback, private, link-local, and other non-routable destinations.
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
        assert_eq!(err.code, "url_insecure");
        assert!(!err.retryable);

        let err = ensure_public_https("not a url")
            .await
            .expect_err("garbage should fail");
        assert_eq!(err.code, "url_invalid");
    }

    #[test]
    fn classifies_http_failures() {
        let retryable = http_error(StatusCode::SERVICE_UNAVAILABLE, None);
        assert!(retryable.retryable);
        assert_eq!(retryable.code, "http_503");

        let permanent = http_error(StatusCode::BAD_REQUEST, None);
        assert!(!permanent.retryable);
        assert_eq!(permanent.code, "http_400");

        let throttled = http_error(StatusCode::TOO_MANY_REQUESTS, Some(Duration::from_secs(9)));
        assert!(throttled.retryable);
        assert_eq!(throttled.retry_after, Some(Duration::from_secs(9)));
    }
}
