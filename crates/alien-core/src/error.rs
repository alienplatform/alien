use alien_error::AlienErrorData;
use serde::{Deserialize, Serialize};

use crate::{Platform, ResourceType};

/// Core error data exposed by the `alien-core` crate.
#[derive(Debug, Clone, AlienErrorData, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorData {
    /// An applicable stack input is missing or violates its declared constraints.
    #[error(
        code = "STACK_INPUT_INVALID",
        message = "Stack input '{input_id}': {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    StackInputInvalid { input_id: String, reason: String },

    /// Two sources give one workload different values of the same environment variable.
    #[error(
        code = "ENVIRONMENT_VARIABLE_CONFLICT",
        message = "Environment variable '{variable}' is set by both {first} and {second} on {shared}. Use two variable names, or separate their targets if they overlap",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    EnvironmentVariableConflict {
        /// Name of the variable.
        variable: String,
        /// The first source, for example "stack input 'apiKey'".
        first: String,
        /// The second source.
        second: String,
        /// The workloads both reach.
        shared: String,
    },

    /// A stack definition field written in authoring shorthand cannot be resolved.
    #[error(
        code = "STACK_DEFINITION_INVALID",
        message = "Invalid {field}: {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    StackDefinitionInvalid {
        /// Authoring path of the field, as the TypeScript SDK names it (for example `dataDisk.size.min`).
        field: String,
        /// Why the value cannot be used.
        reason: String,
    },

    /// Federation metadata cannot safely identify the intended trust or target.
    #[error(
        code = "GCP_FEDERATION_INVALID",
        message = "Invalid GCP federation field '{field}': {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    GcpFederationInvalid { field: String, reason: String },

    /// The image's command identity cannot be resolved safely.
    #[error(
        code = "SANDBOX_IMAGE_USER_INVALID",
        message = "Invalid sandbox image USER '{user}': {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    SandboxImageUserInvalid { user: String, reason: String },
    /// Policy exceeds the portable target-count or canonical JSON size limit.
    #[error(
        code = "SANDBOX_EGRESS_POLICY_TOO_LARGE",
        message = "Sandbox egress policy exceeds {limit}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    SandboxEgressPolicyTooLarge { limit: String },

    /// An egress target cannot be enforced safely.
    #[error(
        code = "SANDBOX_EGRESS_INVALID",
        message = "Invalid sandbox egress target '{target}': {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    SandboxEgressInvalid { target: String, reason: String },

    /// An AWS internet sandbox reached template rendering without the egress gateway.
    #[error(
        code = "SANDBOX_INTERNET_GATEWAY_MISSING",
        message = "Sandbox '{sandbox_id}' declares egress 'internet', which routes through the managed sandbox egress gateway, but this stack has no gateway. Prepare the stack with the deployment preflights before rendering its setup template",
        retryable = "false",
        internal = "false"
    )]
    SandboxInternetGatewayMissing { sandbox_id: String },

    /// A deployment selected resources outside the release's declared choices.
    #[error(
        code = "CONTAINER_RESOURCE_SELECTION_INVALID",
        message = "Invalid {dimension} selection for container '{resource_id}': {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    ContainerResourceSelectionInvalid {
        resource_id: String,
        dimension: String,
        reason: String,
    },
    /// A rendered Helm chart a check refuses: an object it can't read, or one an extension
    /// renders that collides with another.
    #[error(
        code = "RENDERED_CHART_REFUSED",
        message = "{reason}",
        retryable = "false",
        internal = "false"
    )]
    RenderedChartRefused {
        /// Why the chart is refused
        reason: String,
    },

    /// A fallback error when nothing more specific matches.
    #[error(
        code = "GENERIC_ERROR",
        message = "{message}",
        retryable = "true",
        internal = "false"
    )]
    GenericError {
        /// Human-readable description of the error.
        message: String,
    },

    /// Resource type mismatch found during stack operations.
    #[error(
        code = "UNEXPECTED_RESOURCE_TYPE",
        message = "Unexpected resource type for resource '{resource_id}': expected {expected}, but got {actual}",
        retryable = "false",
        internal = "false"
    )]
    UnexpectedResourceType {
        resource_id: String,
        expected: ResourceType,
        actual: ResourceType,
    },

    /// Attempt to update a resource that does not support updates.
    #[error(
        code = "INVALID_RESOURCE_UPDATE",
        message = "Resource '{resource_id}' cannot be updated: {reason}",
        retryable = "false",
        internal = "false"
    )]
    InvalidResourceUpdate { resource_id: String, reason: String },

    /// Worker execution timeout is outside the supported range.
    #[error(
        code = "WORKER_TIMEOUT_INVALID",
        message = "Worker timeoutSeconds must be between 1 and {max_timeout_seconds} seconds, got {timeout_seconds}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    WorkerTimeoutInvalid {
        timeout_seconds: u32,
        max_timeout_seconds: u32,
    },

    /// The resource exists but has not produced any outputs yet.
    #[error(
        code = "RESOURCE_HAS_NO_OUTPUTS",
        message = "Resource '{resource_id}' has no outputs",
        retryable = "true",
        internal = "false"
    )]
    ResourceHasNoOutputs { resource_id: String },

    /// Requested resource absent from the stack state.
    #[error(
        code = "RESOURCE_NOT_FOUND",
        message = "Resource '{resource_id}' not found in stack state. Available resources: {available_resources:?}",
        retryable = "false",
        internal = "false",
        http_status_code = 404
    )]
    ResourceNotFound {
        resource_id: String,
        available_resources: Vec<String>,
    },

    /// Binding configuration is invalid or missing required fields.
    #[error(
        code = "BINDING_CONFIG_INVALID",
        message = "Invalid binding configuration for '{binding_name}': {reason}",
        retryable = "false",
        internal = "false"
    )]
    BindingConfigInvalid {
        binding_name: String,
        reason: String,
    },

    /// Environment variable for binding is missing.
    #[error(
        code = "BINDING_ENV_VAR_MISSING",
        message = "Missing environment variable '{env_var}' for binding '{binding_name}'",
        retryable = "false",
        internal = "false"
    )]
    BindingEnvVarMissing {
        binding_name: String,
        env_var: String,
    },

    /// Failed to parse binding JSON from environment variable.
    #[error(
        code = "BINDING_JSON_PARSE_FAILED",
        message = "Failed to parse binding JSON for '{binding_name}': {reason}",
        retryable = "false",
        internal = "false"
    )]
    BindingJsonParseFailed {
        binding_name: String,
        reason: String,
    },

    /// Unexpected combination of resource statuses when computing stack status.
    #[error(
        code = "UNEXPECTED_RESOURCE_STATUS_COMBINATION",
        message = "Unexpected resource status combination during {operation}: {resource_statuses:?}",
        retryable = "false",
        internal = "true"
    )]
    UnexpectedResourceStatusCombination {
        resource_statuses: Vec<String>,
        operation: String,
    },

    /// External binding type does not match the resource type.
    #[error(
        code = "EXTERNAL_BINDING_TYPE_MISMATCH",
        message = "External binding type mismatch for resource '{resource_id}': expected {expected}, got {actual}",
        retryable = "false",
        internal = "false"
    )]
    ExternalBindingTypeMismatch {
        resource_id: String,
        expected: String,
        actual: String,
    },

    // Presigned request errors
    /// Presigned request has expired.
    #[error(
        code = "PRESIGNED_REQUEST_EXPIRED",
        message = "Presigned request for '{path}' expired at {expired_at}",
        retryable = "false",
        internal = "false"
    )]
    PresignedRequestExpired {
        path: String,
        expired_at: chrono::DateTime<chrono::Utc>,
    },

    /// HTTP request failed.
    #[error(
        code = "HTTP_REQUEST_FAILED",
        message = "HTTP {method} request to '{url}' failed",
        retryable = "true",
        internal = "false"
    )]
    HttpRequestFailed { url: String, method: String },

    /// Operation not supported.
    #[error(
        code = "OPERATION_NOT_SUPPORTED",
        message = "Operation '{operation}' not supported: {reason}",
        retryable = "false",
        internal = "false"
    )]
    OperationNotSupported { operation: String, reason: String },

    /// Setup cannot put a resource where the chosen cluster could use it.
    #[error(
        code = "SETUP_PLACEMENT_UNSUPPORTED",
        message = "{message}",
        retryable = "false",
        internal = "false",
        http_status_code = 422
    )]
    SetupPlacementUnsupported {
        /// What to change, in plain words.
        message: String,
        /// Type of the resource that cannot be placed.
        resource_type: String,
        /// Id of the resource that cannot be placed.
        resource_id: String,
    },

    /// Local filesystem error.
    #[error(
        code = "LOCAL_FILESYSTEM_ERROR",
        message = "Local filesystem error for '{path}' during {operation}",
        retryable = "false",
        internal = "false"
    )]
    LocalFilesystemError { path: String, operation: String },

    /// Feature not enabled.
    #[error(
        code = "FEATURE_NOT_ENABLED",
        message = "Feature '{feature}' is not enabled",
        retryable = "false",
        internal = "false"
    )]
    FeatureNotEnabled { feature: String },

    /// A resource requires setup capabilities unavailable to automatic management.
    #[error(
        code = "AUTOMATIC_SETUP_RESOURCE_UNSUPPORTED",
        message = "Automatic infrastructure management does not support {resource_type} '{resource_id}' on {platform}; use manual setup",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    AutomaticSetupResourceUnsupported {
        resource_type: String,
        resource_id: String,
        platform: Platform,
    },

    /// A sandbox capability is unavailable on the target platform.
    #[error(
        code = "SANDBOX_CAPABILITY_UNSUPPORTED",
        message = "Sandbox capability '{capability}' is not supported on {platform}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    SandboxCapabilityUnsupported {
        /// The capability that was requested
        capability: String,
        /// The platform that does not offer it
        platform: String,
    },

    /// The target platform has no sandbox backend at all.
    #[error(
        code = "SANDBOX_PLATFORM_UNSUPPORTED",
        message = "Sandbox is not available on {platform}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    SandboxPlatformUnsupported {
        /// The platform with no sandbox backend
        platform: String,
    },

    /// A bundle signature or signing key was rejected.
    #[error(
        code = "BUNDLE_SIGNATURE_INVALID",
        message = "Bundle signature invalid: {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    BundleSignatureInvalid {
        /// Why the signature or key was rejected
        reason: String,
    },

    /// A release signing key was rejected.
    #[error(
        code = "RELEASE_SIGNING_KEY_INVALID",
        message = "Release signing key invalid: {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    ReleaseSigningKeyInvalid {
        /// Why the key was rejected
        reason: String,
    },

    /// The stack's signing setting can't become the install's signing settings.
    #[error(
        code = "SIGNING_SETTINGS_INVALID",
        message = "Signing settings invalid: {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    SigningSettingsInvalid {
        /// Why the settings were refused
        reason: String,
    },

    /// A release statement could not be built or signed.
    #[error(
        code = "RELEASE_STATEMENT_INVALID",
        message = "Release statement invalid: {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    ReleaseStatementInvalid {
        /// Why the statement could not be built
        reason: String,
    },

    /// A sandbox capability was refused.
    #[error(
        code = "SANDBOX_CAPABILITY_REFUSED",
        message = "Sandbox capability refused: {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 403
    )]
    SandboxCapabilityRefused {
        /// Why it was refused. Deliberately coarse — it must not reveal which sandboxes exist.
        reason: String,
    },

    /// A sandbox image is too large for the disk of the MicroVM size its limits select.
    #[error(
        code = "SANDBOX_IMAGE_TOO_LARGE",
        message = "Sandbox '{resource_id}' image is {image_size} uncompressed, which does not fit the {disk} disk of the MicroVM its limits select: {advice}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    SandboxImageTooLarge {
        /// The sandbox whose image does not fit
        resource_id: String,
        /// The image's uncompressed size, in deployer-readable units
        image_size: String,
        /// The disk of the selected size, in deployer-readable units
        disk: String,
        /// What to change
        advice: String,
    },

    /// A sandbox limit is missing or not a valid quantity.
    #[error(
        code = "SANDBOX_LIMIT_INVALID",
        message = "Sandbox '{resource_id}' has an invalid {field} limit '{value}': {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    SandboxLimitInvalid {
        /// The sandbox whose limit failed validation
        resource_id: String,
        /// Which limit (cpu, memory, disk, maxProcesses)
        field: String,
        /// The rejected value
        value: String,
        /// Why it was rejected
        reason: String,
    },

    // Commands protocol errors
    /// Invalid Commands envelope.
    #[error(
        code = "INVALID_ENVELOPE",
        message = "Invalid Commands envelope: {message}",
        retryable = "false",
        internal = "false"
    )]
    InvalidEnvelope {
        message: String,
        field: Option<String>,
    },

    /// A command-enabled resource exists but the deployment has no token to
    /// authenticate its command transport.
    #[error(
        code = "COMMAND_TOKEN_MISSING",
        message = "Deployment has command-enabled resource '{resource_id}' but no deployment token to authenticate it: {reason}",
        retryable = "false",
        internal = "false"
    )]
    CommandTokenMissing { resource_id: String, reason: String },

    /// Public URL configuration is invalid.
    #[error(
        code = "PUBLIC_URL_INVALID",
        message = "Invalid public URL for resource '{resource_id}': {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    PublicUrlInvalid { resource_id: String, reason: String },

    /// JSON serialization failed.
    #[error(
        code = "JSON_SERIALIZATION_FAILED",
        message = "Failed to serialize JSON: {reason}",
        retryable = "false",
        internal = "false"
    )]
    JsonSerializationFailed { reason: String },

    /// JSON deserialization failed.
    #[error(
        code = "JSON_DESERIALIZATION_FAILED",
        message = "Failed to deserialize JSON: {reason}",
        retryable = "false",
        internal = "false"
    )]
    JsonDeserializationFailed { reason: String },

    /// Distribution template serialization failed.
    #[error(
        code = "TEMPLATE_SERIALIZATION_FAILED",
        message = "Failed to serialize {format} template: {reason}",
        retryable = "false",
        internal = "true"
    )]
    TemplateSerializationFailed { format: String, reason: String },

    /// A management ExternalId is not 32 to 128 ASCII letters and digits.
    #[error(
        code = "MANAGEMENT_EXTERNAL_ID_INVALID",
        message = "Management ExternalId must be 32 to 128 ASCII letters and digits (got {length} characters)",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    ManagementExternalIdInvalid {
        /// Length of the rejected value. The value itself is never echoed.
        length: usize,
    },

    /// A role ARN a setup template is told to accept as its managing role is
    /// not an IAM role ARN.
    #[error(
        code = "MANAGING_ROLE_ARN_INVALID",
        message = "Managing role ARN '{arn}' is not an IAM role ARN (arn:<partition>:iam::<account>:role/<name>)",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    ManagingRoleArnInvalid {
        /// The rejected ARN.
        arn: String,
    },

    /// ImportData did not match the registered typed payload.
    #[error(
        code = "IMPORT_DATA_INVALID",
        message = "Invalid ImportData for resource '{resource_id}' ({resource_type}) on {platform}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    ImportDataInvalid {
        resource_id: String,
        resource_type: ResourceType,
        platform: Platform,
    },

    /// No registry implementation exists for a resource/platform pair.
    #[error(
        code = "IMPORT_REGISTRATION_MISSING",
        message = "Missing {registration_kind} registration for resource type '{resource_type}' on {platform}",
        retryable = "false",
        internal = "true"
    )]
    ImportRegistrationMissing {
        resource_type: ResourceType,
        platform: Platform,
        registration_kind: String,
    },

    /// ImportData schema serialization failed.
    #[error(
        code = "IMPORT_SCHEMA_SERIALIZATION_FAILED",
        message = "Failed to serialize ImportData schema",
        retryable = "false",
        internal = "true"
    )]
    ImportSchemaSerializationFailed,
}

pub type Result<T> = alien_error::Result<T, ErrorData>;
