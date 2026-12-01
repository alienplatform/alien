use crate::kubernetes::ResolvedKubernetesConfig;
use alien_client_core::interceptor::{apply_response_hook, Cloud, InterceptorChain, ResponseHook};
use alien_client_core::{ErrorData, Result};
use alien_error::{AlienError, Context, IntoAlienError};
use async_trait::async_trait;
use backon::{ExponentialBuilder, Retryable};
use reqwest::RequestBuilder;
use serde::de::DeserializeOwned;

use std::collections::HashMap;

#[cfg(target_arch = "wasm32")]
use tokio::task::spawn_local;

/// Maps Kubernetes API HTTP errors to appropriate ErrorData variants
pub fn map_kubernetes_error(
    http_status: u16,
    response_text: &str,
    url: &str,
    request_body: Option<String>,
) -> ErrorData {
    // Try to extract resource information from Kubernetes Status response
    let (resource_type, resource_name) = extract_kubernetes_resource_info(response_text, url);

    match http_status {
        404 => ErrorData::RemoteResourceNotFound {
            resource_type,
            resource_name,
        },
        409 => ErrorData::RemoteResourceConflict {
            message: format!("Kubernetes resource conflict: {}", response_text),
            resource_type,
            resource_name,
        },
        // An admission refusal carries the reason a caller can act on (which Pod Security level
        // refused which field); the generic access-denied shape drops it.
        403 if response_text.contains("violates PodSecurity") => ErrorData::HttpResponseError {
            message: format!("Kubernetes admission refused the request: {response_text}"),
            url: url.to_string(),
            http_status,
            http_request_text: request_body,
            http_response_text: Some(response_text.to_string()),
        },
        403 | 401 => ErrorData::RemoteAccessDenied {
            resource_type,
            resource_name,
            message: "permission denied".to_string(),
        },
        400 => ErrorData::InvalidInput {
            message: format!("Invalid Kubernetes API request: {}", response_text),
            field_name: None,
        },
        429 => ErrorData::RateLimitExceeded {
            message: format!("Kubernetes API rate limit exceeded: {}", response_text),
        },
        503 | 502 | 500 => ErrorData::RemoteServiceUnavailable {
            message: format!("Kubernetes API service unavailable: {}", response_text),
        },
        _ => ErrorData::HttpResponseError {
            message: format!(
                "Kubernetes API request failed with HTTP {}: {}",
                http_status, response_text
            ),
            url: url.to_string(),
            http_status,
            http_request_text: request_body,
            http_response_text: Some(response_text.to_string()),
        },
    }
}

/// Extracts resource type and name from Kubernetes error responses or URL
fn extract_kubernetes_resource_info(response_text: &str, url: &str) -> (String, String) {
    use serde_json::Value;

    // Try to parse Kubernetes Status response to extract resource info
    if let Ok(status) = serde_json::from_str::<Value>(response_text) {
        if let (Some(details), Some(message)) = (status.get("details"), status.get("message")) {
            let resource_type = details
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            let resource_name = details
                .get("name")
                .and_then(|v| v.as_str())
                .or_else(|| {
                    // Extract from message if name is not in details
                    message.as_str().and_then(|msg| {
                        if let Some(start) = msg.find('"') {
                            if let Some(end) = msg[start + 1..].find('"') {
                                return Some(&msg[start + 1..start + 1 + end]);
                            }
                        }
                        None
                    })
                })
                .unwrap_or("unknown")
                .to_string();
            return (resource_type, resource_name);
        }
    }

    // Fallback: extract from URL path segments
    let url_parts: Vec<&str> = url.split('/').collect();
    let resource_type = url_parts
        .iter()
        .rev()
        .nth(1)
        .unwrap_or(&"unknown")
        .to_string();
    let resource_name = url_parts.last().unwrap_or(&"unknown").to_string();

    (resource_type, resource_name)
}

/// Configuration needed to authenticate Kubernetes requests
#[derive(Debug, Clone)]
pub struct KubernetesAuthConfig {
    /// Bearer token for authentication
    pub bearer_token: Option<String>,
    /// Bearer token file for authentication
    pub bearer_token_file: Option<String>,
    /// Client certificate data (base64 encoded)
    pub client_certificate_data: Option<String>,
    /// Client key data (base64 encoded)
    pub client_key_data: Option<String>,
    /// Certificate authority data (base64 encoded)
    pub certificate_authority_data: Option<String>,
    /// Whether to skip TLS verification
    pub insecure_skip_tls_verify: bool,
    /// Additional headers to include in requests
    pub additional_headers: HashMap<String, String>,
    /// The deployment's interceptors.
    pub interceptors: InterceptorChain,
}

