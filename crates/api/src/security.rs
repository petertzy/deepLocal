//! Authentication, authorization, and request limits for the local API.
//!
//! When authentication is disabled (the default for loopback-only servers
//! with no configured tokens), every request behaves exactly as before.
//! When it is enabled, protected routes require a named API token in the
//! `Authorization: Bearer ...` header (or `x-api-key`), and each route group
//! requires a scope:
//!
//! - `inference`: `/v1/*` OpenAI-compatible endpoints
//! - `models`: `/runtime/*` model and workspace management endpoints
//! - `admin`: token management, security status, and filesystem/global
//!   policy endpoints under `/runtime/security/*` and related paths
//!
//! `/health` is always public. Token secrets are never logged or returned
//! after creation; only their SHA-256 hashes are stored.

use axum::{
    Json, Router,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use deeplocal_core::{
    ApiScope, ApiTokenView, AuthError, AuthFailure, DeepLocalConfig, RateLimiter, StoredApiToken,
    TokenStore, is_loopback_host, parse_scopes,
};
use serde::Deserialize;
use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, RwLock, Semaphore};
use uuid::Uuid;

const MAX_RECORDED_FAILURES: usize = 50;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

/// Resolved security settings for one server instance.
#[derive(Debug, Clone)]
pub struct SecurityConfig {
    pub auth_required: bool,
    pub tokens: TokenStore,
    pub max_requests_per_minute: usize,
    pub max_concurrent_requests: usize,
    pub max_request_body_bytes: usize,
}

impl Default for SecurityConfig {
    /// Authentication disabled and limits disabled. This preserves the
    /// historical loopback experience for embedders (tests, desktop app)
    /// that call the plain `router_*` helpers.
    fn default() -> Self {
        Self {
            auth_required: false,
            tokens: TokenStore::new(),
            max_requests_per_minute: 0,
            max_concurrent_requests: 0,
            max_request_body_bytes: 0,
        }
    }
}

impl SecurityConfig {
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Resolve security settings for a server that will bind to `host`.
    ///
    /// Refuses non-loopback binds that have no tokens and have not opted
    /// into unauthenticated remote access, so LAN exposure cannot happen
    /// by accident through a bare `--host 0.0.0.0`.
    pub fn for_host(config: &DeepLocalConfig, host: &str) -> anyhow::Result<Self> {
        if !is_loopback_host(host)
            && config.auth.tokens.is_empty()
            && !config.auth.allow_unauthenticated_remote
        {
            anyhow::bail!(
                "refusing to bind deepLocal to non-loopback host '{host}' without API tokens: \
                 configure at least one token under [auth] in the config file (see \
                 `deeplocal token create`), or set auth.allow_unauthenticated_remote = true \
                 to explicitly accept unauthenticated network exposure"
            );
        }
        Ok(Self {
            auth_required: config.auth_required_for_host(host),
            tokens: config.build_token_store()?,
            max_requests_per_minute: config.server.max_requests_per_minute,
            max_concurrent_requests: config.server.max_concurrent_requests,
            max_request_body_bytes: config.server.max_request_body_bytes,
        })
    }

    /// Human-readable warnings for network-exposed configurations.
    pub fn warnings(&self, host: &str) -> Vec<String> {
        if is_loopback_host(host) {
            return Vec::new();
        }
        if self.auth_required {
            vec![format!(
                "WARNING: deepLocal is binding to {host} (beyond loopback). API tokens are \
                 required; requests without a valid token are rejected. Traffic is plain \
                 HTTP without TLS, so anyone who can observe the network path can read \
                 prompts and tokens. Use only on trusted networks or behind a TLS proxy."
            )]
        } else {
            vec![format!(
                "WARNING: deepLocal is binding to {host} (beyond loopback) WITHOUT \
                 authentication because auth.allow_unauthenticated_remote = true. Any device \
                 that can reach this machine can use loaded models and manage local models. \
                 This is unsafe on untrusted networks."
            )]
        }
    }
}

