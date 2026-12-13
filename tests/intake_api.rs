//! Intake, idempotency, status, retry, and rate-limit integration tests.
//!
//! Requires `NOTIFIER_TEST_DATABASE_URL`; skips otherwise.

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use notifier::{
    MIGRATOR,
    api::{self, AppState},
    auth::{AuthRegistry, KeySpec},
    config::{Config, Role, Scope},
};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tower::ServiceExt;

fn database_url() -> Option<String> {
    std::env::var("NOTIFIER_TEST_DATABASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
}

async fn pool() -> PgPool {
    let url = database_url().expect("checked by caller");
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .expect("connect to test database");
    MIGRATOR.run(&pool).await.expect("migrate test database");
    pool
}

fn config(suffix: &str, app_a: &str, app_b: &str) -> Config {
    let raw = format!(
        r#"
[server]
bind = "127.0.0.1:0"

[[endpoints]]
id = "ops-{suffix}"
app_id = "{app_a}"
channel = "discord"
webhook_url_env = "DISCORD_URL"

[[endpoints]]
id = "hook-{suffix}"
app_id = "{app_a}"
channel = "webhook"
url = "https://example.com/hooks/{suffix}"
signing_secret_env = "HOOK_SECRET"

[[endpoints]]
id = "smtp-{suffix}"
app_id = "{app_a}"
channel = "email"
from = "Notifier <notifications@example.com>"
smtp_url_env = "SMTP_URL"

[[endpoints]]
id = "sms-{suffix}"
app_id = "{app_a}"
channel = "sms"
from = "+15550000000"
account_sid_env = "TWILIO_ACCOUNT_SID"
auth_token_env = "TWILIO_AUTH_TOKEN"

[[endpoints]]
id = "ops-b-{suffix}"
app_id = "{app_b}"
channel = "discord"
webhook_url_env = "DISCORD_URL"
"#
    );
    let config: Config = toml::from_str(&raw).expect("test config parses");
    config.validate().expect("test config validates");
    config
}

fn registry(suffix: &str, app_a: &str, app_b: &str) -> AuthRegistry {
    AuthRegistry::from_specs(vec![
        KeySpec {
            token: format!("admin-a-{suffix}"),
            app_id: app_a.to_string(),
            name: "admin".to_string(),
            scopes: vec![Scope::Notify, Scope::Admin],
        },
        KeySpec {
            token: format!("notify-a-{suffix}"),
            app_id: app_a.to_string(),
            name: "ci".to_string(),
            scopes: vec![Scope::Notify],
        },
        KeySpec {
            token: format!("admin-b-{suffix}"),
            app_id: app_b.to_string(),
            name: "admin".to_string(),
            scopes: vec![Scope::Notify, Scope::Admin],
        },
    ])
    .expect("registry")
}

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    idempotency_key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(key) = idempotency_key {
        request = request.header("idempotency-key", key);
    }

    let request = request
        .body(body.map_or_else(Body::empty, |value| {
            Body::from(serde_json::to_vec(&value).expect("serialize body"))
        }))
        .expect("request builds");

    let response = app.clone().oneshot(request).await.expect("router responds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, headers, json)
}

#[tokio::test]
async fn intake_lifecycle() {
    if database_url().is_none() {
        eprintln!("skipping intake_lifecycle: NOTIFIER_TEST_DATABASE_URL is not set");
        return;
    }

    let pool = pool().await;
    let suffix = uuid::Uuid::now_v7().simple().to_string()[..8].to_string();
    let app_a = format!("app-a-{suffix}");
    let app_b = format!("app-b-{suffix}");
    let admin = format!("admin-a-{suffix}");
    let notify = format!("notify-a-{suffix}");
    let other = format!("admin-b-{suffix}");

    let state = AppState::new(
        Arc::new(config(&suffix, &app_a, &app_b)),
        pool.clone(),
        Role::Api,
        Arc::new(registry(&suffix, &app_a, &app_b)),
    );
    let app = api::router(state);

    let event = format!("build_failed_{suffix}");
    let template_uri = format!("/v1/templates/{event}");
    let rules_uri = format!("/v1/routing-rules/{event}");

    let (status, _, body) = send(
        &app,
        Method::PUT,
        &template_uri,
        Some(&admin),
        None,
        Some(json!({
            "subject": "Build failed: {{ data.repo }}",
            "default_body": "Build {{ data.repo }} failed",
            "channel_bodies": { "discord": "**Build failed:** {{ data.repo }}" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, _, body) = send(
        &app,
        Method::PUT,
        &rules_uri,
        Some(&admin),
        None,
        Some(json!({
            "rules": [
                {
                    "priority": 10,
                    "match": { "recipient": { "attributes": { "tier": "oncall" } } },
                    "actions": [
                        { "channel": "discord", "endpoint": format!("ops-{suffix}") },
                        { "channel": "email", "endpoint": format!("smtp-{suffix}"), "to": "recipient.email" },
                        { "channel": "sms", "endpoint": format!("sms-{suffix}"), "to": "recipient.phone" }
                    ]
                },
                {
                    "priority": 100,
                    "match": {},
                    "actions": [
                        { "channel": "discord", "endpoint": format!("ops-{suffix}") },
                        { "channel": "webhook", "endpoint": format!("hook-{suffix}") }
                    ]
                }
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let request = json!({
        "event": event,
        "data": { "repo": "notifier", "run_url": "https://ci.example.com/runs/42" },
        "recipient": {
            "id": "oncall-primary",
            "email": "oncall@example.com",
            "phone": "+15551234567",
            "attributes": { "tier": "oncall" }
        }
    });

    let (status, _, body) = send(
        &app,
        Method::POST,
        "/v1/notifications",
        Some(&notify),
        Some("build-12345"),
        Some(request.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "queued");
    assert_eq!(body["template"]["name"], event);
    assert_eq!(body["template"]["version"], 1);

    let deliveries = body["deliveries"].as_array().expect("deliveries");
    assert_eq!(deliveries.len(), 3);
    let mut channels: Vec<&str> = deliveries
        .iter()
        .map(|delivery| delivery["channel"].as_str().unwrap())
        .collect();
    channels.sort_unstable();
    assert_eq!(channels, ["discord", "email", "sms"]);
    let notification_id = body["id"].as_str().unwrap().to_string();
    let dead_candidate = deliveries[0]["id"].as_str().unwrap().to_string();

    // Replay with the same key and body returns the stored state.
    let (status, _, replay) = send(
        &app,
        Method::POST,
        "/v1/notifications",
        Some(&notify),
        Some("build-12345"),
        Some(request.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay["id"], notification_id);
    assert_eq!(replay["deliveries"].as_array().unwrap().len(), 3);

    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM deliveries WHERE app_id = $1 AND notification_id = $2",
    )
    .bind(&app_a)
    .bind(uuid::Uuid::parse_str(&notification_id).unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 3, "replay must not create deliveries");

    // The same key with a different body conflicts.
    let (status, _, body) = send(
        &app,
        Method::POST,
        "/v1/notifications",
        Some(&notify),
        Some("build-12345"),
        Some(json!({
            "event": event,
            "data": { "repo": "different" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "idempotency_conflict");

    // Status is app-scoped.
    let status_uri = format!("/v1/notifications/{notification_id}");
    let (status, _, body) = send(&app, Method::GET, &status_uri, Some(&notify), None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "queued");

    let (status, _, body) = send(&app, Method::GET, &status_uri, Some(&other), None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "notification_not_found");

    // Missing recipient attributes are distinguished from invalid ones.
    let (status, _, body) = send(
        &app,
        Method::POST,
        "/v1/notifications",
        Some(&notify),
        None,
        Some(json!({
            "event": event,
            "data": { "repo": "notifier" },
            "recipient": { "attributes": { "tier": "oncall" } }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "recipient_attribute_missing");

    let (status, _, body) = send(
        &app,
        Method::POST,
        "/v1/notifications",
        Some(&notify),
        None,
        Some(json!({
            "event": event,
            "data": { "repo": "notifier" },
            "recipient": {
                "email": "not-an-email",
                "phone": "+15551234567",
                "attributes": { "tier": "oncall" }
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_recipient");

    // No rule and no template are separate 422s.
    let (status, _, body) = send(
        &app,
        Method::POST,
        "/v1/notifications",
        Some(&notify),
        None,
        Some(json!({ "event": format!("never_{suffix}"), "data": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "no_route");

    let orphan = format!("orphan_{suffix}");
    let (status, _, _) = send(
        &app,
        Method::PUT,
        &format!("/v1/routing-rules/{orphan}"),
        Some(&admin),
        None,
        Some(json!({
            "rules": [{ "priority": 1, "match": {}, "actions": [
                { "channel": "discord", "endpoint": format!("ops-{suffix}") }
            ]}]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, body) = send(
        &app,
        Method::POST,
        "/v1/notifications",
        Some(&notify),
        None,
        Some(json!({ "event": orphan, "data": {} })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "unknown_template");

    // Retry is only allowed for dead deliveries, and preserves attempts.
    let retry_uri = format!("/v1/deliveries/{dead_candidate}/retry");
    let (status, _, body) = send(&app, Method::POST, &retry_uri, Some(&notify), None, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "delivery_not_dead");

    sqlx::query("UPDATE deliveries SET status = 'dead', attempt_count = 6 WHERE id = $1")
        .bind(uuid::Uuid::parse_str(&dead_candidate).unwrap())
        .execute(&pool)
        .await
        .unwrap();

    let (status, _, body) = send(&app, Method::POST, &retry_uri, Some(&notify), None, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "queued");
    assert_eq!(body["attempt_count"], 6);

    let status: String = sqlx::query_scalar("SELECT status FROM deliveries WHERE id = $1")
        .bind(uuid::Uuid::parse_str(&dead_candidate).unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "queued");

    // Cleanup.
    sqlx::query("DELETE FROM deliveries WHERE app_id = $1 OR app_id = $2")
        .bind(&app_a)
        .bind(&app_b)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM notifications WHERE app_id = $1 OR app_id = $2")
        .bind(&app_a)
        .bind(&app_b)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM routing_rules WHERE app_id = $1 OR app_id = $2")
        .bind(&app_a)
        .bind(&app_b)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM templates WHERE app_id = $1 OR app_id = $2")
        .bind(&app_a)
        .bind(&app_b)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

#[tokio::test]
async fn rate_limit_is_per_app() {
    if database_url().is_none() {
        eprintln!("skipping rate_limit_is_per_app: NOTIFIER_TEST_DATABASE_URL is not set");
        return;
    }

    let pool = pool().await;
    let suffix = uuid::Uuid::now_v7().simple().to_string()[..8].to_string();
    let app_a = format!("rl-a-{suffix}");
    let app_b = format!("rl-b-{suffix}");

    let raw = format!(
        r#"
[server]
bind = "127.0.0.1:0"

[rate_limit]
requests_per_minute = 1
burst = 1

[[endpoints]]
id = "ops-{suffix}"
app_id = "{app_a}"
channel = "discord"
webhook_url_env = "DISCORD_URL"

[[endpoints]]
id = "ops-b-{suffix}"
app_id = "{app_b}"
channel = "discord"
webhook_url_env = "DISCORD_URL"
"#
    );
    let config: Config = toml::from_str(&raw).expect("config");
    config.validate().expect("valid");

    let state = AppState::new(
        Arc::new(config),
        pool.clone(),
        Role::Api,
        Arc::new(registry(&suffix, &app_a, &app_b)),
    );
    let app = api::router(state);

    let token_a = format!("admin-a-{suffix}");
    let token_b = format!("admin-b-{suffix}");
    let uri = format!("/v1/templates/missing-{suffix}");

    let (status_a1, _, _) = send(&app, Method::GET, &uri, Some(&token_a), None, None).await;
    assert_eq!(status_a1, StatusCode::NOT_FOUND);

    let (status_a2, headers, body) =
        send(&app, Method::GET, &uri, Some(&token_a), None, None).await;
    assert_eq!(status_a2, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["code"], "rate_limited");
    let retry_after = headers
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .expect("Retry-After header");
    assert!(retry_after >= 1);

    // A different app has its own bucket.
    let (status_b, _, _) = send(&app, Method::GET, &uri, Some(&token_b), None, None).await;
    assert_eq!(status_b, StatusCode::NOT_FOUND);

    pool.close().await;
}
