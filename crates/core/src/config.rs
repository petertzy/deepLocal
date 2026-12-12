use crate::auth::{
    ApiScope, AuthError, StoredApiToken, TokenStore, default_scopes_for_config, hash_api_token,
};
use serde::{Deserialize, Serialize};
use std::{fs, net::IpAddr, path::PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeepLocalConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub models: ModelsConfig,
    #[serde(default)]
    pub runtime: RuntimeConfig,
    #[serde(default)]
    pub downloads: DownloadsConfig,
    #[serde(default)]
    pub search_filters: SearchFiltersConfig,
    #[serde(default)]
    pub auth: AuthConfig,
}

impl Default for DeepLocalConfig {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            models: ModelsConfig::default(),
            runtime: RuntimeConfig::default(),
            downloads: DownloadsConfig::default(),
            search_filters: SearchFiltersConfig::default(),
            auth: AuthConfig::default(),
        }
    }
}

impl DeepLocalConfig {
    pub fn load(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let contents = fs::read_to_string(path)?;
        Ok(toml::from_str(&contents)?)
    }

    /// Whether authentication must be enforced for a server bound to `host`.
    ///
    /// Authentication is required when it is explicitly enabled, when at
    /// least one token is configured, or when binding beyond loopback
    /// without the explicit unauthenticated-remote opt-in.
    pub fn auth_required_for_host(&self, host: &str) -> bool {
        self.auth.require_auth
            || !self.auth.tokens.is_empty()
            || (!is_loopback_host(host) && !self.auth.allow_unauthenticated_remote)
    }

    /// Build the token store from configured tokens, resolving `secret_env`
    /// entries from the environment. Secret values are hashed immediately
    /// and never retained. A `secret_env` variable that is unset or empty
    /// is an error rather than a silently disabled token.
    pub fn build_token_store(&self) -> Result<TokenStore, AuthError> {
        let mut store = TokenStore::new();
        for configured in &self.auth.tokens {
            let token_hash = match (&configured.secret_hash, &configured.secret_env) {
                (Some(hash), None) => hash.clone(),
                (None, Some(var)) => {
                    let value = std::env::var(var)
                        .ok()
                        .filter(|value| !value.trim().is_empty())
                        .ok_or_else(|| AuthError::MissingEnvVar(var.clone()))?;
                    hash_api_token(value.trim())
                }
                _ => return Err(AuthError::AmbiguousSecret(configured.name.clone())),
            };
            store.add_configured(StoredApiToken {
                id: Uuid::new_v4(),
                name: configured.name.clone(),
                token_hash,
                scopes: configured.scopes.clone(),
                revoked: false,
                created_at: chrono::Utc::now(),
                last_used_at: None,
                expires_at: None,
            })?;
        }
        Ok(store)
    }
}

/// Whether `host` only accepts connections from this machine.
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_matches(|c| c == '[' || c == ']');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AuthConfig {
    /// Force authentication even on loopback with no configured tokens.
    /// With no tokens configured this rejects every protected request.
    #[serde(default)]
    pub require_auth: bool,
    /// Explicit opt-in to serving a non-loopback bind with no tokens at
    /// all. Defaults to false so network exposure requires credentials.
    #[serde(default)]
    pub allow_unauthenticated_remote: bool,
    /// Named tokens defined at startup. Revoking a config-defined token
    /// through the API lasts until the next restart, when this list is
    /// loaded again.
    #[serde(default)]
    pub tokens: Vec<ConfiguredApiToken>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfiguredApiToken {
    pub name: String,
    #[serde(default = "default_scopes_for_config")]
    pub scopes: Vec<ApiScope>,
    /// Hex SHA-256 of the token secret (see `deeplocal token create`).
    #[serde(default)]
    pub secret_hash: Option<String>,
    /// Name of an environment variable holding the token secret. The
    /// secret itself is never written to this file.
    #[serde(default)]
    pub secret_env: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub enable_cors: bool,
    /// Maximum requests per minute per client (token or remote address).
    /// `0` disables rate limiting.
    #[serde(default = "default_max_requests_per_minute")]
    pub max_requests_per_minute: usize,
    /// Maximum requests handled concurrently. `0` disables the limit.
    #[serde(default = "default_max_concurrent_requests")]
    pub max_concurrent_requests: usize,
    /// Maximum request body size in bytes. `0` keeps the framework
    /// default (2 MiB).
    #[serde(default)]
    pub max_request_body_bytes: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 14567,
            enable_cors: true,
            // Generous defaults that do not affect normal local use but
            // bound abusive LAN clients out of the box.
            max_requests_per_minute: 600,
            max_concurrent_requests: 32,
            max_request_body_bytes: 0,
        }
    }
}

fn default_max_requests_per_minute() -> usize {
    600
}

