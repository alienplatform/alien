use alien_client_core::interceptor::{Cloud, InterceptorChain};
use alien_client_core::{ErrorData, InterceptedRequestBuilder, Result};
use alien_error::{Context, ContextError, IntoAlienError};
use reqwest::RequestBuilder;
use serde::de::DeserializeOwned;
use serde::Deserialize;

/// Endpoint keys of the APIs used to turn on other APIs and to look a project up. They never
/// carry `x-goog-user-project`; see `auth_gcp_request`.
const BOOTSTRAP_SERVICES: &[&str] = &["serviceusage", "resourcemanager"];

/// Configuration needed to add Bearer authentication to a GCP request.
#[derive(Debug, Clone)]
pub struct GcpAuthConfig {
    /// A valid OAuth 2.0 bearer token (e.g. generated from a service account JWT).
    pub bearer_token: String,
    /// Project to bill and check API enablement against (`x-goog-user-project`). Set only for
    /// a signed-in user's OAuth token; see `GcpCredentials::AccessToken`.
    pub quota_project_id: Option<String>,
    /// The client's endpoint key (`cloudsql`, `storage`), the service interceptors match on.
    pub service: String,
    /// The deployment's interceptors.
    pub interceptors: InterceptorChain,
}

/// Runs the deployment's interceptors on the request, then attaches the bearer token, so no
/// interceptor sees it.
fn auth_gcp_request_intercepted(
    builder: RequestBuilder,
    config: &GcpAuthConfig,
) -> Result<InterceptedRequestBuilder> {
    let (client, request) = builder.build_split();
    let mut request = request
        .into_alien_error()
        .context(ErrorData::HttpRequestFailed {
            message: "Unable to build reqwest::Request prior to attaching bearer token".to_string(),
        })?;
    let mut response_hook =
        config
            .interceptors
            .intercept(Cloud::Gcp, &config.service, &mut request)?;
    let builder = RequestBuilder::from_parts(client, request).auth_gcp_request(config)?;
    // The interceptors ran before the token was attached, so the hook learns it here.
    let Some(hook) = response_hook.as_mut() else {
        return Ok(InterceptedRequestBuilder::new(builder, None));
    };
    let (client, request) = builder.build_split();
    let request = request
        .into_alien_error()
        .context(ErrorData::HttpRequestFailed {
            message: "Unable to build the authenticated request".to_string(),
        })?;
    hook.remember_credentials(&request);
    Ok(InterceptedRequestBuilder::new(
        RequestBuilder::from_parts(client, request),
        response_hook,
    ))
}

/// GCP API error response structure
#[derive(Debug, Deserialize)]
pub struct GcpErrorResponse {
    pub error: GcpErrorDetails,
}

#[derive(Debug, Deserialize)]
pub struct GcpErrorDetails {
    pub code: u16,
    pub message: String,
    #[serde(default)]
    pub errors: Vec<GcpErrorItem>,
    /// Optional status field that GCP APIs sometimes include
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Structured details; entries of type `google.rpc.ErrorInfo` carry the machine-readable `reason`.
    #[serde(default)]
    pub details: Vec<GcpErrorDetail>,
}

/// One entry of `error.details`. Only the `ErrorInfo` fields are read; other detail types
/// (`Help`, `LocalizedMessage`, ...) deserialize with every field empty.
#[derive(Debug, Deserialize)]
pub struct GcpErrorDetail {
    #[serde(default)]
    pub reason: Option<String>,
}

/// `google.rpc.ErrorInfo` reason of a 403 for an API that is disabled, or was enabled moments ago.
const SERVICE_DISABLED_REASON: &str = "SERVICE_DISABLED";

#[derive(Debug, Deserialize)]
pub struct GcpErrorItem {
    pub message: String,
    pub domain: String,
    pub reason: String,
}

/// Extension trait that enables adding `Authorization: Bearer <token>` to
/// `reqwest::RequestBuilder` instances in a fallible way (mirrors the AWS
/// signing trait so that call-sites look consistent).
pub trait GcpRequestAuthenticator: Sized {
    /// Attach the bearer token taken from `config` to the request and return a
    /// new builder so that further combinators (e.g. `with_retry`, `send_json`)
    /// can be chained.
    fn auth_gcp_request(self, config: &GcpAuthConfig) -> Result<Self>;
}

