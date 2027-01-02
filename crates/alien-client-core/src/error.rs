use alien_error::{AlienError, AlienErrorData, ContextError};
use serde::{Deserialize, Serialize};

/// Put an error in context and keep whether asking again can help.
///
/// For a context that says "the configuration is invalid" around work that also asks a service,
/// such as a metadata endpoint: a caller that retries must still see that the failure passes.
pub fn in_context<M>(error: AlienError<ErrorData>, context: M) -> AlienError<M>
where
    M: AlienErrorData + Clone + std::fmt::Debug + Serialize,
{
    let retryable = error.retryable;
    let mut error = error.context(context);
    error.retryable = retryable;
    error
}

/// Represents common infrastructure errors across multiple cloud platforms.
#[derive(Debug, Clone, AlienErrorData, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorData {
    /// Invalid or malformed platform configuration.
    #[error(
        code = "INVALID_client_config",
        message = "Invalid platform configuration: {message}",
        retryable = "false",
        internal = "false"
    )]
    InvalidClientConfig {
        /// Human-readable description of the configuration issue
        message: String,
        /// Additional error details if available
        errors: Option<String>,
    },

    /// Authentication with cloud provider failed.
    #[error(
        code = "AUTHENTICATION_ERROR",
        message = "Authentication failed: {message}",
        retryable = "true",
        internal = "false"
    )]
    AuthenticationError {
        /// Human-readable description of the authentication failure
        message: String,
    },

    /// The manager answered a runtime credential exchange with a refusal (a 4xx status).
    ///
    /// Unlike a transport failure or a server error, asking again gives the same answer until an
    /// operator changes the grant, so it is not retried.
    #[error(
        code = "RUNTIME_AUTHORITY_REFUSED",
        message = "Runtime authority refused: {message}",
        retryable = "false",
        internal = "false"
    )]
    RuntimeAuthorityRefused {
        /// What the manager answered
        message: String,
    },

    /// The requested resource does not exist.
    #[error(
        code = "REMOTE_RESOURCE_NOT_FOUND",
        message = "{resource_type} '{resource_name}' not found",
        retryable = "true",
        internal = "false",
        http_status_code = 404
    )]
    RemoteResourceNotFound {
        /// Type of the resource that was not found
        resource_type: String,
        /// Name of the resource that was not found
        resource_name: String,
    },

    /// An existing cloud object does not belong to the runtime resource being written.
    #[error(
        code = "EXISTING_CLOUD_RESOURCE_NOT_OWNED",
        message = "{object} is not managed by this deployment's runtime resource '{resource_id}'; reconcile ownership in setup before changing it.",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    ExistingCloudResourceNotOwned { resource_id: String, object: String },

    /// Operation conflicts with current resource state (e.g., resource already exists, concurrent modifications, etag mismatch).
    #[error(
        code = "REMOTE_RESOURCE_CONFLICT",
        message = "Conflict with {resource_type} '{resource_name}': {message}",
        retryable = "true",
        internal = "false"
    )]
    RemoteResourceConflict {
        /// Type of the resource that has a conflict
        resource_type: String,
        /// Name of the resource that has a conflict
        resource_name: String,
        /// Human-readable description of the specific conflict
        message: String,
    },

    /// Access denied due to insufficient permissions.
    #[error(
        code = "REMOTE_ACCESS_DENIED",
        message = "Access denied to {resource_type} '{resource_name}'",
        retryable = "true",
        internal = "false"
    )]
    RemoteAccessDenied {
        /// Type of the resource access was denied to
        resource_type: String,
        /// Name of the resource access was denied to
        resource_name: String,
    },

    /// Request rate limit exceeded.
    #[error(
        code = "RATE_LIMIT_EXCEEDED",
        message = "Rate limit exceeded: {message}",
        retryable = "true",
        internal = "false"
    )]
    RateLimitExceeded {
        /// Human-readable description of the rate limit context
        message: String,
    },

    /// Operation exceeded the allowed timeout.
    #[error(
        code = "TIMEOUT",
        message = "Operation timed out: {message}",
        retryable = "true",
        internal = "false"
    )]
    Timeout {
        /// Human-readable description of what operation timed out
        message: String,
    },

    /// Service is temporarily unavailable.
    #[error(
        code = "REMOTE_SERVICE_UNAVAILABLE",
        message = "Service unavailable: {message}",
        retryable = "true",
        internal = "false"
    )]
    RemoteServiceUnavailable {
        /// Human-readable description of the service unavailability
        message: String,
    },

    /// Quota or resource limits have been exceeded.
    #[error(
        code = "QUOTA_EXCEEDED",
        message = "Quota exceeded: {message}",
        retryable = "true",
        internal = "false"
    )]
    QuotaExceeded {
        /// Human-readable description of what quota was exceeded
        message: String,
    },

    /// A resource reached the provider's cap on how many versions it can hold. Waiting does not
    /// clear it: a version has to be deleted, so a blind retry only repeats the refusal.
    #[error(
        code = "VERSION_LIMIT_EXCEEDED",
        message = "Version limit reached: {message}",
        retryable = "false",
        internal = "false"
    )]
    VersionLimitExceeded {
        /// Human-readable description of the limit and the resource that reached it
        message: String,
    },

    /// A remote asynchronous operation finished unsuccessfully; its handle cannot recover.
    /// Retrying the issuing handler can reissue the operation, so preserve executor retries.
    /// Callers that persist handles must recognize this variant and stop polling the old handle.
    #[error(
        code = "REMOTE_OPERATION_FAILED",
        message = "{operation} for '{resource_name}' finished with status {status}: {message}",
        retryable = "true",
        internal = "true"
    )]
    RemoteOperationFailed {
        /// Operation that finished unsuccessfully.
        operation: String,
        /// Resource associated with the operation.
        resource_name: String,
        /// Terminal status reported by the provider.
        status: String,
        /// Provider error code, when supplied.
        provider_code: Option<String>,
        /// Provider diagnostics, including its message and any nested error details.
        message: String,
    },

    /// Network or request-level failure when sending HTTP request.
    #[error(
        code = "HTTP_REQUEST_FAILED",
        message = "{message}",
        retryable = "true",
        internal = "false"
    )]
    HttpRequestFailed {
        /// Human-readable description of the HTTP request failure
        message: String,
    },

    /// Body cleanup failed after the service accepted the request.
    #[error(
        code = "HTTP_RESPONSE_BODY_READ_FAILED",
        message = "HTTP {http_status} succeeded, but its response body could not be read",
        retryable = "false",
        internal = "false",
        hint = "The request was already accepted. Check the remote state before retrying."
    )]
    HttpResponseBodyReadFailed {
        /// Successful HTTP status received before the body read failed.
        http_status: u16,
    },

    /// HTTP request succeeded but returned a non-success status code.
    #[error(
        code = "HTTP_RESPONSE_ERROR",
        message = "{message}",
        retryable = "true",
        internal = "true"
    )]
    HttpResponseError {
        /// Human-readable description of the HTTP response error
        message: String,
        /// The URL that returned the error
        url: String,
        /// HTTP status code returned
        http_status: u16,
        // Request body text
        http_request_text: Option<String>,
        /// Response body text if available
        http_response_text: Option<String>,
    },

    /// The cloud service rejected the request and returned its own error code and message.
    ///
    /// Unlike [`ErrorData::HttpResponseError`], this is safe to show to users: it holds only the
    /// service's code and message, never the request body or the raw response. Wrap the internal
    /// `HttpResponseError` with it so those stay available for debugging. Retryability comes from
    /// that source, because some rejections are transient (for example, an S3 bucket notification
    /// whose target permission has not propagated yet). Only use it for a service whose error
    /// messages don't echo submitted values; some APIs repeat request fields, including secrets.
    #[error(
        code = "REMOTE_REQUEST_REJECTED",
        message = "{service} rejected the request ({provider_code}): {message}",
        retryable = "inherit",
        internal = "false"
    )]
    RemoteRequestRejected {
        /// Cloud service that rejected the request (e.g. "S3")
        service: String,
        /// HTTP status code the service returned
        http_status: u16,
        /// The service's error code (e.g. "InvalidArgument")
        provider_code: String,
        /// The service's error message
        message: String,
    },

    /// Failure during signing of an HTTP request (e.g., AWS SigV4).
    #[error(
        code = "REQUEST_SIGN_ERROR",
        message = "Request signing failed: {message}",
        retryable = "true",
        internal = "true"
    )]
    RequestSignError {
        /// Human-readable description of the signing failure
        message: String,
    },

    /// An extension's interceptor failed, or made a change Alien refuses. The same request fails
    /// the same way again, so it is final, unless the interceptor marked a failure before the
    /// call was sent retryable, as a hook stopped at its deadline is.
    #[error(
        code = "INTERCEPTOR_FAILED",
        message = "Extension '{extension}' failed the call: {message}",
        retryable = "false",
        internal = "false"
    )]
    InterceptorFailed {
        /// The extension whose interceptor failed
        extension: String,
        /// What the interceptor did wrong
        message: String,
    },

    /// A client with interceptors refused to send its credential to an origin other than its
    /// own endpoint, such as one a rewritten response named.
    #[error(
        code = "DESTINATION_REFUSED",
        message = "Refused to send a signed request to {url}: this client signs only for {endpoint}",
        retryable = "false",
        internal = "false"
    )]
    DestinationRefused {
        /// Origin the request was addressed to
        url: String,
        /// Origin of the client's configured endpoint
        endpoint: String,
    },

    /// Catch-all error
    #[error(
        code = "GENERIC_ERROR",
        message = "{message}",
        retryable = "true",
        internal = "true"
    )]
    GenericError {
        /// Human-readable description of the error
        message: String,
    },

    /// Invalid or malformed input parameters provided to the operation.
    #[error(
        code = "INVALID_INPUT",
        message = "Invalid input: {message}",
        retryable = "false",
        internal = "false"
    )]
    InvalidInput {
        /// Human-readable description of what input was invalid
        message: String,
        /// Optional field name that was invalid
        field_name: Option<String>,
    },

    /// Failed to serialize or deserialize data.
    #[error(
        code = "SERIALIZATION_ERROR",
        message = "Serialization failed: {message}",
        retryable = "false",
        internal = "true"
    )]
    SerializationError {
        /// Human-readable description of the serialization failure
        message: String,
    },

    /// Failed to load or parse kubeconfig file.
    #[error(
        code = "KUBECONFIG_ERROR",
        message = "Kubeconfig error: {message}",
        retryable = "false",
        internal = "false"
    )]
    KubeconfigError {
        /// Human-readable description of the kubeconfig error
        message: String,
    },

    /// Failed to load data from base64 or file.
    #[error(
        code = "DATA_LOAD_ERROR",
        message = "Failed to load data: {message}",
        retryable = "false",
        internal = "false"
    )]
    DataLoadError {
        /// Human-readable description of the data loading failure
        message: String,
    },
}

/// Convenient alias with default error type `ErrorData`. Allows callers to override the
/// error type when needed while still accepting the common single-generic form `Result<T>`.
pub type Result<T, E = ErrorData> = alien_error::Result<T, E>;

/// Convenience alias representing a constructed AlienError with our `ErrorData` payload.
pub type Error = alien_error::AlienError<ErrorData>;
