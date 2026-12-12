//! Scoped API tokens for the local HTTP API.
//!
//! Token secrets are never stored after creation. Only a SHA-256 hash of the
//! secret is kept in memory, in the local database, or in a config file, so a
//! leaked database or config does not reveal usable credentials. Callers get
//! the plaintext secret exactly once, when the token is created.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    collections::VecDeque,
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Permission scope required to use a group of endpoints.
///
/// `Admin` implies every other scope. `Models` and `Inference` are otherwise
/// independent: a token with only `Models` cannot call inference endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiScope {
    Inference,
    Models,
    Admin,
}

impl ApiScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            ApiScope::Inference => "inference",
            ApiScope::Models => "models",
            ApiScope::Admin => "admin",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "inference" => Some(ApiScope::Inference),
            "models" => Some(ApiScope::Models),
            "admin" => Some(ApiScope::Admin),
            _ => None,
        }
    }

    /// Whether a token holding this scope may use an endpoint that requires
    /// `required`.
    pub fn allows(&self, required: ApiScope) -> bool {
        *self == ApiScope::Admin || *self == required
    }

    pub fn all() -> [ApiScope; 3] {
        [ApiScope::Inference, ApiScope::Models, ApiScope::Admin]
    }
}

fn default_scopes() -> Vec<ApiScope> {
    vec![ApiScope::Inference]
}

/// Scopes used when a config entry does not list any: least privilege,
/// inference only.
pub fn default_scopes_for_config() -> Vec<ApiScope> {
    default_scopes()
}

/// A token as persisted in the database or loaded from configuration.
/// `token_hash` is the hex SHA-256 of the secret, never the secret itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredApiToken {
    pub id: Uuid,
    pub name: String,
    pub token_hash: String,
    #[serde(default = "default_scopes")]
    pub scopes: Vec<ApiScope>,
    #[serde(default)]
    pub revoked: bool,
    #[serde(default)]
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub last_used_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub expires_at: Option<DateTime<Utc>>,
}

impl StoredApiToken {
    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        !self.revoked && self.expires_at.is_none_or(|expires| expires > now)
    }

    pub fn allows(&self, required: ApiScope) -> bool {
        self.scopes.iter().any(|scope| scope.allows(required))
    }

    pub fn view(&self) -> ApiTokenView {
        ApiTokenView {
            id: self.id,
            name: self.name.clone(),
            scopes: self.scopes.clone(),
            revoked: self.revoked,
            created_at: self.created_at,
            last_used_at: self.last_used_at,
            expires_at: self.expires_at,
        }
    }
}

/// Public representation of a token. Contains no secret material and no hash.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiTokenView {
    pub id: Uuid,
    pub name: String,
    pub scopes: Vec<ApiScope>,
    pub revoked: bool,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
}

/// Identity established after a request presents a valid token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedClient {
    pub token_id: Uuid,
    pub token_name: String,
    pub scopes: Vec<ApiScope>,
}

impl AuthenticatedClient {
    pub fn allows(&self, required: ApiScope) -> bool {
        self.scopes.iter().any(|scope| scope.allows(required))
    }