impl GcpRequestAuthenticator for reqwest::RequestBuilder {
    fn auth_gcp_request(self, config: &GcpAuthConfig) -> Result<Self> {
        // Building the request upfront allows us to surface errors (e.g. invalid
        // URL) at the authentication step just like we do for AWS. We immediately
        // turn the request back into a builder so that the caller keeps the same
        // ergonomic chaining pattern.
        let (client, req_result) = self.build_split();
        let mut reqwest_request =
            req_result
                .into_alien_error()
                .context(ErrorData::HttpRequestFailed {
                    message: "Unable to build reqwest::Request prior to attaching bearer token"
                        .to_string(),
                })?;

        // Add/override the Authorization header.
        reqwest_request.headers_mut().insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_str(&format!("Bearer {}", config.bearer_token))
                .into_alien_error()
                .context(ErrorData::InvalidClientConfig {
                    message: "Invalid bearer token provided".to_string(),
                    errors: None,
                })?,
        );

        // Added after the interceptors ran, which may not change it.
        //
        // With this header Google requires the called API to be enabled in the quota
        // project. Setup reaches Service Usage (to enable the other APIs) and Cloud Resource
        // Manager (project number, IAM policy) before the target project has enabled them,
        // and Cloud Resource Manager is off in a new project. These two bootstrap APIs are
        // sent without the header, so they are checked against the OAuth client's project,
        // where they are enabled.
        let bootstrap_api = BOOTSTRAP_SERVICES.contains(&config.service.as_str());
        if let (Some(project), false) = (&config.quota_project_id, bootstrap_api) {
            reqwest_request.headers_mut().insert(
                reqwest::header::HeaderName::from_static("x-goog-user-project"),
                reqwest::header::HeaderValue::from_str(project)
                    .into_alien_error()
                    .context(ErrorData::InvalidClientConfig {
                        message: "Invalid quota project id".to_string(),
                        errors: None,
                    })?,
            );
        }

        // debug!(
        //     "GCP Request - Method: {}, URL: {}, Headers: {:?}, Body: {:?}",
        //     reqwest_request.method(),
        //     reqwest_request.url(),
        //     reqwest_request.headers(),
        //     reqwest_request.body().map(|body| {
        //         match body.as_bytes() {
        //             Some(bytes) => {
        //                 // Try to convert to string, fallback to byte count if not valid UTF-8
        //                 match std::str::from_utf8(bytes) {
        //                     Ok(text) => text.to_string(),
        //                     Err(_) => format!("<{} bytes (binary)>", bytes.len()),
        //                 }
        //             },
        //             None => "<no body>".to_string(),
        //         }
        //     })
        // );

        // Recreate a RequestBuilder so the caller can keep chaining.
        let new_builder = reqwest::RequestBuilder::from_parts(client, reqwest_request);
        Ok(new_builder)
    }
}

/// Prefix of the 400 an IAM policy write returns when it grants a custom role
/// that IAM still sees as deleted.
const GRANT_TO_DELETED_ROLE_MESSAGE: &str = "Cannot add new grants to deleted role";

