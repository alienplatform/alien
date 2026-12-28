use crate::gcp::gcp_request_utils::{auth_send_json, auth_send_no_response, GcpAuthConfig};
use crate::gcp::GcpClientConfig;
use crate::gcp::GcpClientConfigExt;
use alien_client_core::interceptor::InterceptorChain;
use alien_client_core::{ErrorData, Result};
use alien_error::AlienError;
use reqwest::{Client, Method};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::time::{Duration, Instant};
use url::Url;

/// How long a cached bearer token is considered valid before re-fetching.
const TOKEN_CACHE_TTL: Duration = Duration::from_secs(45 * 60);

struct CachedToken {
    token: String,
    expires_at: Instant,
}

pub trait GcpServiceConfig: Send + Sync + std::fmt::Debug {
    fn base_url(&self) -> &'static str;
    fn default_audience(&self) -> &'static str;
    fn service_name(&self) -> &'static str;
    fn service_key(&self) -> &'static str;
}

/// Gives a client that keeps its `GcpClientBase` in a `base` field a `with_interceptors`, the
/// one way a deployment's chain reaches it.
macro_rules! impl_with_interceptors {
    ($client:ty) => {
        impl $client {
            /// The same client, with the deployment's interceptors.
            pub fn with_interceptors(
                mut self,
                interceptors: alien_client_core::interceptor::InterceptorChain,
            ) -> Self {
                self.base = self.base.with_interceptors(interceptors);
                self
            }
        }
    };
}
pub(crate) use impl_with_interceptors;

/// Lightweight client that relies on the cloud-agnostic helpers defined in
/// `gcp_request_utils.rs` and `request_utils.rs`.
pub struct GcpClientBase {
    http: Client,
    cfg: GcpClientConfig,
    svc_cfg: Box<dyn GcpServiceConfig>,
    token_cache: tokio::sync::Mutex<Option<CachedToken>>,
    interceptors: InterceptorChain,
}

impl std::fmt::Debug for GcpClientBase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GcpClientBase")
            .field("http", &self.http)
            .field("cfg", &self.cfg)
            .field("svc_cfg", &self.svc_cfg)
            .finish()
    }
}

impl GcpClientBase {
    pub fn new(http: Client, cfg: GcpClientConfig, svc_cfg: Box<dyn GcpServiceConfig>) -> Self {
        Self {
            http,
            cfg,
            svc_cfg,
            token_cache: tokio::sync::Mutex::new(None),
            interceptors: InterceptorChain::default(),
        }
    }

    /// The same client, with the deployment's interceptors.
    pub fn with_interceptors(mut self, interceptors: InterceptorChain) -> Self {
        self.interceptors = interceptors;
        self
    }

    pub fn http_client(&self) -> &Client {
        &self.http
    }

    pub fn config(&self) -> &GcpClientConfig {
        &self.cfg
    }

    /// Helper to obtain an auth config (Bearer token) for the current service.
    ///
    /// Caches the token for [`TOKEN_CACHE_TTL`] to avoid repeated token
    /// generation/exchange on every request.  Caching is skipped for the
    /// `AccessToken` credential variant because it is already a static,
    /// pre-minted token.
    pub(crate) async fn auth(&self) -> Result<GcpAuthConfig> {
        use alien_core::GcpCredentials;

        // AccessToken is already a ready-to-use token – no caching needed.
        if matches!(&self.cfg.credentials, GcpCredentials::AccessToken { .. }) {
            let token = self
                .cfg
                .get_bearer_token(self.svc_cfg.default_audience())
                .await?;
            return Ok(GcpAuthConfig {
                bearer_token: token,
                quota_project_id: self.cfg.quota_project_id(),
                service: self.svc_cfg.service_key().to_string(),
                interceptors: self.interceptors.clone(),
            });
        }

        // Check the cache first.
        {
            let cache = self.token_cache.lock().await;
            if let Some(ref cached) = *cache {
                if Instant::now() < cached.expires_at {
                    return Ok(GcpAuthConfig {
                        bearer_token: cached.token.clone(),
                        quota_project_id: self.cfg.quota_project_id(),
                        service: self.svc_cfg.service_key().to_string(),
                        interceptors: self.interceptors.clone(),
                    });
                }
            }
        }

        // Cache miss or expired – fetch a fresh token.
        let (token, cache_ttl) =
            if matches!(&self.cfg.credentials, GcpCredentials::Federated { .. }) {
                let minted = self.cfg.acquire_federated_token(&self.http).await?;
                let remaining =
                    (minted.expires_at - chrono::Utc::now())
                        .to_std()
                        .map_err(|_| {
                            AlienError::new(ErrorData::InvalidClientConfig {
                                message: "Federated target token expired during acquisition"
                                    .to_string(),
                                errors: None,
                            })
                        })?;
                let margin = std::cmp::min(Duration::from_secs(60), remaining / 10);
                (minted.token, remaining.saturating_sub(margin))
            } else {
                (
                    self.cfg
                        .get_bearer_token(self.svc_cfg.default_audience())
                        .await?,
                    TOKEN_CACHE_TTL,
                )
            };

        {
            let mut cache = self.token_cache.lock().await;
            *cache = Some(CachedToken {
                token: token.clone(),
                expires_at: Instant::now() + cache_ttl,
            });
        }

        Ok(GcpAuthConfig {
            bearer_token: token,
            quota_project_id: self.cfg.quota_project_id(),
            service: self.svc_cfg.service_key().to_string(),
            interceptors: self.interceptors.clone(),
        })
    }