impl From<&ResolvedKubernetesConfig> for KubernetesAuthConfig {
    fn from(config: &ResolvedKubernetesConfig) -> Self {
        Self {
            bearer_token: config.bearer_token.clone(),
            bearer_token_file: config.bearer_token_file.clone(),
            client_certificate_data: config.client_certificate_data.clone(),
            client_key_data: config.client_key_data.clone(),
            certificate_authority_data: config.certificate_authority_data.clone(),
            insecure_skip_tls_verify: config.insecure_skip_tls_verify,
            additional_headers: config.additional_headers.clone(),
            interceptors: InterceptorChain::default(),
        }
    }
}

/// Runs the deployment's interceptors on the request the client is about to send. The
/// credentials are attached after, so no interceptor sees them.
fn intercept(
    builder: RequestBuilder,
    config: &KubernetesAuthConfig,
) -> Result<(RequestBuilder, Option<ResponseHook>)> {
    if config.interceptors.is_empty() {
        return Ok((builder, None));
    }
    let (client, request) = builder.build_split();
    let mut request = request
        .into_alien_error()
        .context(ErrorData::HttpRequestFailed {
            message: "Unable to build the Kubernetes request".to_string(),
        })?;
    let response_hook =
        config
            .interceptors
            .intercept(Cloud::Kubernetes, "kubernetes", &mut request)?;
    Ok((RequestBuilder::from_parts(client, request), response_hook))
}

/// Extension trait that enables Kubernetes authentication on request builders
pub trait KubernetesRequestSigner: Sized {
    /// Authenticate the request and return a new builder containing the authenticated request
    fn sign_kubernetes_request(self, config: &KubernetesAuthConfig) -> Result<Self>;
}

impl KubernetesRequestSigner for reqwest::RequestBuilder {
    fn sign_kubernetes_request(self, config: &KubernetesAuthConfig) -> Result<Self> {
        let mut builder = self;

        // Add bearer token if provided
        if let Some(ref token) = config.bearer_token {
            builder = builder.bearer_auth(token);
        } else if let Some(ref token_file) = config.bearer_token_file {
            let token = std::fs::read_to_string(token_file)
                .into_alien_error()
                .context(ErrorData::DataLoadError {
                    message: format!(
                        "Failed to read Kubernetes bearer token file: {}",
                        token_file
                    ),
                })?;
            builder = builder.bearer_auth(token.trim());
        }

        // Add additional headers
        for (key, value) in &config.additional_headers {
            builder = builder.header(key, value);
        }

        // Note: Client certificate authentication would require configuring the HTTP client
        // with certificates, which is more complex and would need to be done at client creation time
        // For now, we'll rely on bearer token authentication

        Ok(builder)
    }
}

/// Extension trait for `reqwest::RequestBuilder` to add Kubernetes-specific response handling
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
pub trait KubernetesRequestBuilderExt {
    /// Enable retries with an exponential back-off strategy.
    fn with_retry(self) -> RetriableKubernetesRequestBuilder;

    /// Send the request and parse the response as JSON
    async fn send_json<T: DeserializeOwned + 'static>(self) -> Result<T>;

    /// Send the request without parsing the response body
    async fn send_no_response(self) -> Result<()>;
}

/// A `reqwest::RequestBuilder` wrapper that automatically retries failed
/// requests using an exponential back-off strategy
pub struct RetriableKubernetesRequestBuilder {
    inner: reqwest::RequestBuilder,
    backoff: ExponentialBuilder,
    /// Runs on every response before it is read, for a request an interceptor matched.
    response_hook: Option<ResponseHook>,
}

impl RetriableKubernetesRequestBuilder {
    /// Overrides the default back-off settings.
    pub fn backoff(mut self, backoff: ExponentialBuilder) -> Self {
        self.backoff = backoff;
        self
    }

    /// Whether sending the same request again can get a different answer.
    ///
    /// A 404 or 409 is the API server's answer from its current state: the object is missing, it
    /// already exists, or the request carries a stale `resourceVersion`. The same request gets
    /// the same answer until the caller acts on it, which callers do (they create what is
    /// missing, or read and update what exists). Resending only made them wait out the back-off,
    /// 7 to 14 seconds per call. The error keeps its `retryable` flag for the caller's retries.
    fn is_retryable_error(e: &AlienError<ErrorData>) -> bool {
        e.retryable
            && !matches!(
                e.error,
                Some(
                    ErrorData::RemoteResourceNotFound { .. }
                        | ErrorData::RemoteResourceConflict { .. }
                )
            )
    }