    fn from_token(token: &StoredApiToken) -> Self {
        Self {
            token_id: token.id,
            token_name: token.name.clone(),
            scopes: token.scopes.clone(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("token name cannot be empty")]
    EmptyName,
    #[error("a token must have at least one scope")]
    EmptyScopes,
    #[error("unknown scope '{0}' (expected one of: inference, models, admin)")]
    UnknownScope(String),
    #[error("a token named '{0}' already exists")]
    DuplicateName(String),
    #[error("token hash must be 64 hex characters (SHA-256)")]
    InvalidHash,
    #[error("configure exactly one of secret_hash or secret_env for token '{0}'")]
    AmbiguousSecret(String),
    #[error("environment variable {0} is not set or is empty")]
    MissingEnvVar(String),
}

pub fn normalize_scopes(scopes: &[ApiScope]) -> Result<Vec<ApiScope>, AuthError> {
    if scopes.is_empty() {
        return Err(AuthError::EmptyScopes);
    }
    let mut normalized: Vec<ApiScope> = Vec::new();
    for scope in scopes {
        if !normalized.contains(scope) {
            normalized.push(*scope);
        }
    }
    normalized.sort();
    Ok(normalized)
}

pub fn parse_scopes(values: &[String]) -> Result<Vec<ApiScope>, AuthError> {
    let mut scopes = Vec::new();
    for value in values {
        scopes.push(ApiScope::parse(value).ok_or_else(|| AuthError::UnknownScope(value.clone()))?);
    }
    normalize_scopes(&scopes)
}

/// Hex SHA-256 of a token secret. This hash is the only token material that
/// is stored in the database or written to a config file.
pub fn hash_api_token(secret: &str) -> String {
    let digest = Sha256::digest(secret.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn is_valid_token_hash(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|character| character.is_ascii_hexdigit())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0_u8;
    for (a, b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }
    difference == 0
}

/// Generate a new token secret. Two random UUIDv4 values (244 bits of
/// entropy) rendered as hex, prefixed so tokens are recognisable in logs of
/// *other* tools without logging the secret itself here.
pub fn generate_api_token_secret() -> String {
    format!("dl_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

#[derive(Debug, Default, Clone)]
pub struct TokenStore {
    tokens: Vec<StoredApiToken>,
}

impl TokenStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    pub fn active_count(&self) -> usize {
        let now = Utc::now();
        self.tokens.iter().filter(|t| t.is_active(now)).count()
    }

    pub fn list_views(&self) -> Vec<ApiTokenView> {
        self.tokens.iter().map(StoredApiToken::view).collect()
    }

    pub fn get(&self, id: Uuid) -> Option<&StoredApiToken> {
        self.tokens.iter().find(|token| token.id == id)
    }

    /// Create a new token. Returns the stored record (hash only) and the
    /// plaintext secret, which is shown to the caller exactly once.
    pub fn create(
        &mut self,
        name: &str,
        scopes: &[ApiScope],
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<(StoredApiToken, String), AuthError> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(AuthError::EmptyName);
        }
        let scopes = normalize_scopes(scopes)?;
        if self.tokens.iter().any(|token| token.name == name) {
            return Err(AuthError::DuplicateName(name));
        }
        let secret = generate_api_token_secret();
        let token = StoredApiToken {
            id: Uuid::new_v4(),
            name,
            token_hash: hash_api_token(&secret),
            scopes,
            revoked: false,
            created_at: Utc::now(),
            last_used_at: None,
            expires_at,
        };
        self.tokens.push(token.clone());
        Ok((token, secret))
    }

    /// Add a token whose secret is already hashed (from configuration).
    pub fn add_configured(&mut self, mut token: StoredApiToken) -> Result<(), AuthError> {
        token.name = token.name.trim().to_string();
        if token.name.is_empty() {
            return Err(AuthError::EmptyName);
        }
        token.scopes = normalize_scopes(&token.scopes)?;
        token.token_hash = token.token_hash.trim().to_ascii_lowercase();
        if !is_valid_token_hash(&token.token_hash) {
            return Err(AuthError::InvalidHash);
        }
        if self.tokens.iter().any(|existing| existing.id == token.id) {
            return Ok(());
        }
        if self
            .tokens
            .iter()
            .any(|existing| existing.name == token.name)
        {
            return Err(AuthError::DuplicateName(token.name));
        }
        if token.created_at.timestamp() == 0 {
            token.created_at = Utc::now();
        }
        self.tokens.push(token);
        Ok(())
    }

    /// Add a token loaded from the local database. Existing ids win so a
    /// config-defined token is never silently replaced.
    pub fn add_stored(&mut self, token: StoredApiToken) {
        if self.tokens.iter().any(|existing| existing.id == token.id) {
            return;
        }
        self.tokens.push(token);
    }

    /// Revoke one token by id. Other tokens are unaffected.
    pub fn revoke(&mut self, id: Uuid) -> bool {
        match self.tokens.iter_mut().find(|token| token.id == id) {
            Some(token) => {
                token.revoked = true;
                true
            }
            None => false,
        }
    }

    pub fn find_by_id(&self, id: Uuid) -> Option<StoredApiToken> {
        self.get(id).cloned()
    }

    /// Authenticate a presented secret. Revoked and expired tokens never
    /// authenticate. On success the token's `last_used_at` is updated.
    pub fn authenticate(&mut self, secret: &str) -> Option<AuthenticatedClient> {
        let presented_hash = hash_api_token(secret.trim());
        let now = Utc::now();
        let mut matched: Option<usize> = None;
        // Compare against every token without early exit so response timing
        // does not reveal which position (if any) matched.
        for (index, token) in self.tokens.iter().enumerate() {
            if constant_time_eq(presented_hash.as_bytes(), token.token_hash.as_bytes())
                && token.is_active(now)
            {
                matched = Some(index);
            }
        }
        let index = matched?;
        let token = &mut self.tokens[index];
        token.last_used_at = Some(now);
        Some(AuthenticatedClient::from_token(token))
    }
}

/// A failed authentication attempt, recorded for the security status view.
/// Never contains token secrets or hashes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthFailure {
    pub at: DateTime<Utc>,
    /// machine-readable reason: missing_token, invalid_token,
    /// insufficient_scope, or rate_limited
    pub reason: String,
    /// name of the token involved, when it was identified
    pub token_name: Option<String>,
    /// remote address of the request, when known
    pub remote: Option<String>,
}

/// Sliding-window request limiter keyed by token id or remote address.
/// A limit of zero requests per window disables limiting.
#[derive(Debug, Clone)]
pub struct RateLimiter {
    max_requests: usize,
    window: Duration,
    hits: HashMap<String, VecDeque<Instant>>,
}

impl RateLimiter {
    pub fn new(max_requests: usize, window: Duration) -> Self {
        Self {
            max_requests,
            window,
            hits: HashMap::new(),
        }
    }

    pub fn max_requests(&self) -> usize {
        self.max_requests
    }

    pub fn is_enabled(&self) -> bool {
        self.max_requests > 0
    }

    /// Record a request for `key`. Returns `Some(retry_after)` when the
    /// request exceeds the limit, otherwise `None`.
    pub fn allow(&mut self, key: &str, now: Instant) -> Option<Duration> {
        if !self.is_enabled() {
            return None;
        }
        let window = self.window;
        let entries = self.hits.entry(key.to_string()).or_default();
        while entries
            .front()
            .is_some_and(|instant| now.duration_since(*instant) >= window)
        {
            entries.pop_front();
        }
        if entries.len() >= self.max_requests {
            let oldest = entries.front().copied().unwrap_or(now);
            let retry_after = window
                .checked_sub(now.duration_since(oldest))
                .unwrap_or(Duration::from_secs(1))
                .max(Duration::from_secs(1));
            return Some(retry_after);
        }
        entries.push_back(now);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn hash_matches_known_sha256_vector() {
        // SHA-256("abc") from FIPS 180-4 examples... actually the NIST vector.
        assert_eq!(
            hash_api_token("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn generated_secrets_are_prefixed_unique_and_long() {
        let first = generate_api_token_secret();
        let second = generate_api_token_secret();
        assert_ne!(first, second);
        assert!(first.starts_with("dl_"));
        assert_eq!(first.len(), 67);
    }

    #[test]
    fn multiple_tokens_authenticate_independently() {
        let mut store = TokenStore::new();
        let (_, secret_a) = store
            .create("laptop", &[ApiScope::Inference], None)
            .expect("a");
        let (_, secret_b) = store
            .create("server", &[ApiScope::Models, ApiScope::Inference], None)
            .expect("b");
        let client_a = store.authenticate(&secret_a).expect("a authenticates");
        assert_eq!(client_a.token_name, "laptop");
        assert!(client_a.allows(ApiScope::Inference));
        assert!(!client_a.allows(ApiScope::Admin));
        let client_b = store.authenticate(&secret_b).expect("b authenticates");
        assert!(client_b.allows(ApiScope::Models));
        assert!(store.authenticate("dl_wrong").is_none());
        assert!(store.authenticate("").is_none());
    }

    #[test]
    fn revoking_one_token_does_not_affect_others() {
        let mut store = TokenStore::new();
        let (token_a, secret_a) = store
            .create("a", &[ApiScope::Admin], None)
            .expect("create a");
        let (_, secret_b) = store
            .create("b", &[ApiScope::Inference], None)
            .expect("create b");
        assert!(store.revoke(token_a.id));
        assert!(!store.revoke(Uuid::new_v4()));
        assert!(store.authenticate(&secret_a).is_none());
        assert!(store.authenticate(&secret_b).is_some());
    }

    #[test]
    fn admin_scope_implies_all_scopes_but_not_vice_versa() {
        let mut store = TokenStore::new();
        let (_, admin_secret) = store
            .create("root", &[ApiScope::Admin], None)
            .expect("admin");
        let (_, inference_secret) = store
            .create("app", &[ApiScope::Inference], None)
            .expect("inference");
        let admin = store.authenticate(&admin_secret).expect("admin auth");
        assert!(admin.allows(ApiScope::Inference));
        assert!(admin.allows(ApiScope::Models));
        assert!(admin.allows(ApiScope::Admin));
        let inference = store
            .authenticate(&inference_secret)
            .expect("inference auth");
        assert!(!inference.allows(ApiScope::Models));
        assert!(!inference.allows(ApiScope::Admin));
    }

    #[test]
    fn expired_tokens_do_not_authenticate() {
        let mut store = TokenStore::new();
        let past = Utc
            .with_ymd_and_hms(2020, 1, 1, 0, 0, 0)
            .single()
            .expect("past");
        let (_, secret) = store
            .create("old", &[ApiScope::Inference], Some(past))
            .expect("create");
        assert!(store.authenticate(&secret).is_none());
    }

    #[test]
    fn create_rejects_duplicate_names_empty_names_and_empty_scopes() {
        let mut store = TokenStore::new();
        store
            .create("dup", &[ApiScope::Inference], None)
            .expect("first");
        assert!(matches!(
            store.create("dup", &[ApiScope::Inference], None),
            Err(AuthError::DuplicateName(_))
        ));
        assert!(matches!(
            store.create(" ", &[ApiScope::Inference], None),
            Err(AuthError::EmptyName)
        ));
        assert!(matches!(
            store.create("x", &[], None),
            Err(AuthError::EmptyScopes)
        ));
        assert!(matches!(
            parse_scopes(&["bogus".to_string()]),
            Err(AuthError::UnknownScope(_))
        ));
        assert_eq!(
            parse_scopes(&[" MODELS ".to_string(), "models".to_string()]).expect("parse"),
            vec![ApiScope::Models]
        );
    }

    #[test]
    fn stored_record_and_view_never_contain_the_secret() {
        let mut store = TokenStore::new();
        let (token, secret) = store
            .create("safe", &[ApiScope::Inference], None)
            .expect("create");
        assert_ne!(token.token_hash, secret);
        assert!(
            !serde_json::to_string(&token.view())
                .expect("view json")
                .contains(&token.token_hash)
        );
        assert!(store.authenticate(&secret).is_some());
        let view = store.list_views()[0].clone();
        assert_eq!(view.last_used_at.is_some(), true);
        assert_eq!(view.name, "safe");
    }

    #[test]
    fn rate_limiter_allows_up_to_limit_then_asks_for_retry() {
        let mut limiter = RateLimiter::new(2, Duration::from_secs(60));
        let start = Instant::now();
        assert!(limiter.allow("key", start).is_none());
        assert!(limiter.allow("key", start).is_none());
        let retry = limiter.allow("key", start).expect("limited");
        assert!(retry <= Duration::from_secs(60));
        assert!(retry >= Duration::from_secs(1));
        // A different key is unaffected.
        assert!(limiter.allow("other", start).is_none());
        // After the window passes, requests are allowed again.
        let later = start + Duration::from_secs(61);
        assert!(limiter.allow("key", later).is_none());
    }

    #[test]
    fn zero_rate_limit_disables_limiting() {
        let mut limiter = RateLimiter::new(0, Duration::from_secs(60));
        let now = Instant::now();
        for _ in 0..100 {
            assert!(limiter.allow("key", now).is_none());
        }
        assert!(!limiter.is_enabled());
    }
}