/// Shared authentication state, cloned into the middleware layers.
#[derive(Debug)]
pub struct AuthService {
    auth_required: bool,
    store: RwLock<TokenStore>,
    limiter: Mutex<RateLimiter>,
    semaphore: Option<Arc<Semaphore>>,
    max_requests_per_minute: usize,
    max_concurrent_requests: usize,
    max_request_body_bytes: usize,
    failures: RwLock<VecDeque<AuthFailure>>,
    active_connections: AtomicUsize,
}

impl AuthService {
    pub fn new(config: SecurityConfig, persisted: Vec<StoredApiToken>) -> Arc<Self> {
        let mut store = config.tokens;
        for token in persisted {
            store.add_stored(token);
        }
        Arc::new(Self {
            auth_required: config.auth_required,
            store: RwLock::new(store),
            limiter: Mutex::new(RateLimiter::new(
                config.max_requests_per_minute,
                RATE_LIMIT_WINDOW,
            )),
            semaphore: (config.max_concurrent_requests > 0)
                .then(|| Arc::new(Semaphore::new(config.max_concurrent_requests))),
            max_requests_per_minute: config.max_requests_per_minute,
            max_concurrent_requests: config.max_concurrent_requests,
            max_request_body_bytes: config.max_request_body_bytes,
            failures: RwLock::new(VecDeque::new()),
            active_connections: AtomicUsize::new(0),
        })
    }

    pub fn auth_required(&self) -> bool {
        self.auth_required
    }

    pub fn active_connections(&self) -> usize {
        self.active_connections.load(Ordering::SeqCst)
    }

    pub async fn token_views(&self) -> Vec<ApiTokenView> {
        self.store.read().await.list_views()
    }

    pub async fn token_count(&self) -> usize {
        self.store.read().await.len()
    }

    pub async fn active_token_count(&self) -> usize {
        self.store.read().await.active_count()
    }

    pub async fn recent_failures(&self) -> Vec<AuthFailure> {
        self.failures.read().await.iter().cloned().collect()
    }

    pub fn limits_json(&self) -> serde_json::Value {
        serde_json::json!({
            "max_requests_per_minute": self.max_requests_per_minute,
            "max_concurrent_requests": self.max_concurrent_requests,
            "max_request_body_bytes": self.max_request_body_bytes,
        })
    }