    /// Get the base URL for the service, checking for overrides first
    fn get_base_url(&self) -> &str {
        if let Some(override_url) = self
            .cfg
            .get_service_endpoint_option(self.svc_cfg.service_key())
        {
            override_url
        } else {
            self.svc_cfg.base_url()
        }
    }

    /// Build the full URL combining the service base URL, path and optional query parameters.
    fn build_url(&self, path: &str, query_params: Option<&Vec<(&str, String)>>) -> Result<Url> {
        // Start from the base URL (with override support).
        let base_url = self.get_base_url();
        let mut url = Url::parse(base_url).map_err(|e| {
            AlienError::new(ErrorData::InvalidClientConfig {
                message: format!(
                    "Invalid base URL '{}' for service {}: {}",
                    base_url,
                    self.svc_cfg.service_name(),
                    e
                ),
                errors: None,
            })
        })?;

        // Append path segments (avoid duplicating slashes).
        let mut joined_path = url.path().trim_end_matches('/').to_string();
        if !joined_path.is_empty() {
            joined_path.push('/');
        }
        joined_path.push_str(path.trim_start_matches('/'));
        url.set_path(&joined_path);

        // Append query parameters if provided.
        if let Some(params) = query_params {
            if !params.is_empty() {
                let mut qp = url.query_pairs_mut();
                for (k, v) in params {
                    qp.append_pair(k, v);
                }
            }
        }
        Ok(url)
    }

    /// Generic helper mirroring the original signature that deserialises a JSON body.
    pub async fn execute_request<T, B>(
        &self,
        method: Method,
        path: &str,
        query_params: Option<Vec<(&str, String)>>,
        body: Option<B>,
        resource_name: &str,
    ) -> Result<T>
    where
        T: DeserializeOwned + Send + 'static,
        B: Serialize + Send + Sync + Clone + 'static,
    {
        let url = self.build_url(path, query_params.as_ref())?;
        let mut builder = self.http.request(method.clone(), url);

        if let Some(b) = body.as_ref() {
            builder = builder.json(b);
        } else if method == Method::POST {
            // For POST requests with no body, explicitly set Content-Length to 0
            // This is required by HTTP/1.1 specification to avoid 411 errors
            builder = builder.header(reqwest::header::CONTENT_LENGTH, "0");
        }

        let operation = format!("{} {}", method, path);
        auth_send_json(
            builder,
            &self.auth().await?,
            &operation,
            resource_name,
            self.svc_cfg.service_name(),
        )
        .await
    }

    /// Single-attempt sibling of [`execute_request`](Self::execute_request): builds and delivers the
    /// request exactly once, never retrying. Use for non-idempotent verbs (`create`, state
    /// transitions, a proxied `execute`) where a silent re-send would orphan a resource or repeat a
    /// transition. Retry, when wanted, belongs to the caller.
    pub async fn execute_request_once<T, B>(
        &self,
        method: Method,
        path: &str,
        query_params: Option<Vec<(&str, String)>>,
        body: Option<B>,
        resource_name: &str,
    ) -> Result<T>
    where
        T: DeserializeOwned + Send + 'static,
        B: Serialize + Send + Sync + Clone + 'static,
    {
        let url = self.build_url(path, query_params.as_ref())?;
        let mut builder = self.http.request(method.clone(), url);

        if let Some(b) = body.as_ref() {
            builder = builder.json(b);
        } else if method == Method::POST {
            builder = builder.header(reqwest::header::CONTENT_LENGTH, "0");
        }

        let operation = format!("{} {}", method, path);
        crate::gcp::gcp_request_utils::auth_send_json_once(
            builder,
            &self.auth().await?,
            &operation,
            resource_name,
            self.svc_cfg.service_name(),
        )
        .await
    }

    /// Variant for requests that do not return a body (HTTP 2xx with empty body).
    pub async fn execute_request_no_response<B>(
        &self,
        method: Method,
        path: &str,
        query_params: Option<Vec<(&str, String)>>,
        body: Option<B>,
        resource_name: &str,
    ) -> Result<()>
    where
        B: Serialize + Send + Sync + Clone + 'static,
    {
        let url = self.build_url(path, query_params.as_ref())?;
        let mut builder = self.http.request(method.clone(), url);

        if let Some(b) = body.as_ref() {
            builder = builder.json(b);
        } else if method == Method::POST {
            // For POST requests with no body, explicitly set Content-Length to 0
            // This is required by HTTP/1.1 specification to avoid 411 errors
            builder = builder.header(reqwest::header::CONTENT_LENGTH, "0");
        }

        let operation = format!("{} {}", method, path);
        auth_send_no_response(
            builder,
            &self.auth().await?,
            &operation,
            resource_name,
            self.svc_cfg.service_name(),
        )
        .await
    }
}