    /// Execute the request, applying retries, and parse the body as JSON.
    pub async fn send_json<T: DeserializeOwned + Send + 'static>(self) -> Result<T> {
        let backoff = self.backoff;
        let builder = self.inner;
        let response_hook = self.response_hook;

        let retryable = move || {
            let attempt_builder = builder.try_clone();
            let response_hook = response_hook.clone();
            async move {
                let attempt_builder = attempt_builder.ok_or_else(|| {
                    AlienError::new(ErrorData::GenericError {
                        message: "Request retry preparation failed".into(),
                    })
                })?;

                #[cfg(target_arch = "wasm32")]
                {
                    let resp = spawn_local(async move { attempt_builder.send().await })
                        .await
                        .map_err(|e| {
                            AlienError::new(ErrorData::GenericError {
                                message: format!("WASM task join failed: {}", e),
                            })
                        })?
                        .into_alien_error()
                        .context(ErrorData::HttpRequestFailed {
                            message: "Network error during HTTP request".to_string(),
                        })?;
                    let resp = apply_response_hook(response_hook.as_ref(), resp).await?;
                    handle_kubernetes_json_response(resp).await
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let resp = attempt_builder.send().await.into_alien_error().context(
                        ErrorData::HttpRequestFailed {
                            message: "Network error during HTTP request".to_string(),
                        },
                    )?;
                    let resp = apply_response_hook(response_hook.as_ref(), resp).await?;
                    handle_kubernetes_json_response(resp).await
                }
            }
        };

        #[cfg(target_arch = "wasm32")]
        {
            spawn_local(async move {
                retryable
                    .retry(backoff)
                    .when(Self::is_retryable_error)
                    .await
            })
            .await
            .map_err(|e| {
                AlienError::new(ErrorData::GenericError {
                    message: e.to_string(),
                })
            })?
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            retryable
                .retry(backoff)
                .when(Self::is_retryable_error)
                .await
        }
    }

    /// Execute the request, applying retries, without parsing the response body.
    pub async fn send_no_response(self) -> Result<()> {
        let backoff = self.backoff;
        let builder = self.inner;
        let response_hook = self.response_hook;

        let retryable = move || {
            let attempt_builder = builder.try_clone();
            let response_hook = response_hook.clone();
            async move {
                let attempt_builder = attempt_builder.ok_or_else(|| {
                    AlienError::new(ErrorData::GenericError {
                        message: "Request retry preparation failed".into(),
                    })
                })?;

                #[cfg(target_arch = "wasm32")]
                {
                    let resp = spawn_local(async move { attempt_builder.send().await })
                        .await
                        .map_err(|e| {
                            AlienError::new(ErrorData::GenericError {
                                message: format!("WASM task join failed: {}", e),
                            })
                        })?
                        .into_alien_error()
                        .context(ErrorData::HttpRequestFailed {
                            message: "Network error during HTTP request".to_string(),
                        })?;
                    let resp = apply_response_hook(response_hook.as_ref(), resp).await?;
                    handle_kubernetes_no_response(resp).await
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let resp = attempt_builder.send().await.into_alien_error().context(
                        ErrorData::HttpRequestFailed {
                            message: "Network error during HTTP request".to_string(),
                        },
                    )?;
                    let resp = apply_response_hook(response_hook.as_ref(), resp).await?;
                    handle_kubernetes_no_response(resp).await
                }
            }
        };

        #[cfg(target_arch = "wasm32")]
        {
            spawn_local(async move {
                retryable
                    .retry(backoff)
                    .when(Self::is_retryable_error)
                    .await
            })
            .await
            .map_err(|e| {
                AlienError::new(ErrorData::GenericError {
                    message: e.to_string(),
                })
            })?
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            retryable
                .retry(backoff)
                .when(Self::is_retryable_error)
                .await
        }
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl KubernetesRequestBuilderExt for reqwest::RequestBuilder {
    fn with_retry(self) -> RetriableKubernetesRequestBuilder {
        RetriableKubernetesRequestBuilder {
            inner: self,
            backoff: alien_client_core::request_utils::default_retry_backoff(),
            response_hook: None,
        }
    }

    async fn send_json<T: DeserializeOwned + 'static>(self) -> Result<T> {
        #[cfg(target_arch = "wasm32")]
        {
            let resp = spawn_local(async move { self.send().await })
                .await
                .map_err(|e| {
                    AlienError::new(ErrorData::GenericError {
                        message: format!("WASM task join failed: {}", e),
                    })
                })?
                .into_alien_error()
                .context(ErrorData::HttpRequestFailed {
                    message: "Network error during HTTP request".to_string(),
                })?;
            handle_kubernetes_json_response(resp).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let resp =
                self.send()
                    .await
                    .into_alien_error()
                    .context(ErrorData::HttpRequestFailed {
                        message: "Network error during HTTP request".to_string(),
                    })?;
            handle_kubernetes_json_response(resp).await
        }
    }

    async fn send_no_response(self) -> Result<()> {
        #[cfg(target_arch = "wasm32")]
        {
            let resp = spawn_local(async move { self.send().await })
                .await
                .map_err(|e| {
                    AlienError::new(ErrorData::GenericError {
                        message: format!("WASM task join failed: {}", e),
                    })
                })?
                .into_alien_error()
                .context(ErrorData::HttpRequestFailed {
                    message: "Network error during HTTP request".to_string(),
                })?;
            handle_kubernetes_no_response(resp).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let resp =
                self.send()
                    .await
                    .into_alien_error()
                    .context(ErrorData::HttpRequestFailed {
                        message: "Network error during HTTP request".to_string(),
                    })?;
            handle_kubernetes_no_response(resp).await
        }
    }
}