/// Parse GCP error response and map to appropriate ErrorData variant
pub fn map_gcp_error(
    http_status: u16,
    response_text: &str,
    url: &str,
    operation: &str,
    resource_name: &str,
    resource_type: &str,
    request_body: Option<String>,
) -> ErrorData {
    let resource_type = resource_type.to_string();
    let resource_name = resource_name.to_string();

    // Try to parse GCP error message and status if available
    let parsed_error = serde_json::from_str::<GcpErrorResponse>(response_text).ok();
    let gcp_error_status = parsed_error
        .as_ref()
        .and_then(|gcp_error| gcp_error.error.status.clone());
    let service_disabled = parsed_error.as_ref().is_some_and(|gcp_error| {
        gcp_error
            .error
            .details
            .iter()
            .any(|detail| detail.reason.as_deref() == Some(SERVICE_DISABLED_REASON))
    });
    let gcp_error_message = parsed_error.map(|gcp_error| gcp_error.error.message);

    // A failed document/resource precondition (e.g. Firestore's
    // currentDocument.updateTime mismatch) is an optimistic-concurrency
    // CONFLICT, not invalid input — callers racing on a resource must be
    // able to detect a lost race without string-sniffing messages.
    if gcp_error_status.as_deref() == Some("FAILED_PRECONDITION") {
        return ErrorData::RemoteResourceConflict {
            message: gcp_error_message
                .unwrap_or_else(|| format!("Precondition failed for {}", resource_name)),
            resource_type,
            resource_name,
        };
    }

    match http_status {
        404 => ErrorData::RemoteResourceNotFound {
            resource_type,
            resource_name,
        },
        409 | 412 => ErrorData::RemoteResourceConflict {
            message: gcp_error_message.unwrap_or_else(|| {
                format!(
                    "Conflict during {} for {}: {}",
                    operation, resource_name, response_text
                )
            }),
            resource_type,
            resource_name,
        },
        // Right after setup enables an API, Google keeps answering 403 SERVICE_DISABLED for
        // minutes while the change propagates, so this is transient and must be retried. The
        // message names the API to enable, so keep it. Every other 403 reason, such as
        // IAM_PERMISSION_DENIED, is a real denial.
        403 if service_disabled => ErrorData::RemoteServiceUnavailable {
            message: gcp_error_message
                .unwrap_or_else(|| format!("API for {} is not enabled yet", resource_type)),
        },
        403 => ErrorData::RemoteAccessDenied {
            resource_type,
            resource_name,
        },
        // An undeleted custom role stays "deleted" to IAM policy writes for a
        // few seconds: Cloud Storage rejected a grant for ~15 s after
        // `roles.undelete` returned. Setup undeletes a soft-deleted role and
        // binds it right away, so this rejection is transient and must be
        // retried rather than fail the resource.
        400 if gcp_error_message
            .as_deref()
            .is_some_and(|message| message.starts_with(GRANT_TO_DELETED_ROLE_MESSAGE)) =>
        {
            ErrorData::RemoteServiceUnavailable {
                message: gcp_error_message.unwrap_or_default(),
            }
        }
        400 => ErrorData::InvalidInput {
            message: gcp_error_message.unwrap_or_else(|| response_text.to_string()),
            field_name: None,
        },
        429 => ErrorData::RateLimitExceeded {
            message: gcp_error_message
                .unwrap_or_else(|| format!("Rate limit exceeded for {}", resource_type)),
        },
        503 => ErrorData::RemoteServiceUnavailable {
            message: gcp_error_message
                .unwrap_or_else(|| format!("{} service unavailable", resource_type)),
        },
        _ => ErrorData::HttpResponseError {
            message: gcp_error_message.map_or_else(
                || format!("Request failed with HTTP {}: Unknown error", http_status),
                |msg| format!("Request failed with HTTP {}: {}", http_status, msg),
            ),
            url: url.to_string(),
            http_status,
            http_request_text: request_body,
            http_response_text: Some(response_text.to_string()),
        },
    }
}

/// Helper to map Result<T> from generic HTTP responses to GCP-specific errors
pub fn map_gcp_result<T>(
    result: Result<T>,
    operation: &str,
    resource_name: &str,
    resource_type: &str,
) -> Result<T> {
    match result {
        Ok(value) => Ok(value),
        Err(e) => {
            if let Some(ErrorData::HttpResponseError {
                http_status,
                url,
                http_request_text,
                http_response_text: Some(ref text),
                ..
            }) = &e.error
            {
                let mapped = map_gcp_error(
                    *http_status,
                    text,
                    url,
                    operation,
                    resource_name,
                    resource_type,
                    http_request_text.clone(),
                );
                Err(e.context(mapped))
            } else {
                Err(e)
            }
        }
    }
}

// =============================================================================================
// Generic helpers: authenticate + retry + send (JSON / XML / no-body)
// Mirrors the helpers in `aws_request_utils.rs` so that call-sites between
// clouds stay as similar as possible.
// =============================================================================================

/// Attach the bearer token, apply the retry policy from [`RequestBuilderExt`]
/// and deserialize a JSON response into `T` with GCP-specific error mapping.
pub async fn auth_send_json<T: DeserializeOwned + Send + 'static>(
    builder: RequestBuilder,
    config: &GcpAuthConfig,
    operation: &str,
    resource_name: &str,
    resource_type: &str,
) -> Result<T> {
    let result = auth_gcp_request_intercepted(builder, config)?
        .with_retry()
        .send_json::<T>()
        .await;
    map_gcp_result(result, operation, resource_name, resource_type)
}

/// Attach the bearer token and deliver the request **exactly once**, then deserialize the JSON
/// response into `T` with GCP-specific error mapping.
///
/// The retrying [`auth_send_json`] is wrong for a request the server cannot be told to repeat: a
/// second `create` mints an orphan the caller has no id for, and a second state transition is
/// refused for the state the first attempt already produced. Non-idempotent verbs send through
/// here so a network hiccup surfaces to the caller instead of being silently re-issued.
pub async fn auth_send_json_once<T: DeserializeOwned + Send + 'static>(
    builder: RequestBuilder,
    config: &GcpAuthConfig,
    operation: &str,
    resource_name: &str,
    resource_type: &str,
) -> Result<T> {
    let result = auth_gcp_request_intercepted(builder, config)?
        .send_json::<T>()
        .await;
    map_gcp_result(result, operation, resource_name, resource_type)
}

