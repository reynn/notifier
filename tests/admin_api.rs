//! Admin control-plane integration tests.
//!
//! These require a disposable Postgres. Set `NOTIFIER_TEST_DATABASE_URL` to a
//! database the test may migrate and write; otherwise the test skips.
//!
//!   NOTIFIER_TEST_DATABASE_URL=postgres://notifier@127.0.0.1:55432/notifier \
//!     cargo test --test admin_api

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode, header},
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
            token: format!("admin-b-{suffix}"),
            app_id: app_b.to_string(),
            name: "admin".to_string(),
            scopes: vec![Scope::Admin],
        },
        KeySpec {
            token: format!("notify-a-{suffix}"),
            app_id: app_a.to_string(),
            name: "ci".to_string(),
            scopes: vec![Scope::Notify],
        },
    ])
    .expect("registry")
}

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }

    let request = request
        .body(body.map_or_else(Body::empty, |value| {
            Body::from(serde_json::to_vec(&value).expect("serialize body"))
        }))
        .expect("request builds");

    let response = app.clone().oneshot(request).await.expect("router responds");
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()))
    };
    (status, json)
}

#[tokio::test]
async fn admin_control_plane() {
    if database_url().is_none() {
        eprintln!("skipping admin_control_plane: NOTIFIER_TEST_DATABASE_URL is not set");
        return;
    }

    let pool = pool().await;
    let suffix = uuid::Uuid::now_v7().simple().to_string()[..8].to_string();
    let app_a = format!("app-a-{suffix}");
    let app_b = format!("app-b-{suffix}");
    let token_a = format!("admin-a-{suffix}");
    let token_b = format!("admin-b-{suffix}");
    let token_notify = format!("notify-a-{suffix}");

    let state = AppState::new(
        Arc::new(config(&suffix, &app_a, &app_b)),
        pool.clone(),
        Role::Api,
        Arc::new(registry(&suffix, &app_a, &app_b)),
    );
    let app = api::router(state);

    let template_uri = format!("/v1/templates/build_failed_{suffix}");
    let event = format!("build_failed_{suffix}");
    let rules_uri = format!("/v1/routing-rules/{event}");

    // Missing and under-scoped tokens.
    let (status, body) = send(&app, Method::GET, &template_uri, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "unauthorized");

    let payload = json!({
        "default_body": "Build {{ data.repo }} failed",
        "activate": true
    });
    let (status, body) = send(
        &app,
        Method::PUT,
        &template_uri,
        Some(&token_notify),
        Some(payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "forbidden");

    // Create the first immutable version.
    let (status, body) = send(
        &app,
        Method::PUT,
        &template_uri,
        Some(&token_a),
        Some(json!({
            "subject": "Build failed: {{ data.repo }}",
            "default_body": "Build {{ data.repo }} failed",
            "channel_bodies": { "discord": "**Build failed:** {{ data.repo }}" },
            "activate": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["name"], format!("build_failed_{suffix}"));
    assert_eq!(body["version"], 1);
    assert_eq!(body["is_current"], true);

    let (status, body) = send(&app, Method::GET, &template_uri, Some(&token_a), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["version"], 1);
    assert_eq!(
        body["channel_bodies"]["discord"],
        "**Build failed:** {{ data.repo }}"
    );

    // Cross-app reads are not found, not forbidden.
    let (status, body) = send(&app, Method::GET, &template_uri, Some(&token_b), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "template_not_found");

    let version_uri = format!("{template_uri}/versions/1");
    let (status, body) = send(&app, Method::GET, &version_uri, Some(&token_a), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["version"], 1);

    let missing_version = format!("{template_uri}/versions/99");
    let (status, _) = send(&app, Method::GET, &missing_version, Some(&token_a), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Validation failures.
    let (status, body) = send(
        &app,
        Method::PUT,
        &template_uri,
        Some(&token_a),
        Some(json!({ "default_body": "{{ data.repo" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "template_invalid");

    let (status, body) = send(
        &app,
        Method::PUT,
        &template_uri,
        Some(&token_a),
        Some(json!({
            "default_body": "hello",
            "channel_bodies": { "carrier_pigeon": "hello" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "template_invalid");

    let (status, body) = send(
        &app,
        Method::PUT,
        &template_uri,
        Some(&token_a),
        Some(json!({ "default_body": "hello", "unexpected": true })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_json");

    // A non-activated version is stored but does not become current.
    let (status, body) = send(
        &app,
        Method::PUT,
        &template_uri,
        Some(&token_a),
        Some(json!({
            "default_body": "Build {{ data.repo }} failed again",
            "activate": false
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["version"], 2);
    assert_eq!(body["is_current"], false);

    let (status, body) = send(&app, Method::GET, &template_uri, Some(&token_a), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["version"], 1,
        "current version must remain pinned at 1"
    );

    // Rules: create, read, replace.
    let rules = json!({
        "rules": [
            {
                "priority": 10,
                "match": { "recipient": { "attributes": { "tier": "oncall" } } },
                "actions": [
                    { "channel": "discord", "endpoint": format!("ops-{suffix}") },
                    { "channel": "email", "endpoint": format!("smtp-{suffix}"), "to": "recipient.email" }
                ]
            },
            {
                "priority": 100,
                "match": {},
                "actions": [
                    { "channel": "webhook", "endpoint": format!("hook-{suffix}") }
                ]
            }
        ]
    });

    let (status, body) = send(
        &app,
        Method::PUT,
        &rules_uri,
        Some(&token_a),
        Some(rules.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rule_set_version"], 1);
    assert_eq!(body["rules"], 2);

    let (status, body) = send(&app, Method::GET, &rules_uri, Some(&token_a), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["rule_set_version"], 1);
    assert_eq!(body["rules"].as_array().unwrap().len(), 2);
    assert_eq!(body["rules"][0]["priority"], 10);
    assert_eq!(body["rules"][1]["priority"], 100);
    assert_eq!(
        body["rules"][0]["match"]["recipient"]["attributes"]["tier"],
        "oncall"
    );

    // Cross-app rule reads and endpoint references fail.
    let (status, body) = send(&app, Method::GET, &rules_uri, Some(&token_b), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "rules_not_found");

    let cross_app_endpoint = json!({
        "rules": [{ "priority": 1, "match": {}, "actions": [
            { "channel": "discord", "endpoint": format!("ops-{suffix}") }
        ]}]
    });
    let (status, body) = send(
        &app,
        Method::PUT,
        &rules_uri,
        Some(&token_b),
        Some(cross_app_endpoint),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_rule_set");

    // Duplicate priorities are a conflict.
    let duplicate = json!({
        "rules": [
            { "priority": 5, "match": {}, "actions": [
                { "channel": "discord", "endpoint": format!("ops-{suffix}") }
            ]},
            { "priority": 5, "match": {}, "actions": [
                { "channel": "discord", "endpoint": format!("ops-{suffix}") }
            ]}
        ]
    });
    let (status, body) = send(
        &app,
        Method::PUT,
        &rules_uri,
        Some(&token_a),
        Some(duplicate),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "duplicate_priority");

    // Missing catch-all is rejected.
    let no_catch_all = json!({
        "rules": [{ "priority": 1, "match": { "recipient": { "id": "x" } }, "actions": [
            { "channel": "discord", "endpoint": format!("ops-{suffix}") }
        ]}]
    });
    let (status, body) = send(
        &app,
        Method::PUT,
        &rules_uri,
        Some(&token_a),
        Some(no_catch_all),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("catch-all")
    );

    // Replacement creates version 2 and leaves only the new active set.
    let (status, body) = send(&app, Method::PUT, &rules_uri, Some(&token_a), Some(rules)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["rule_set_version"], 2);

    let (status, body) = send(&app, Method::GET, &rules_uri, Some(&token_a), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["rule_set_version"], 2);
    assert_eq!(body["rules"].as_array().unwrap().len(), 2);

    // Unknown event.
    let unknown = format!("/v1/routing-rules/never_{suffix}");
    let (status, body) = send(&app, Method::GET, &unknown, Some(&token_a), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "rules_not_found");

    // Cleanup this test's control-plane rows.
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

/// The checked-in seed must remain usable through the same validation path the
/// admin API uses.
#[test]
fn seed_shaped_content_is_valid() {
    let config = config("seed", "default", "other");
    let rules: Vec<notifier::routing::RuleInput> = serde_json::from_value(json!([
        {
            "priority": 10,
            "match": { "recipient": { "attributes": { "tier": "oncall" } } },
            "actions": [
                { "channel": "discord", "endpoint": "ops-seed" },
                { "channel": "webhook", "endpoint": "hook-seed" },
                { "channel": "email", "endpoint": "smtp-seed", "to": "recipient.email" },
                { "channel": "sms", "endpoint": "sms-seed", "to": "recipient.phone" }
            ]
        },
        {
            "priority": 100,
            "match": {},
            "actions": [
                { "channel": "discord", "endpoint": "ops-seed" },
                { "channel": "webhook", "endpoint": "hook-seed" }
            ]
        }
    ]))
    .expect("rules parse");

    let validated = notifier::routing::validate_rule_set(&config.endpoints, "default", &rules, 20)
        .expect("seed rules validate");
    assert_eq!(validated.len(), 2);

    let mut channel_bodies = BTreeMap::new();
    channel_bodies.insert(
        notifier::domain::Channel::Discord,
        "**Build failed:** {{ data.repo }}".to_string(),
    );
    channel_bodies.insert(
        notifier::domain::Channel::Sms,
        "Build failed: {{ data.repo }}".to_string(),
    );
    let template = notifier::templates::NewTemplate {
        name: "build_failed".to_string(),
        subject: Some("Build failed: {{ data.repo }}".to_string()),
        default_body: "Build {{ data.repo }} failed. {{ data.run_url }}".to_string(),
        channel_bodies,
        activate: true,
    };
    notifier::templates::validate(&template).expect("seed template validates");
}