/// Handle a Kubernetes API response by checking status and parsing JSON on success
async fn handle_kubernetes_json_response<T: DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T> {
    let status = response.status();
    let url = response.url().to_string();
    let response_text =
        response
            .text()
            .await
            .into_alien_error()
            .context(ErrorData::HttpRequestFailed {
                message: "Failed to read response body".to_string(),
            })?;

    if !status.is_success() {
        return Err(AlienError::new(map_kubernetes_error(
            status.as_u16(),
            &response_text,
            &url,
            None,
        )));
    }

    // Parse the JSON response using serde_path_to_error for better error messages
    let jd = &mut serde_json::Deserializer::from_str(&response_text);
    let parsed_response: T = serde_path_to_error::deserialize(jd).map_err(|err| {
        AlienError::new(ErrorData::HttpResponseError {
            message: format!(
                "Invalid JSON response at field '{}': {}",
                err.path(),
                err.inner()
            ),
            url,
            http_status: status.as_u16(),
            http_request_text: None,
            http_response_text: Some(response_text),
        })
    })?;

    Ok(parsed_response)
}

/// Handle a Kubernetes API response by checking status without parsing the body
async fn handle_kubernetes_no_response(response: reqwest::Response) -> Result<()> {
    let status = response.status();
    let url = response.url().to_string();

    if !status.is_success() {
        let response_text =
            response
                .text()
                .await
                .into_alien_error()
                .context(ErrorData::HttpRequestFailed {
                    message: "Failed to read error response body".to_string(),
                })?;
        return Err(AlienError::new(map_kubernetes_error(
            status.as_u16(),
            &response_text,
            &url,
            None,
        )));
    }

    Ok(())
}

/// Generic helpers: sign + retry + send (JSON / no-body)
/// These avoid duplicating the same sequence in every Kubernetes service client.

/// Sign the request, apply our retry policy and deserialize a JSON response into `T`.
pub async fn sign_send_json<T: DeserializeOwned + Send + 'static>(
    builder: RequestBuilder,
    config: &KubernetesAuthConfig,
) -> Result<T> {
    let (builder, response_hook) = intercept(builder, config)?;
    let mut retriable = builder.sign_kubernetes_request(config)?.with_retry();
    retriable.response_hook = response_hook;
    retriable.send_json::<T>().await
}