/// Attach the bearer token, apply retries and expect no response body (return `()`
/// on HTTP success) with GCP-specific error mapping.
pub async fn auth_send_no_response(
    builder: RequestBuilder,
    config: &GcpAuthConfig,
    operation: &str,
    resource_name: &str,
    resource_type: &str,
) -> Result<()> {
    let result = auth_gcp_request_intercepted(builder, config)?
        .with_retry()
        .send_no_response()
        .await;

    map_gcp_result(result, operation, resource_name, resource_type)
}

#[cfg(test)]
mod iam_policy_write_error_tests {
    //! How IAM policy writes classify GCP's 400 rejections.
    //!
    //! A custom role that was just undeleted stays "deleted" to IAM policy writes
    //! for a few seconds. Setup undeletes a soft-deleted role and binds it right
    //! away, so that rejection must come back retryable for the executor to retry
    //! the step. Other 400s stay non-retryable.

    use crate::{
        gcs::{GcsApi, GcsClient},
        iam::{Binding, IamPolicy},
        GcpClientConfig, GcpCredentials, ServiceOverrides,
    };
    use alien_client_core::ErrorData;
    use httpmock::prelude::*;
    use std::collections::HashMap;

    const BUCKET: &str = "test-bucket";
    const ROLE: &str = "projects/test-project/roles/role_test_storage_data_write";

    fn client(server: &MockServer) -> GcsClient {
        GcsClient::new(
            reqwest::Client::new(),
            GcpClientConfig {
                project_id: "test-project".into(),
                region: "us-central1".into(),
                credentials: GcpCredentials::AccessToken {
                    token: "test-token".into(),
                    quota_project_id: None,
                },
                service_overrides: Some(ServiceOverrides {
                    endpoints: HashMap::from([("storage".into(), server.base_url())]),
                }),
                project_number: None,
            },
        )
    }

    #[tokio::test]
    async fn bucket_policy_read_requests_conditions_and_preserves_etag() {
        let server = MockServer::start_async().await;
        let body = serde_json::json!({
            "version": 3, "etag": "concurrent-write-token",
            "bindings": [{"role": "roles/storage.objectViewer", "members": ["user:reader@example.com"],
                "condition": {"title": "temporary", "expression": "request.time < timestamp('2030-01-01T00:00:00Z')"}}]
        });
        let read = server
            .mock_async(|when, then| {
                when.method(GET)
                    .path("/b/test-bucket/iam")
                    .query_param("optionsRequestedPolicyVersion", "3");
                then.status(200).json_body(body.clone());
            })
            .await;
        let observed = client(&server)
            .get_bucket_iam_policy(BUCKET.into())
            .await
            .unwrap();
        assert_eq!(serde_json::to_value(observed).unwrap(), body);
        read.assert_async().await;
    }

    #[tokio::test]
    async fn bucket_policy_etag_conflict_is_retryable() {
        let server = MockServer::start_async().await;
        let write = server.mock_async(|when, then| {
            when.method(PUT).path("/b/test-bucket/iam");
            then.status(412).json_body(serde_json::json!({
                "error": {"code": 412, "message": "At least one of the pre-conditions you specified did not hold."}
            }));
        }).await;
        let error = client(&server)
            .set_bucket_iam_policy(BUCKET.into(), policy_granting_custom_role())
            .await
            .unwrap_err();
        assert_eq!(error.code, "REMOTE_RESOURCE_CONFLICT");
        write.assert_async().await;
    }

    fn policy_granting_custom_role() -> IamPolicy {
        IamPolicy {
            version: Some(3),
            bindings: vec![Binding {
                role: ROLE.to_string(),
                members: vec!["serviceAccount:sa@test-project.iam.gserviceaccount.com".to_string()],
                condition: None,
            }],
            etag: None,
            kind: None,
            resource_id: None,
        }
    }

    /// Cloud Storage's response body, as returned by `PUT /b/{bucket}/iam` right
    /// after `roles.undelete` succeeded for the granted role.
    fn grant_to_deleted_role_body() -> serde_json::Value {
        let message = format!("Cannot add new grants to deleted role ({ROLE}).");
        serde_json::json!({
            "error": {
                "code": 400,
                "message": message,
                "errors": [{ "message": message, "domain": "global", "reason": "invalid" }]
            }
        })
    }