    /// Create a token at runtime. The plaintext secret is returned to the
    /// caller exactly once; only its hash is kept (here and in storage).
    pub async fn create_token(
        &self,
        name: &str,
        scopes: &[ApiScope],
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<(StoredApiToken, String), AuthError> {
        self.store.write().await.create(name, scopes, expires_at)
    }

    /// Revoke a token by id and return its updated record so the caller
    /// can persist the revocation.
    pub async fn revoke_token(&self, id: Uuid) -> Option<StoredApiToken> {
        let mut store = self.store.write().await;
        if store.revoke(id) {
            store.find_by_id(id)
        } else {
            None
        }
    }

    async fn record_failure(&self, reason: &str, token_name: Option<String>, remote: &str) {
        let mut failures = self.failures.write().await;
        if failures.len() >= MAX_RECORDED_FAILURES {
            failures.pop_front();
        }
        failures.push_back(AuthFailure {
            at: Utc::now(),
            reason: reason.to_string(),
            token_name,
            remote: Some(remote.to_string()),
        });
    }
}

/// Consistent JSON error envelope for authentication, authorization, and
/// security-management failures:
///
/// ```json
/// {"error": {"message": "...", "type": "...", "code": "..."}}
/// ```
pub fn error_response(status: StatusCode, message: &str, error_type: &str, code: &str) -> Response {
    let mut response = Json(serde_json::json!({
        "error": {
            "message": message,
            "type": error_type,
            "code": code,
        }
    }))
    .into_response();
    *response.status_mut() = status;
    response
}

fn unauthorized_response() -> Response {
    let mut response = error_response(
        StatusCode::UNAUTHORIZED,
        "Invalid or missing API token.",
        "authentication_error",
        "unauthorized",
    );
    response.headers_mut().insert(
        axum::http::header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Bearer"),
    );
    response
}

/// The scope a route requires, or `None` for public routes.
pub fn required_scope(method: &Method, path: &str) -> Option<ApiScope> {
    if path == "/health" {
        return None;
    }
    if path.starts_with("/v1/") || path == "/v1" {
        return Some(ApiScope::Inference);
    }
    if path.starts_with("/runtime/security") {
        return Some(ApiScope::Admin);
    }
    // Filesystem and global-policy endpoints stay admin-only even though
    // they live outside /runtime/security.
    if matches!(
        path,
        "/runtime/models/directory" | "/runtime/models/open-directory" | "/runtime/models/reveal"
    ) {
        return Some(ApiScope::Admin);
    }
    if *method == Method::POST
        && (path == "/runtime/search-filters/blocked-keywords"
            || path == "/runtime/downloads/clear-history")
    {
        return Some(ApiScope::Admin);
    }
    Some(ApiScope::Models)
}

fn extract_token_secret(headers: &HeaderMap) -> Option<String> {
    if let Some(value) = headers.get(axum::http::header::AUTHORIZATION) {
        if let Ok(value) = value.to_str() {
            let value = value.trim();
            if let Some(secret) = value
                .strip_prefix("Bearer ")
                .or_else(|| value.strip_prefix("bearer "))
            {
                let secret = secret.trim();
                if !secret.is_empty() {
                    return Some(secret.to_string());
                }
            }
        }
    }
    headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn remote_key(request: &Request) -> String {
    match request.extensions().get::<ConnectInfo<SocketAddr>>() {
        Some(ConnectInfo(addr)) => addr.to_string(),
        None => "unknown".to_string(),
    }
}

/// Authentication/authorization middleware. Runs after the rate-limit
/// layer and before the handlers.
pub async fn auth_middleware(
    State(service): State<Arc<AuthService>>,
    mut request: Request,
    next: Next,
) -> Response {
    if !service.auth_required {
        return next.run(request).await;
    }
    let Some(required) = required_scope(request.method(), request.uri().path()) else {
        return next.run(request).await;
    };
    let remote = remote_key(&request);
    let Some(secret) = extract_token_secret(request.headers()) else {
        service.record_failure("missing_token", None, &remote).await;
        return unauthorized_response();
    };
    let client = {
        let mut store = service.store.write().await;
        store.authenticate(&secret)
    };
    let Some(client) = client else {
        service.record_failure("invalid_token", None, &remote).await;
        return unauthorized_response();
    };
    if !client.allows(required) {
        service
            .record_failure("insufficient_scope", Some(client.token_name), &remote)
            .await;
        return error_response(
            StatusCode::FORBIDDEN,
            "This API token does not have the scope required for this endpoint.",
            "permission_error",
            "insufficient_scope",
        );
    }
    request.extensions_mut().insert(client);
    next.run(request).await
}

/// Rate-limit, concurrency-limit, and active-connection accounting.
/// Runs outside the auth layer so abusive unauthenticated traffic is
/// bounded too. Health checks are exempt from the rate limit.
pub async fn limit_middleware(
    State(service): State<Arc<AuthService>>,
    request: Request,
    next: Next,
) -> Response {
    service.active_connections.fetch_add(1, Ordering::SeqCst);
    let response = async {
        let _permit = match &service.semaphore {
            Some(semaphore) => match semaphore.clone().try_acquire_owned() {
                Ok(permit) => Some(permit),
                Err(_) => {
                    let remote = remote_key(&request);
                    service.record_failure("rate_limited", None, &remote).await;
                    return rate_limited_response(1);
                }
            },
            None => None,
        };
        if request.uri().path() != "/health" {
            let key = remote_key(&request);
            let retry_after = {
                let mut limiter = service.limiter.lock().await;
                limiter.allow(&key, Instant::now())
            };
            if let Some(retry_after) = retry_after {
                service.record_failure("rate_limited", None, &key).await;
                return rate_limited_response(retry_after.as_secs().max(1));
            }
        }
        next.run(request).await
    }
    .await;
    service.active_connections.fetch_sub(1, Ordering::SeqCst);
    response
}

fn rate_limited_response(retry_after_secs: u64) -> Response {
    let mut response = error_response(
        StatusCode::TOO_MANY_REQUESTS,
        "Too many requests. Slow down and retry later.",
        "rate_limit_error",
        "rate_limited",
    );
    if let Ok(value) = HeaderValue::from_str(&retry_after_secs.to_string()) {
        response.headers_mut().insert("retry-after", value);
    }
    response
}

/// Wrap the protected portion of the API with the security layers.
/// `router` must already carry `Arc<ApiState>` state.
pub(crate) fn apply_security_layers(router: Router, auth: Arc<AuthService>) -> Router {
    router
        .layer(axum::middleware::from_fn_with_state(
            auth.clone(),
            auth_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(auth, limit_middleware))
}

pub(crate) async fn security_status(
    State(state): State<Arc<crate::ApiState>>,
) -> Json<serde_json::Value> {
    let auth = &state.auth;
    Json(serde_json::json!({
        "auth_required": auth.auth_required(),
        "active_connections": auth.active_connections(),
        "token_count": auth.token_count().await,
        "active_token_count": auth.active_token_count().await,
        "tokens": auth.token_views().await,
        "recent_auth_failures": auth.recent_failures().await,
        "limits": auth.limits_json(),
    }))
}

pub(crate) async fn list_security_tokens(
    State(state): State<Arc<crate::ApiState>>,
) -> Json<Vec<ApiTokenView>> {
    Json(state.auth.token_views().await)
}

#[derive(Debug, Deserialize)]
pub(crate) struct CreateTokenRequest {
    name: String,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    expires_at: Option<DateTime<Utc>>,
}

pub(crate) async fn create_security_token(
    State(state): State<Arc<crate::ApiState>>,
    Json(body): Json<CreateTokenRequest>,
) -> Response {
    let scopes = match parse_scopes(&body.scopes) {
        Ok(scopes) => scopes,
        Err(error) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &error.to_string(),
                "invalid_request_error",
                "invalid_request",
            );
        }
    };
    let (token, secret) = match state
        .auth
        .create_token(&body.name, &scopes, body.expires_at)
        .await
    {
        Ok(created) => created,
        Err(AuthError::DuplicateName(name)) => {
            return error_response(
                StatusCode::CONFLICT,
                &format!("A token named '{name}' already exists."),
                "invalid_request_error",
                "duplicate_token_name",
            );
        }
        Err(error) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &error.to_string(),
                "invalid_request_error",
                "invalid_request",
            );
        }
    };
    // Persist only the hash-bearing record. If persistence fails the token
    // still works until restart, but surface the degraded state clearly.
    let persist_error = {
        let storage = state.storage.lock().await;
        storage.upsert_api_token(&token).err()
    };
    let mut payload = serde_json::json!({
        "token": token.view(),
        "secret": secret,
        "token_type": "Bearer",
    });
    if let Some(error) = persist_error {
        payload["warning"] = serde_json::json!(format!(
            "Token created in memory but could not be persisted: {error}"
        ));
    }
    (StatusCode::CREATED, Json(payload)).into_response()
}