/// Sign the request, retry, and expect no body (return `()` on HTTP success).
pub async fn sign_send_no_response(
    builder: RequestBuilder,
    config: &KubernetesAuthConfig,
) -> Result<()> {
    let (builder, response_hook) = intercept(builder, config)?;
    let mut retriable = builder.sign_kubernetes_request(config)?.with_retry();
    retriable.response_hook = response_hook;
    retriable.send_no_response().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::{Method::GET, Method::POST, MockServer};
    use std::io::{Seek, Write};
    use std::time::Duration;

    #[test]
    fn a_pod_security_refusal_keeps_its_reason_while_other_forbidden_stays_access_denied() {
        let refusal = r#"{"kind":"Status","code":403,"details":{"kind":"pods","name":"p"},"message":"pods \"p\" is forbidden: violates PodSecurity \"baseline:latest\""}"#;
        match map_kubernetes_error(403, refusal, "https://k/api/v1/pods", None) {
            ErrorData::HttpResponseError { message, .. } => {
                assert!(message.contains("violates PodSecurity"), "{message}")
            }
            other => panic!("expected the reason to be kept, got {other:?}"),
        }
        let plain = r#"{"kind":"Status","code":403,"details":{"kind":"pods","name":"p"},"message":"forbidden"}"#;
        assert!(matches!(
            map_kubernetes_error(403, plain, "https://k/api/v1/pods", None),
            ErrorData::RemoteAccessDenied { .. }
        ));
    }

    /// The default back-off without its waits, so the test counts attempts instead of sleeping.
    fn no_wait_backoff() -> ExponentialBuilder {
        alien_client_core::request_utils::default_retry_backoff().with_min_delay(Duration::ZERO)
    }

    fn kubernetes_status(code: u16, reason: &str) -> serde_json::Value {
        serde_json::json!({
            "kind": "Status",
            "apiVersion": "v1",
            "status": "Failure",
            "reason": reason,
            "code": code,
            "details": {"name": "web", "kind": "services"},
        })
    }

    /// The API server's answer to a missing or existing object does not change by asking again,
    /// so the request is sent once and the caller gets the error, still marked retryable for the
    /// caller's own retries. An unavailable API server is still asked again.
    #[tokio::test]
    async fn only_answers_that_can_change_are_resent() {
        let server = MockServer::start_async().await;
        let missing = server.mock(|when, then| {
            when.method(GET)
                .path("/api/v1/namespaces/ns/services/missing");
            then.status(404)
                .json_body(kubernetes_status(404, "NotFound"));
        });
        let existing = server.mock(|when, then| {
            when.method(POST).path("/api/v1/namespaces/ns/services");
            then.status(409)
                .json_body(kubernetes_status(409, "AlreadyExists"));
        });
        let unavailable = server.mock(|when, then| {
            when.method(GET).path("/api/v1/namespaces/ns/services/busy");
            then.status(503).body("etcdserver: leader changed");
        });
        let client = reqwest::Client::new();

        let error = client
            .get(server.url("/api/v1/namespaces/ns/services/missing"))
            .with_retry()
            .backoff(no_wait_backoff())
            .send_json::<serde_json::Value>()
            .await
            .expect_err("a missing object is an error");
        assert!(matches!(
            error.error,
            Some(ErrorData::RemoteResourceNotFound { .. })
        ));
        assert!(error.retryable, "the caller may still retry");
        assert_eq!(missing.hits_async().await, 1);

        let error = client
            .post(server.url("/api/v1/namespaces/ns/services"))
            .json(&serde_json::json!({"metadata": {"name": "web"}}))
            .with_retry()
            .backoff(no_wait_backoff())
            .send_no_response()
            .await
            .expect_err("creating an existing object is an error");
        assert!(matches!(
            error.error,
            Some(ErrorData::RemoteResourceConflict { .. })
        ));
        assert!(error.retryable, "the caller may still retry");
        assert_eq!(existing.hits_async().await, 1);

        let error = client
            .get(server.url("/api/v1/namespaces/ns/services/busy"))
            .with_retry()
            .backoff(no_wait_backoff())
            .send_json::<serde_json::Value>()
            .await
            .expect_err("an unavailable API server is an error");
        assert!(matches!(
            error.error,
            Some(ErrorData::RemoteServiceUnavailable { .. })
        ));
        assert_eq!(
            unavailable.hits_async().await,
            4,
            "one attempt and three retries"
        );
    }

    fn auth_config_with_token_file(token_file: String) -> KubernetesAuthConfig {
        KubernetesAuthConfig {
            bearer_token: None,
            bearer_token_file: Some(token_file),
            client_certificate_data: None,
            client_key_data: None,
            certificate_authority_data: None,
            insecure_skip_tls_verify: false,
            additional_headers: HashMap::new(),
            interceptors: InterceptorChain::default(),
        }
    }

    #[test]
    fn sign_kubernetes_request_rereads_bearer_token_file() {
        let mut token_file = tempfile::NamedTempFile::new().expect("token file");
        write!(token_file, "first-token\n").expect("write first token");
        token_file.flush().expect("flush first token");

        let client = reqwest::Client::new();
        let config = auth_config_with_token_file(token_file.path().display().to_string());

        let first_request = client
            .get("http://example.com")
            .sign_kubernetes_request(&config)
            .expect("sign first request")
            .build()
            .expect("build first request");
        assert_eq!(
            first_request
                .headers()
                .get(reqwest::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer first-token")
        );

        token_file.as_file_mut().set_len(0).expect("truncate token");
        token_file.rewind().expect("rewind token");
        write!(token_file, "second-token\n").expect("write second token");
        token_file.flush().expect("flush second token");

        let second_request = client
            .get("http://example.com")
            .sign_kubernetes_request(&config)
            .expect("sign second request")
            .build()
            .expect("build second request");
        assert_eq!(
            second_request
                .headers()
                .get(reqwest::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer second-token")
        );
    }
}
