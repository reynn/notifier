//! Typed configuration loaded from a TOML file plus environment secrets.
//!
//! Secrets are never stored in the file; the file holds environment variable
//! names. Structural problems fail startup. Unresolved secrets fail readiness,
//! so a deployment can boot to a diagnosable 503 instead of accepting work it
//! cannot deliver.

use std::{
    collections::HashSet,
    env, fmt, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use serde::Deserialize;

/// Which process is loading the configuration. The API needs tokens and rate
/// limit settings; the worker only needs database and endpoint credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Api,
    Worker,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Worker => "worker",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub rate_limit: RateLimitConfig,
    pub database: DatabaseConfig,
    pub worker: WorkerConfig,
    pub endpoints: Vec<EndpointConfig>,
    pub api_keys: Vec<ApiKeyConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub bind: String,
    pub max_actions_per_rule: usize,
    pub request_limit_kb: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0:8080".to_string(),
            max_actions_per_rule: 20,
            request_limit_kb: 256,
        }
    }
}

impl ServerConfig {
    pub fn bind_addr(&self) -> Result<SocketAddr, ConfigError> {
        self.bind.parse().map_err(|_| {
            ConfigError::new(vec![format!(
                "server.bind is not a socket address: {}",
                self.bind
            )])
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RateLimitConfig {
    pub requests_per_minute: u32,
    pub burst: u32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            requests_per_minute: 600,
            burst: 100,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DatabaseConfig {
    pub url_env: String,
    pub max_connections: u32,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url_env: "DATABASE_URL".to_string(),
            max_connections: 20,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WorkerConfig {
    pub worker_id_env: String,
    pub poll_interval_ms: u64,
    pub batch_size: i64,
    pub send_timeout_secs: u64,
    pub max_attempts: i32,
    pub lease_secs: i64,
    pub retention_days: i64,
    pub health_bind: String,
    /// Delay before each retry. Attempt 1 uses the first entry, and so on; the
    /// last entry repeats if `max_attempts` outlives the list.
    pub backoff_secs: Vec<u64>,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            worker_id_env: "HOSTNAME".to_string(),
            poll_interval_ms: 250,
            batch_size: 20,
            send_timeout_secs: 15,
            max_attempts: 6,
            lease_secs: 300,
            retention_days: 30,
            health_bind: "0.0.0.0:8081".to_string(),
            backoff_secs: vec![30, 120, 600, 3600, 21600],
        }
    }
}

impl WorkerConfig {
    pub fn health_addr(&self) -> Result<SocketAddr, ConfigError> {
        self.health_bind.parse().map_err(|_| {
            ConfigError::new(vec![format!(
                "worker.health_bind is not a socket address: {}",
                self.health_bind
            )])
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelKind {
    Discord,
    Email,
    Sms,
    Webhook,
}

impl ChannelKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discord => "discord",
            Self::Email => "email",
            Self::Sms => "sms",
            Self::Webhook => "webhook",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct EndpointConfig {
    pub id: String,
    pub app_id: String,
    pub channel: ChannelKind,
    pub webhook_url_env: Option<String>,
    pub from: Option<String>,
    pub smtp_url_env: Option<String>,
    pub account_sid_env: Option<String>,
    pub auth_token_env: Option<String>,
    pub url: Option<String>,
    pub signing_secret_env: Option<String>,
}

impl EndpointConfig {
    /// Environment variables this endpoint needs before it can be used.
    fn secret_refs(&self) -> Vec<&str> {
        [
            self.webhook_url_env.as_deref(),
            self.smtp_url_env.as_deref(),
            self.account_sid_env.as_deref(),
            self.auth_token_env.as_deref(),
            self.signing_secret_env.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Notify,
    Admin,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApiKeyConfig {
    pub app_id: String,
    pub name: String,
    pub token_env: String,
    pub scopes: Vec<Scope>,
}

#[derive(Debug, Clone)]
pub struct ConfigError {
    messages: Vec<String>,
}

impl ConfigError {
    pub fn new(messages: Vec<String>) -> Self {
        Self { messages }
    }

    pub fn messages(&self) -> &[String] {
        &self.messages
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid configuration: {}", self.messages.join("; "))
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Loads the config named by `NOTIFIER_CONFIG`, defaulting to
    /// `config/notifier.toml`, and then runs structural validation.
    pub fn load() -> Result<Self, ConfigError> {
        let path = env::var("NOTIFIER_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("config/notifier.toml"));
        Self::load_from_path(&path)
    }

    pub fn load_from_path(path: &Path) -> Result<Self, ConfigError> {
        let raw = fs::read_to_string(path).map_err(|err| {
            ConfigError::new(vec![format!(
                "cannot read config file {}: {err}",
                path.display()
            )])
        })?;
        let config: Self = toml::from_str(&raw).map_err(|err| {
            ConfigError::new(vec![format!(
                "cannot parse config file {}: {err}",
                path.display()
            )])
        })?;
        config.validate()?;
        Ok(config)
    }

    /// Structural checks. These are deployment mistakes that no amount of
    /// waiting can fix, so they fail startup rather than readiness.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut problems = Vec::new();

        if self.server.max_actions_per_rule == 0 {
            problems.push("server.max_actions_per_rule must be greater than zero".to_string());
        }
        if self.server.request_limit_kb == 0 {
            problems.push("server.request_limit_kb must be greater than zero".to_string());
        }
        if self.rate_limit.burst == 0 {
            problems.push("rate_limit.burst must be greater than zero".to_string());
        }
        if self.rate_limit.requests_per_minute == 0 {
            problems.push("rate_limit.requests_per_minute must be greater than zero".to_string());
        }
        if self.database.max_connections == 0 {
            problems.push("database.max_connections must be greater than zero".to_string());
        }
        if self.worker.batch_size <= 0 {
            problems.push("worker.batch_size must be greater than zero".to_string());
        }
        if self.worker.poll_interval_ms == 0 {
            problems.push("worker.poll_interval_ms must be greater than zero".to_string());
        }
        if self.worker.max_attempts <= 0 {
            problems.push("worker.max_attempts must be greater than zero".to_string());
        }
        if self.worker.backoff_secs.is_empty() {
            problems.push("worker.backoff_secs must not be empty".to_string());
        }
        if self.worker.backoff_secs.contains(&0) {
            problems.push("worker.backoff_secs entries must be greater than zero".to_string());
        }
        if self.worker.lease_secs < self.worker.send_timeout_secs as i64 * 2 {
            problems.push(
                "worker.lease_secs must be at least twice worker.send_timeout_secs".to_string(),
            );
        }
        if self.worker.retention_days <= 0 {
            problems.push("worker.retention_days must be greater than zero".to_string());
        }

        let mut endpoint_ids = HashSet::new();
        for endpoint in &self.endpoints {
            if endpoint.id.trim().is_empty() {
                problems.push("endpoint id must not be empty".to_string());
                continue;
            }
            if !endpoint_ids.insert(endpoint.id.as_str()) {
                problems.push(format!("duplicate endpoint id: {}", endpoint.id));
            }
            if endpoint.app_id.trim().is_empty() {
                problems.push(format!("endpoint {} has an empty app_id", endpoint.id));
            }
            match endpoint.channel {
                ChannelKind::Discord => {
                    require(
                        &mut problems,
                        endpoint.webhook_url_env.as_ref(),
                        &format!("endpoint {} (discord) needs webhook_url_env", endpoint.id),
                    );
                }
                ChannelKind::Email => {
                    require(
                        &mut problems,
                        endpoint.smtp_url_env.as_ref(),
                        &format!("endpoint {} (email) needs smtp_url_env", endpoint.id),
                    );
                    require(
                        &mut problems,
                        endpoint.from.as_ref(),
                        &format!("endpoint {} (email) needs from", endpoint.id),
                    );
                }
                ChannelKind::Sms => {
                    require(
                        &mut problems,
                        endpoint.account_sid_env.as_ref(),
                        &format!("endpoint {} (sms) needs account_sid_env", endpoint.id),
                    );
                    require(
                        &mut problems,
                        endpoint.auth_token_env.as_ref(),
                        &format!("endpoint {} (sms) needs auth_token_env", endpoint.id),
                    );
                    require(
                        &mut problems,
                        endpoint.from.as_ref(),
                        &format!("endpoint {} (sms) needs from", endpoint.id),
                    );
                }
                ChannelKind::Webhook => {
                    match endpoint.url.as_deref() {
                        Some(url) if url.starts_with("https://") => {}
                        Some(url) => problems.push(format!(
                            "endpoint {} (webhook) url must be https: {url}",
                            endpoint.id
                        )),
                        None => {
                            problems.push(format!("endpoint {} (webhook) needs a url", endpoint.id))
                        }
                    }
                    require(
                        &mut problems,
                        endpoint.signing_secret_env.as_ref(),
                        &format!(
                            "endpoint {} (webhook) needs signing_secret_env",
                            endpoint.id
                        ),
                    );
                }
            }
        }

        let mut key_names = HashSet::new();
        for key in &self.api_keys {
            if key.name.trim().is_empty() {
                problems.push(format!("api key for app {} has an empty name", key.app_id));
            }
            if !key_names.insert((key.app_id.as_str(), key.name.as_str())) {
                problems.push(format!(
                    "duplicate api key {} for app {}",
                    key.name, key.app_id
                ));
            }
            if key.token_env.trim().is_empty() {
                problems.push(format!(
                    "api key {} for app {} has an empty token_env",
                    key.name, key.app_id
                ));
            }
            if key.scopes.is_empty() {
                problems.push(format!(
                    "api key {} for app {} has no scopes",
                    key.name, key.app_id
                ));
            }
        }

        if problems.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::new(problems))
        }
    }

    /// Secrets and keys that must resolve before the process can accept its
    /// role's work. Returned as human-readable problems for `/readyz`.
    pub fn readiness_problems(&self, role: Role) -> Vec<String> {
        let mut problems = Vec::new();

        for endpoint in &self.endpoints {
            for name in endpoint.secret_refs() {
                if !env_is_set(name) {
                    problems.push(format!(
                        "endpoint {} needs environment variable {name}",
                        endpoint.id
                    ));
                }
            }
        }

        if !env_is_set(&self.database.url_env) {
            problems.push(format!(
                "database needs environment variable {}",
                self.database.url_env
            ));
        }

        if role == Role::Api {
            for key in &self.api_keys {
                if !env_is_set(&key.token_env) {
                    problems.push(format!(
                        "api key {} for app {} needs environment variable {}",
                        key.name, key.app_id, key.token_env
                    ));
                }
            }
            if !self
                .api_keys
                .iter()
                .any(|key| key.scopes.contains(&Scope::Admin))
            {
                problems.push("no api key with admin scope is configured".to_string());
            }
        }

        problems
    }

    pub fn database_url(&self) -> Result<String, ConfigError> {
        let name = &self.database.url_env;
        match env::var(name) {
            Ok(value) if !value.trim().is_empty() => Ok(value),
            _ => Err(ConfigError::new(vec![format!(
                "database environment variable {name} is not set"
            )])),
        }
    }

    pub fn worker_id(&self) -> String {
        env::var(&self.worker.worker_id_env)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| format!("worker-{}", uuid::Uuid::now_v7()))
    }

    /// Describe the loaded shape without printing secret values.
    pub fn summary(&self, role: Role) -> String {
        format!(
            "role={} endpoints={} apps={} api_keys={}",
            role.as_str(),
            self.endpoints.len(),
            self.app_ids().len(),
            self.api_keys.len()
        )
    }

    /// Looks up a deployment endpoint by app and id. Rules can only refer to
    /// endpoints that exist here.
    pub fn endpoint(&self, app_id: &str, id: &str) -> Option<&EndpointConfig> {
        self.endpoints
            .iter()
            .find(|endpoint| endpoint.app_id == app_id && endpoint.id == id)
    }

    pub fn app_ids(&self) -> HashSet<&str> {
        let mut apps: HashSet<&str> = self.endpoints.iter().map(|e| e.app_id.as_str()).collect();
        apps.extend(self.api_keys.iter().map(|k| k.app_id.as_str()));
        apps
    }
}

fn require(problems: &mut Vec<String>, value: Option<&String>, message: &str) {
    match value {
        Some(value) if !value.trim().is_empty() => {}
        _ => problems.push(message.to_string()),
    }
}

fn env_is_set(name: &str) -> bool {
    env::var(name)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../config/notifier.toml");

    fn parse(raw: &str) -> Config {
        toml::from_str(raw).expect("valid toml")
    }

    #[test]
    fn checked_in_example_is_structurally_valid() {
        let config = parse(EXAMPLE);
        config.validate().expect("example config should validate");
        assert!(!config.endpoints.is_empty());
        assert!(
            config
                .api_keys
                .iter()
                .any(|key| key.scopes.contains(&Scope::Admin))
        );
    }

    #[test]
    fn duplicate_endpoint_ids_are_rejected() {
        let raw = r#"
[[endpoints]]
id = "ops"
app_id = "default"
channel = "discord"
webhook_url_env = "DISCORD_URL"

[[endpoints]]
id = "ops"
app_id = "default"
channel = "webhook"
url = "https://example.com/hook"
signing_secret_env = "HOOK_SECRET"
"#;
        let config = parse(raw);
        let err = config.validate().expect_err("duplicate id should fail");
        assert!(err.to_string().contains("duplicate endpoint id"));
    }

    #[test]
    fn webhook_endpoints_require_https() {
        let raw = r#"
[[endpoints]]
id = "hook"
app_id = "default"
channel = "webhook"
url = "http://example.com/hook"
signing_secret_env = "HOOK_SECRET"
"#;
        let config = parse(raw);
        let err = config.validate().expect_err("http url should fail");
        assert!(err.to_string().contains("must be https"));
    }

    #[test]
    fn lease_must_exceed_twice_the_send_timeout() {
        let raw = r#"
[worker]
send_timeout_secs = 15
lease_secs = 20
"#;
        let config = parse(raw);
        let err = config.validate().expect_err("short lease should fail");
        assert!(err.to_string().contains("lease_secs"));
    }

    #[test]
    fn readiness_reports_missing_secrets_without_leaking_values() {
        // Use names that are very unlikely to exist.
        let raw = r#"
[rate_limit]
requests_per_minute = 10
burst = 2

[[endpoints]]
id = "hook"
app_id = "default"
channel = "webhook"
url = "https://example.com/hook"
signing_secret_env = "NOTIFIER_TEST_MISSING_SECRET"

[[api_keys]]
app_id = "default"
name = "ci"
token_env = "NOTIFIER_TEST_MISSING_TOKEN"
scopes = ["notify"]
"#;
        let config = parse(raw);
        config.validate().unwrap();
        let problems = config.readiness_problems(Role::Worker);
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains("NOTIFIER_TEST_MISSING_SECRET"))
        );
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains("NOTIFIER_TEST_MISSING_DATABASE"))
                || problems
                    .iter()
                    .any(|problem| problem.contains("DATABASE_URL"))
        );

        let api_problems = config.readiness_problems(Role::Api);
        assert!(
            api_problems
                .iter()
                .any(|problem| problem.contains("NOTIFIER_TEST_MISSING_TOKEN"))
        );
        assert!(
            api_problems
                .iter()
                .any(|problem| problem.contains("admin scope"))
        );
    }
}
