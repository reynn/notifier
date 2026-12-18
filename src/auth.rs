//! Bearer token authentication and scope checks.
//!
//! Tokens are compared by SHA-256 digest in constant time across the whole
//! key table, so neither timing nor early return reveals which key matched.

use std::collections::HashSet;

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{
    api::AppState,
    config::{Config, Scope},
    error::ApiError,
};

pub const ADMIN_SCOPE: Scope = Scope::Admin;

#[derive(Debug, Clone)]
pub struct ApiKey {
    pub app_id: String,
    pub name: String,
    pub scopes: HashSet<Scope>,
}

impl ApiKey {
    pub fn has(&self, scope: Scope) -> bool {
        self.scopes.contains(&scope)
    }
}

#[derive(Debug)]
struct Entry {
    token_hash: [u8; 32],
    key: ApiKey,
}

#[derive(Debug, Default)]
pub struct AuthRegistry {
    entries: Vec<Entry>,
}

/// Test and bootstrap constructor input. `from_config` resolves the token from
/// the environment before creating a spec.
#[derive(Debug, Clone)]
pub struct KeySpec {
    pub token: String,
    pub app_id: String,
    pub name: String,
    pub scopes: Vec<Scope>,
}

impl AuthRegistry {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Resolves every configured key from its environment variable. Keys whose
    /// variable is missing are skipped; readiness already reports them, and a
    /// deployment may legitimately start before secrets are mounted.
    pub fn from_config(config: &Config) -> anyhow::Result<Self> {
        let mut specs = Vec::new();
        for key in &config.api_keys {
            match std::env::var(&key.token_env) {
                Ok(token) if !token.trim().is_empty() => {
                    specs.push(KeySpec {
                        token,
                        app_id: key.app_id.clone(),
                        name: key.name.clone(),
                        scopes: key.scopes.clone(),
                    });
                }
                _ => {
                    tracing::warn!(
                        key = %key.name,
                        app = %key.app_id,
                        env = %key.token_env,
                        "api key skipped: environment variable is not set"
                    );
                }
            }
        }
        Self::from_specs(specs)
    }

    pub fn from_specs(specs: Vec<KeySpec>) -> anyhow::Result<Self> {
        let mut entries: Vec<Entry> = Vec::with_capacity(specs.len());
        for spec in specs {
            if spec.token.trim().is_empty() {
                anyhow::bail!("api key {} has an empty token", spec.name);
            }
            let token_hash: [u8; 32] = Sha256::digest(spec.token.as_bytes()).into();
            if entries
                .iter()
                .any(|entry| bool::from(entry.token_hash.ct_eq(&token_hash)))
            {
                anyhow::bail!(
                    "refusing to start with an ambiguous token: duplicate value for {} / {}",
                    spec.app_id,
                    spec.name
                );
            }
            entries.push(Entry {
                token_hash,
                key: ApiKey {
                    app_id: spec.app_id,
                    name: spec.name,
                    scopes: spec.scopes.into_iter().collect(),
                },
            });
        }
        Ok(Self { entries })
    }

    /// Returns the key for a presented token, or `None`. Every entry is
    /// compared; there is no early exit.
    pub fn authenticate(&self, presented: &str) -> Option<&ApiKey> {
        let presented: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
        let mut matched: Option<&ApiKey> = None;
        for entry in &self.entries {
            if bool::from(entry.token_hash.ct_eq(&presented)) {
                matched = Some(&entry.key);
            }
        }
        matched
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// The authenticated caller. Handlers derive the app id from this, never from
/// the request body.
#[derive(Debug, Clone)]
pub struct AuthContext {
    pub app_id: String,
    pub key_name: String,
    pub scopes: HashSet<Scope>,
}

impl AuthContext {
    pub fn has(&self, scope: Scope) -> bool {
        self.scopes.contains(&scope)
    }
}

impl axum::extract::FromRequestParts<AppState> for AuthContext {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let header = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .ok_or_else(ApiError::unauthorized)?;
        let value = header.to_str().map_err(|_| ApiError::unauthorized())?;
        let token = value
            .strip_prefix("Bearer ")
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or_else(ApiError::unauthorized)?;

        let key = state
            .auth
            .authenticate(token)
            .ok_or_else(ApiError::unauthorized)?;

        if let Err(retry_after_secs) = state.limiter.check(&key.app_id) {
            state.metrics.rate_limited(&key.app_id);
            return Err(ApiError::TooManyRequests { retry_after_secs });
        }

        Ok(Self {
            app_id: key.app_id.clone(),
            key_name: key.name.clone(),
            scopes: key.scopes.clone(),
        })
    }
}

/// Extractor that requires the `notify` scope in addition to a valid token.
pub struct NotifyAuth(pub AuthContext);

impl axum::extract::FromRequestParts<AppState> for NotifyAuth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let ctx = AuthContext::from_request_parts(parts, state).await?;
        if !ctx.has(Scope::Notify) {
            return Err(ApiError::forbidden());
        }
        Ok(Self(ctx))
    }
}

/// Extractor that requires the `admin` scope in addition to a valid token.
pub struct AdminAuth(pub AuthContext);

impl axum::extract::FromRequestParts<AppState> for AdminAuth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let ctx = AuthContext::from_request_parts(parts, state).await?;
        if !ctx.has(ADMIN_SCOPE) {
            return Err(ApiError::forbidden());
        }
        Ok(Self(ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs() -> Vec<KeySpec> {
        vec![
            KeySpec {
                token: "notify-token".to_string(),
                app_id: "app-a".to_string(),
                name: "ci".to_string(),
                scopes: vec![Scope::Notify],
            },
            KeySpec {
                token: "admin-token".to_string(),
                app_id: "app-a".to_string(),
                name: "admin".to_string(),
                scopes: vec![Scope::Notify, Scope::Admin],
            },
        ]
    }

    #[test]
    fn resolves_tokens_to_app_and_scopes() {
        let registry = AuthRegistry::from_specs(specs()).unwrap();
        let key = registry.authenticate("admin-token").expect("known token");
        assert_eq!(key.app_id, "app-a");
        assert!(key.has(Scope::Admin));
        assert!(registry.authenticate("nope").is_none());
        assert!(registry.authenticate("").is_none());
    }

    #[test]
    fn duplicate_tokens_are_rejected() {
        let mut specs = specs();
        specs.push(KeySpec {
            token: "notify-token".to_string(),
            app_id: "app-b".to_string(),
            name: "other".to_string(),
            scopes: vec![Scope::Notify],
        });
        let err = AuthRegistry::from_specs(specs).unwrap_err();
        assert!(err.to_string().contains("ambiguous token"));
    }
}