    #[tokio::test]
    async fn grant_to_a_role_still_seen_as_deleted_is_retryable() {
        let server = MockServer::start_async().await;
        let write = server
            .mock_async(|when, then| {
                when.method(PUT).path(format!("/b/{BUCKET}/iam"));
                then.status(400)
                    .json_body_obj(&grant_to_deleted_role_body());
            })
            .await;

        let error = client(&server)
            .set_bucket_iam_policy(BUCKET.to_string(), policy_granting_custom_role())
            .await
            .expect_err("the write is rejected");

        assert!(write.hits_async().await >= 1);
        assert!(
            error.retryable,
            "a grant rejected while an undelete propagates must be retried: {error:?}"
        );
        assert_eq!(error.code, "REMOTE_SERVICE_UNAVAILABLE");
        match error.error {
            Some(ErrorData::RemoteServiceUnavailable { message }) => assert_eq!(
                message,
                format!("Cannot add new grants to deleted role ({ROLE}).")
            ),
            other => panic!("expected RemoteServiceUnavailable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn other_invalid_policy_writes_stay_non_retryable() {
        let server = MockServer::start_async().await;
        let message = "Role roles/compute.admin is not supported for this resource.";
        let write = server
            .mock_async(|when, then| {
                when.method(PUT).path(format!("/b/{BUCKET}/iam"));
                then.status(400).json_body_obj(&serde_json::json!({
                    "error": { "code": 400, "message": message }
                }));
            })
            .await;

        let error = client(&server)
            .set_bucket_iam_policy(BUCKET.to_string(), policy_granting_custom_role())
            .await
            .expect_err("the write is rejected");

        assert!(write.hits_async().await >= 1);
        assert!(
            !error.retryable,
            "an invalid policy is not transient: {error:?}"
        );
        assert_eq!(error.code, "INVALID_INPUT");
    }
}

#[cfg(test)]
mod service_disabled_error_tests {
    //! A 403 whose ErrorInfo reason is SERVICE_DISABLED is retryable; other 403s are not.

    use super::map_gcp_error;
    use alien_client_core::ErrorData;

    const SERVICE_DISABLED_BODY: &str = r#"{
  "error": {
    "code": 403,
    "message": "Compute Engine API has not been used in project 123456789 before or it is disabled. Enable it by visiting https://console.developers.google.com/apis/api/compute.googleapis.com/overview?project=123456789 then retry.",
    "errors": [{"message": "Compute Engine API has not been used in project 123456789 before or it is disabled.", "domain": "usageLimits", "reason": "accessNotConfigured", "extendedHelp": "https://console.developers.google.com"}],
    "status": "PERMISSION_DENIED",
    "details": [
      {"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "SERVICE_DISABLED", "domain": "googleapis.com",
       "metadata": {"service": "compute.googleapis.com", "consumer": "projects/123456789"}},
      {"@type": "type.googleapis.com/google.rpc.Help", "links": [{"description": "Google developers console API activation", "url": "https://console.developers.google.com/apis/api/compute.googleapis.com/overview?project=123456789"}]}
    ]
  }
}"#;

    const IAM_DENIED_BODY: &str = r#"{
  "error": {
    "code": 403,
    "message": "Required 'compute.instances.list' permission for 'projects/p'",
    "errors": [{"message": "Required 'compute.instances.list' permission for 'projects/p'", "domain": "global", "reason": "forbidden"}],
    "status": "PERMISSION_DENIED",
    "details": [
      {"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "IAM_PERMISSION_DENIED", "domain": "compute.googleapis.com",
       "metadata": {"permission": "compute.instances.list"}}
    ]
  }
}"#;

    fn map(body: &str) -> ErrorData {
        map_gcp_error(403, body, "https://x", "list", "inst", "Instance", None)
    }

    #[test]
    fn service_disabled_is_retryable_and_names_the_api() {
        match map(SERVICE_DISABLED_BODY) {
            ErrorData::RemoteServiceUnavailable { message } => {
                assert!(message.contains("Compute Engine API"), "{message}");
                assert!(message.contains("compute.googleapis.com"), "{message}");
            }
            other => panic!("expected RemoteServiceUnavailable, got {other:?}"),
        }
    }

    #[test]
    fn iam_permission_denied_stays_access_denied() {
        assert!(matches!(
            map(IAM_DENIED_BODY),
            ErrorData::RemoteAccessDenied { .. }
        ));
    }

    #[test]
    fn unparseable_403_stays_access_denied() {
        assert!(matches!(map("nope"), ErrorData::RemoteAccessDenied { .. }));
    }
}