#[derive(Debug, Deserialize)]
pub(crate) struct RevokeTokenRequest {
    id: Uuid,
}

pub(crate) async fn revoke_security_token(
    State(state): State<Arc<crate::ApiState>>,
    Json(body): Json<RevokeTokenRequest>,
) -> Response {
    let Some(token) = state.auth.revoke_token(body.id).await else {
        return error_response(
            StatusCode::NOT_FOUND,
            "API token not found.",
            "not_found_error",
            "not_found",
        );
    };
    let persist_error = {
        let storage = state.storage.lock().await;
        storage.upsert_api_token(&token).err()
    };
    let mut payload = serde_json::json!({
        "status": "revoked",
        "id": token.id,
        "name": token.name,
    });
    if let Some(error) = persist_error {
        payload["warning"] = serde_json::json!(format!(
            "Token revoked in memory but the revocation could not be persisted: {error}"
        ));
    }
    Json(payload).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_scopes_match_the_endpoint_groups() {
        assert_eq!(required_scope(&Method::GET, "/health"), None);
        assert_eq!(
            required_scope(&Method::GET, "/v1/models"),
            Some(ApiScope::Inference)
        );
        assert_eq!(
            required_scope(&Method::POST, "/v1/chat/completions"),
            Some(ApiScope::Inference)
        );
        assert_eq!(
            required_scope(&Method::GET, "/runtime/models"),
            Some(ApiScope::Models)
        );
        assert_eq!(
            required_scope(&Method::POST, "/runtime/models/load"),
            Some(ApiScope::Models)
        );
        assert_eq!(
            required_scope(&Method::GET, "/runtime/search-filters"),
            Some(ApiScope::Models)
        );
        assert_eq!(
            required_scope(&Method::POST, "/runtime/search-filters/blocked-keywords"),
            Some(ApiScope::Admin)
        );
        assert_eq!(
            required_scope(&Method::GET, "/runtime/models/directory"),
            Some(ApiScope::Admin)
        );
        assert_eq!(
            required_scope(&Method::POST, "/runtime/downloads/clear-history"),
            Some(ApiScope::Admin)
        );
        assert_eq!(
            required_scope(&Method::GET, "/runtime/security/status"),
            Some(ApiScope::Admin)
        );
        assert_eq!(
            required_scope(&Method::POST, "/runtime/security/tokens/revoke"),
            Some(ApiScope::Admin)
        );
    }

    #[test]
    fn bearer_and_api_key_headers_are_extracted_without_logging() {
        let mut headers = HeaderMap::new();
        assert!(extract_token_secret(&headers).is_none());
        headers.insert(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer dl_example"),
        );
        assert_eq!(
            extract_token_secret(&headers).as_deref(),
            Some("dl_example")
        );

        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static("dl_other"));
        assert_eq!(extract_token_secret(&headers).as_deref(), Some("dl_other"));
    }

    #[test]
    fn for_host_refuses_open_remote_binds_and_allows_explicit_opt_in() {
        let config = DeepLocalConfig::default();
        let error = SecurityConfig::for_host(&config, "0.0.0.0").expect_err("refused");
        assert!(error.to_string().contains("refusing to bind"), "{error}");
        assert!(SecurityConfig::for_host(&config, "127.0.0.1").is_ok());

        let mut open = DeepLocalConfig::default();
        open.auth.allow_unauthenticated_remote = true;
        let resolved = SecurityConfig::for_host(&open, "0.0.0.0").expect("opt-in resolves");
        assert!(!resolved.auth_required);
        assert!(
            resolved.warnings("0.0.0.0")[0].contains("WITHOUT"),
            "{:?}",
            resolved.warnings("0.0.0.0")
        );
        assert!(resolved.warnings("127.0.0.1").is_empty());
    }

    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use deeplocal_core::{ModelDescriptor, SearchFiltersConfig, hash_api_token};
    use deeplocal_runtime::RuntimeManager;
    use deeplocal_storage::Storage;
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    use uuid::Uuid;

    const INFERENCE_SECRET: &str = "dl_inference_test_secret";
    const MODELS_SECRET: &str = "dl_models_test_secret";
    const ADMIN_SECRET: &str = "dl_admin_test_secret";

    fn secured_app(max_requests_per_minute: usize) -> axum::Router {
        let mut store = TokenStore::new();
        for (name, secret, scopes) in [
            ("inference-app", INFERENCE_SECRET, vec![ApiScope::Inference]),
            ("models-app", MODELS_SECRET, vec![ApiScope::Models]),
            ("admin-app", ADMIN_SECRET, vec![ApiScope::Admin]),
        ] {
            store
                .add_configured(StoredApiToken {
                    id: Uuid::new_v4(),
                    name: name.to_string(),
                    token_hash: hash_api_token(secret),
                    scopes,
                    revoked: false,
                    created_at: Utc::now(),
                    last_used_at: None,
                    expires_at: None,
                })
                .expect("add configured token");
        }
        crate::router_with_storage_and_security(
            RuntimeManager::default(),
            false,
            SearchFiltersConfig::default(),
            std::env::temp_dir().join(format!("deeplocal-security-{}", Uuid::new_v4())),
            Storage::open_memory().expect("open storage"),
            SecurityConfig {
                auth_required: true,
                tokens: store,
                max_requests_per_minute,
                max_concurrent_requests: 0,
                max_request_body_bytes: 0,
            },
        )
    }

    fn authed(
        method: &str,
        uri: &str,
        secret: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(secret) = secret {
            builder = builder.header("authorization", format!("Bearer {secret}"));
        }
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        builder
            .body(
                body.map(|value| Body::from(value.to_string()))
                    .unwrap_or_default(),
            )
            .expect("build request")
    }

    async fn body_json(response: axum::response::Response) -> serde_json::Value {
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("collect body")
            .to_bytes();
        serde_json::from_slice(&bytes).expect("json body")
    }

    #[tokio::test]
    async fn health_is_public_and_anonymous_localhost_stays_open_by_default() {
        let app = secured_app(0);
        let response = app
            .clone()
            .oneshot(authed("GET", "/health", None, None))
            .await
            .expect("health");
        assert_eq!(response.status(), StatusCode::OK);

        let app = crate::router_with_storage(
            RuntimeManager::default(),
            false,
            SearchFiltersConfig::default(),
            std::env::temp_dir().join(format!("deeplocal-open-{}", Uuid::new_v4())),
            Storage::open_memory().expect("open storage"),
        );
        let response = app
            .clone()
            .oneshot(authed("GET", "/v1/models", None, None))
            .await
            .expect("open models");
        assert_eq!(response.status(), StatusCode::OK);
        let response = app
            .oneshot(authed("GET", "/runtime/security/status", None, None))
            .await
            .expect("open status");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["auth_required"], false);
    }

    #[tokio::test]
    async fn scoped_tokens_gate_inference_models_and_admin_endpoints() {
        let app = secured_app(0);

        // Missing and invalid tokens get the same consistent 401 envelope.
        for secret in [None, Some("dl_not_a_real_token")] {
            let response = app
                .clone()
                .oneshot(authed("GET", "/v1/models", secret, None))
                .await
                .expect("unauthorized request");
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert!(response.headers().contains_key("www-authenticate"));
            let body = body_json(response).await;
            assert_eq!(body["error"]["code"], "unauthorized");
            assert_eq!(body["error"]["type"], "authentication_error");
            assert_eq!(body["error"]["message"], "Invalid or missing API token.");
        }

        // Inference token: inference works, management and admin do not.
        let response = app
            .clone()
            .oneshot(authed("GET", "/v1/models", Some(INFERENCE_SECRET), None))
            .await
            .expect("inference models");
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                "/runtime/models",
                Some(INFERENCE_SECRET),
                Some(
                    serde_json::to_value(ModelDescriptor::local_gguf(
                        "inference-registered",
                        "inference.gguf",
                    ))
                    .expect("model json"),
                ),
            ))
            .await
            .expect("inference registering model");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "insufficient_scope");
        assert_eq!(body["error"]["type"], "permission_error");

        let response = app
            .clone()
            .oneshot(authed(
                "GET",
                "/runtime/security/tokens",
                Some(INFERENCE_SECRET),
                None,
            ))
            .await
            .expect("inference listing tokens");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        // Models token: management works, inference does not.
        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                "/runtime/models",
                Some(MODELS_SECRET),
                Some(
                    serde_json::to_value(ModelDescriptor::local_gguf(
                        "models-registered",
                        "models.gguf",
                    ))
                    .expect("model json"),
                ),
            ))
            .await
            .expect("models registering model");
        assert_eq!(response.status(), StatusCode::CREATED);

        let response = app
            .clone()
            .oneshot(authed("GET", "/v1/models", Some(MODELS_SECRET), None))
            .await
            .expect("models calling inference");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        // Admin can reach every group.
        for uri in ["/v1/models", "/runtime/security/tokens"] {
            let response = app
                .clone()
                .oneshot(authed("GET", uri, Some(ADMIN_SECRET), None))
                .await
                .expect("admin request");
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
        }
    }

    #[tokio::test]
    async fn admin_can_create_and_revoke_tokens_without_leaking_secrets() {
        let app = secured_app(0);

        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                "/runtime/security/tokens",
                Some(ADMIN_SECRET),
                Some(serde_json::json!({
                    "name": "runtime-client",
                    "scopes": ["inference"],
                })),
            ))
            .await
            .expect("create token");
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = body_json(response).await;
        let secret = created["secret"]
            .as_str()
            .expect("secret shown once")
            .to_string();
        assert!(secret.starts_with("dl_"));
        let token_id = created["token"]["id"]
            .as_str()
            .expect("token id")
            .to_string();
        assert!(!created.to_string().contains(&hash_api_token(&secret)));

        // Duplicate names conflict.
        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                "/runtime/security/tokens",
                Some(ADMIN_SECRET),
                Some(serde_json::json!({
                    "name": "runtime-client",
                    "scopes": ["inference"],
                })),
            ))
            .await
            .expect("duplicate token");
        assert_eq!(response.status(), StatusCode::CONFLICT);

        // The new token authenticates.
        let response = app
            .clone()
            .oneshot(authed("GET", "/v1/models", Some(&secret), None))
            .await
            .expect("new token request");
        assert_eq!(response.status(), StatusCode::OK);

        // Status shows clients and failures but never secrets or hashes.
        let response = app
            .clone()
            .oneshot(authed("GET", "/v1/models", Some("dl_wrong"), None))
            .await
            .expect("bad token request");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = app
            .clone()
            .oneshot(authed(
                "GET",
                "/runtime/security/status",
                Some(ADMIN_SECRET),
                None,
            ))
            .await
            .expect("security status");
        assert_eq!(response.status(), StatusCode::OK);
        let status_body = body_json(response).await;
        let status_text = status_body.to_string();
        assert!(
            !status_text.contains(&secret),
            "secret leaked: {status_text}"
        );
        assert!(!status_text.contains(&hash_api_token(&secret)));
        assert!(!status_text.contains(INFERENCE_SECRET));
        assert_eq!(status_body["auth_required"], true);
        assert!(status_body["active_connections"].as_u64().expect("count") >= 1);
        let failures = status_body["recent_auth_failures"]
            .as_array()
            .expect("failures array");
        assert!(
            failures
                .iter()
                .any(|failure| failure["reason"] == "invalid_token"),
            "{failures:?}"
        );
        let names: Vec<&str> = status_body["tokens"]
            .as_array()
            .expect("tokens array")
            .iter()
            .filter_map(|token| token["name"].as_str())
            .collect();
        assert!(names.contains(&"runtime-client"), "{names:?}");

        // Revoking affects only that token.
        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                "/runtime/security/tokens/revoke",
                Some(ADMIN_SECRET),
                Some(serde_json::json!({ "id": token_id })),
            ))
            .await
            .expect("revoke token");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["status"], "revoked");

        let response = app
            .clone()
            .oneshot(authed("GET", "/v1/models", Some(&secret), None))
            .await
            .expect("revoked token request");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        for still_valid in [INFERENCE_SECRET, ADMIN_SECRET] {
            let response = app
                .clone()
                .oneshot(authed("GET", "/v1/models", Some(still_valid), None))
                .await
                .expect("unrelated token request");
            assert_eq!(response.status(), StatusCode::OK);
        }

        // Unknown ids get the consistent 404 envelope.
        let response = app
            .oneshot(authed(
                "POST",
                "/runtime/security/tokens/revoke",
                Some(ADMIN_SECRET),
                Some(serde_json::json!({ "id": Uuid::new_v4() })),
            ))
            .await
            .expect("revoke unknown token");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(response).await["error"]["code"], "not_found");
    }

    #[tokio::test]
    async fn rate_limit_returns_consistent_429_after_the_budget() {
        let app = secured_app(2);
        for _ in 0..2 {
            let response = app
                .clone()
                .oneshot(authed("GET", "/v1/models", Some(INFERENCE_SECRET), None))
                .await
                .expect("within budget");
            assert_eq!(response.status(), StatusCode::OK);
        }
        let response = app
            .clone()
            .oneshot(authed("GET", "/v1/models", Some(INFERENCE_SECRET), None))
            .await
            .expect("over budget");
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(response.headers().contains_key("retry-after"));
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "rate_limited");
        assert_eq!(body["error"]["type"], "rate_limit_error");

        // Health checks stay available even when the budget is exhausted.
        let response = app
            .oneshot(authed("GET", "/health", None, None))
            .await
            .expect("health after limit");
        assert_eq!(response.status(), StatusCode::OK);
    }
}
