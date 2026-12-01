//! Credential failures need stricter retry decisions than general resource reconciliation.

use alien_error::AlienError;

/// Preserve transport failures and throttling while refusing credential/configuration denials.
/// Generic provider wrappers can override retryability, so inspect the typed source chain.
pub(crate) fn classify_credential_error(mut error: AlienError) -> AlienError {
    let mut current = Some(&error);
    let mut retryable = None;
    while let Some(cause) = current {
        retryable = match cause.code.as_str() {
            "REMOTE_ACCESS_DENIED" | "REMOTE_RESOURCE_NOT_FOUND" | "REMOTE_ACCESS_INVALID" => {
                Some(false)
            }
            // `ClientConfig::from_env` wraps the platform loader's error in this code. The
            // wrapper alone says nothing about retryability, so look at its cause; a wrapper
            // without a cause is a real configuration error.
            "INVALID_CLIENT_CONFIG" | "INVALID_client_config" if cause.source.is_none() => {
                Some(false)
            }
            "RATE_LIMIT_EXCEEDED"
            | "REMOTE_SERVICE_UNAVAILABLE"
            | "TIMEOUT"
            | "HTTP_REQUEST_FAILED" => Some(true),
            // Authentication wrappers can contain transport failures or token HTTP
            // responses. Only a wrapper without a more specific cause is permanent.
            "AUTHENTICATION_ERROR" if cause.source.is_none() => Some(false),
            "HTTP_RESPONSE_ERROR" | "REMOTE_REQUEST_REJECTED" => cause
                .context
                .as_ref()
                .and_then(|context| context.get("http_status"))
                .and_then(serde_json::Value::as_u64)
                .map(|status| status >= 500 || matches!(status, 408 | 429)),
            "INFRASTRUCTURE_ERROR"
                if cause
                    .context
                    .as_ref()
                    .and_then(|context| context.get("operation"))
                    .and_then(serde_json::Value::as_str)
                    == Some("find_remote_stack_management") =>
            {
                Some(false)
            }
            _ => None,
        };
        if retryable.is_some() {
            break;
        }
        current = cause.source.as_deref();
    }
    if let Some(retryable) = retryable {
        error.retryable = retryable;
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_core::Platform;
    use alien_error::ContextError;

    fn http_error(status: u16) -> AlienError {
        AlienError::new(alien_azure_clients::ErrorData::HttpResponseError {
            message: "synthetic credential rejection".to_string(),
            url: "http://localhost/token".to_string(),
            http_status: status,
            http_request_text: None,
            http_response_text: None,
        })
        .into_generic()
    }

    #[test]
    fn config_wrapper_defers_to_its_cause() {
        use alien_client_core::ErrorData as Wrapper;
        use alien_error::Context;
        let wrap = |cause: AlienError| {
            Err::<(), _>(cause)
                .context(Wrapper::InvalidClientConfig {
                    message: "Failed to create client configuration".to_string(),
                    errors: None,
                })
                .unwrap_err()
                .into_generic()
        };
        let transient = AlienError::new(alien_aws_clients::ErrorData::RemoteServiceUnavailable {
            message: "token request failed with HTTP 404".to_string(),
        })
        .into_generic();
        assert!(classify_credential_error(wrap(transient)).retryable);
        let permanent = AlienError::new(alien_aws_clients::ErrorData::InvalidClientConfig {
            message: "token request failed with HTTP 403".to_string(),
            errors: None,
        })
        .into_generic();
        assert!(!classify_credential_error(wrap(permanent)).retryable);
    }

    #[test]
    fn credential_classification_preserves_provider_failures_and_transport_retries() {
        let cases = [
            (
                Platform::Aws,
                AlienError::new(alien_aws_clients::ErrorData::RemoteAccessDenied {
                    resource_type: "STS role".to_string(),
                    resource_name: "synthetic".to_string(),
                    message: "permission denied".to_string(),
                })
                .into_generic(),
                false,
            ),
            (Platform::Gcp, http_error(403), false),
            (Platform::Azure, http_error(401), false),
            (Platform::Azure, http_error(403), false),
            (Platform::Azure, http_error(429), true),
            (Platform::Gcp, http_error(503), true),
            (
                Platform::Aws,
                AlienError::new(alien_aws_clients::ErrorData::Timeout {
                    message: "synthetic timeout".to_string(),
                })
                .into_generic(),
                true,
            ),
            (
                Platform::Gcp,
                AlienError::new(alien_infra::ErrorData::InfrastructureError {
                    message: "missing setup outputs".to_string(),
                    operation: Some("find_remote_stack_management".to_string()),
                    resource_id: None,
                })
                .into_generic(),
                false,
            ),
            // AWS commonly reports throttling with HTTP 400. Its typed category wins.
            (
                Platform::Aws,
                http_error(400)
                    .context(alien_aws_clients::ErrorData::RateLimitExceeded {
                        message: "synthetic throttling".to_string(),
                    })
                    .into_generic(),
                true,
            ),
            // The metadata proxy answering 404/5xx/429 or being unreachable right after the
            // manager starts: the IMDS loader's wrapper must not make the failure permanent.
            (
                Platform::Aws,
                AlienError::new(alien_aws_clients::ErrorData::RemoteServiceUnavailable {
                    message: "AWS IMDSv2 token request failed with HTTP 404 Not Found".to_string(),
                })
                .into_generic(),
                true,
            ),
            (
                Platform::Aws,
                AlienError::new(alien_aws_clients::ErrorData::HttpRequestFailed {
                    message: "Failed to request AWS IMDSv2 token".to_string(),
                })
                .into_generic(),
                true,
            ),
            // A real metadata misconfiguration (for example HTTP 403) stays permanent.
            (
                Platform::Aws,
                AlienError::new(alien_aws_clients::ErrorData::InvalidClientConfig {
                    message: "AWS IMDSv2 token request failed with HTTP 403 Forbidden".to_string(),
                    errors: None,
                })
                .into_generic(),
                false,
            ),
        ];
        for (platform, source, retryable) in cases {
            let wrapped = source
                .context(crate::error::ErrorData::CredentialMaterializationFailed {
                    platform,
                    purpose: "test source classification".to_string(),
                })
                .into_generic();
            let classified = classify_credential_error(wrapped.clone());
            assert_eq!(classified.retryable, retryable, "{platform}: {classified}");
            assert_eq!(
                classified.source, wrapped.source,
                "keep the original error chain"
            );
        }
    }
}