fn default_max_concurrent_requests() -> usize {
    32
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsConfig {
    pub directory: PathBuf,
    pub auto_load_last_model: bool,
}

impl Default for ModelsConfig {
    fn default() -> Self {
        Self {
            directory: PathBuf::from("./models"),
            auto_load_last_model: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeConfig {
    pub default_backend: String,
    pub idle_unload_minutes: u32,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            default_backend: "mock".to_string(),
            idle_unload_minutes: 30,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadsConfig {
    pub max_parallel: usize,
}

impl Default for DownloadsConfig {
    fn default() -> Self {
        Self { max_parallel: 2 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchFiltersConfig {
    pub blocked_keywords: Vec<String>,
}

impl Default for SearchFiltersConfig {
    fn default() -> Self {
        Self {
            blocked_keywords: [
                "nsfw",
                "uncensored",
                "abliterated",
                "abliteration",
                "dolphin",
                "erotic",
                "porn",
                "sex",
                "roleplay",
                "qwen",
                "qwq",
                "kimi",
                "moonshot",
                "deepseek",
                "deepseek-ai",
                "baichuan",
                "yi-",
                "01-ai",
                "internlm",
                "chatglm",
                "glm",
                "zhipu",
                "hunyuan",
                "tencent",
                "alibaba",
                "alipay",
                "bytedance",
                "doubao",
                "minimax",
                "stepfun",
                "baidu",
                "ernie",
                "sparkdesk",
                "iflytek",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::hash_api_token;

    #[test]
    fn loopback_detection_covers_local_and_remote_hosts() {
        for host in ["127.0.0.1", "127.0.0.2", "::1", "[::1]", "localhost"] {
            assert!(is_loopback_host(host), "{host} should be loopback");
        }
        for host in ["0.0.0.0", "::", "[::]", "192.168.1.10", "example.com"] {
            assert!(!is_loopback_host(host), "{host} should not be loopback");
        }
    }

    #[test]
    fn auth_is_required_beyond_loopback_unless_explicitly_open() {
        let config = DeepLocalConfig::default();
        assert!(!config.auth_required_for_host("127.0.0.1"));
        assert!(config.auth_required_for_host("0.0.0.0"));

        let mut open = DeepLocalConfig::default();
        open.auth.allow_unauthenticated_remote = true;
        assert!(!open.auth_required_for_host("0.0.0.0"));

        let mut configured = DeepLocalConfig::default();
        configured.auth.tokens.push(ConfiguredApiToken {
            name: "app".to_string(),
            scopes: vec![ApiScope::Inference],
            secret_hash: Some(hash_api_token("secret")),
            secret_env: None,
        });
        // A configured token requires auth even on loopback, and even with
        // the unauthenticated-remote opt-in set.
        assert!(configured.auth_required_for_host("127.0.0.1"));
        configured.auth.allow_unauthenticated_remote = true;
        assert!(configured.auth_required_for_host("0.0.0.0"));
    }

    #[test]
    fn config_token_store_authenticates_by_hash_without_keeping_secret() {
        let mut config = DeepLocalConfig::default();
        config.auth.tokens.push(ConfiguredApiToken {
            name: "app".to_string(),
            scopes: vec![ApiScope::Models],
            secret_hash: Some(hash_api_token("dl_config_secret")),
            secret_env: None,
        });
        let mut store = config.build_token_store().expect("build store");
        let client = store
            .authenticate("dl_config_secret")
            .expect("authenticates");
        assert_eq!(client.token_name, "app");
        assert!(client.allows(ApiScope::Models));
        assert!(store.authenticate("wrong").is_none());
    }

    #[test]
    fn config_token_store_rejects_ambiguous_and_missing_secrets() {
        let mut config = DeepLocalConfig::default();
        config.auth.tokens.push(ConfiguredApiToken {
            name: "both".to_string(),
            scopes: vec![ApiScope::Inference],
            secret_hash: Some(hash_api_token("x")),
            secret_env: Some("DEEPLOCAL_TEST_TOKEN_UNUSED".to_string()),
        });
        assert!(matches!(
            config.build_token_store(),
            Err(AuthError::AmbiguousSecret(_))
        ));

        let mut config = DeepLocalConfig::default();
        config.auth.tokens.push(ConfiguredApiToken {
            name: "missing-env".to_string(),
            scopes: vec![ApiScope::Inference],
            secret_hash: None,
            secret_env: Some("DEEPLOCAL_TEST_TOKEN_THAT_IS_UNSET_105".to_string()),
        });
        assert!(matches!(
            config.build_token_store(),
            Err(AuthError::MissingEnvVar(_))
        ));
    }

    #[test]
    fn example_toml_shape_parses_with_auth_and_limits() {
        let parsed: DeepLocalConfig = toml::from_str(
            r#"
            [server]
            host = "0.0.0.0"
            port = 14567
            enable_cors = true
            max_requests_per_minute = 120
            max_concurrent_requests = 4

            [[auth.tokens]]
            name = "laptop"
            scopes = ["inference"]
            secret_hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
            "#,
        )
        .expect("parse config");
        assert_eq!(parsed.server.max_requests_per_minute, 120);
        assert_eq!(parsed.server.max_concurrent_requests, 4);
        assert_eq!(parsed.auth.tokens.len(), 1);
        assert!(parsed.auth.tokens[0].secret_env.is_none());
        // SHA-256("abc") so the secret "abc" authenticates.
        let mut store = parsed.build_token_store().expect("store");
        assert!(store.authenticate("abc").is_some());
    }
}
