use alien_core::{Platform, ResourceType};
use alien_error::{AlienError, AlienErrorData};
use serde::{Deserialize, Serialize};

/// Represents application-specific errors for alien-infra.
#[derive(Debug, Clone, AlienErrorData, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorData {
    /// Controller state version is outside this binary's supported range.
    #[error(
        code = "INCOMPATIBLE_CONTROLLER_STATE",
        message = "Controller state version {found_version} for '{controller_type}' is not supported; this binary supports {min_supported_version} through {current_version}. {repair}",
        retryable = "false",
        internal = "false"
    )]
    IncompatibleControllerState {
        controller_type: String,
        found_version: u32,
        min_supported_version: u32,
        current_version: u32,
        repair: String,
        resource_id: Option<String>,
    },

    /// A checked cloud quota filled after the preflight read.
    #[cfg(any(feature = "aws", feature = "gcp"))]
    #[error(
        code = "CLOUD_QUOTA_EXCEEDED",
        message = "Cloud quota exceeded: {message}",
        retryable = "false",
        internal = "false"
    )]
    CloudQuotaExceeded {
        /// The same identity reported by the runtime quota check.
        quota: alien_preflights::quotas::QuotaIdentity,
        /// Provider failure with scope and quota increase guidance.
        message: String,
    },

    /// Direct setup cannot add an internet sandbox's dedicated subnets to the default VPC.
    #[error(
        code = "SANDBOX_INTERNET_DEFAULT_VPC_UNSUPPORTED",
        message = "Sandbox '{resource_id}' uses internet egress, which needs private subnets, and the account's default VPC has only public subnets. Set the network to create or byo-vpc-aws.",
        retryable = "false",
        internal = "false"
    )]
    SandboxInternetDefaultVpcUnsupported { resource_id: String },

    /// Direct deploy builds an internet sandbox's network only in a VPC it creates.
    #[error(
        code = "SANDBOX_INTERNET_DIRECT_EXISTING_VPC_UNSUPPORTED",
        message = "Sandbox '{resource_id}' uses internet egress, which AWS direct deploy supports only in a VPC it creates. To use an existing VPC, deploy with CloudFormation or Terraform and provide SandboxSubnetIds, SandboxGatewaySubnetIds and SandboxGatewaySubnetCidrs, or let direct deploy create a new VPC.",
        retryable = "false",
        internal = "false"
    )]
    SandboxInternetDirectExistingVpcUnsupported { resource_id: String },

    /// A direct setup would create a resource without the customer-managed key it names.
    #[error(
        code = "KEY_CONSUMER_UNSUPPORTED_IN_DIRECT_SETUP",
        message = "Storage '{resource_id}' is encrypted with key '{key_id}', which a direct setup does not apply to storage yet. Nothing was created. Deploy with CloudFormation or Terraform to encrypt storage with a key.",
        retryable = "false",
        internal = "false"
    )]
    KeyConsumerUnsupportedInDirectSetup { resource_id: String, key_id: String },

    /// A local daemon keeps exiting right after it starts.
    #[error(
        code = "DAEMON_CRASH_LOOP",
        message = "Daemon '{resource_id}' exited {exits} times within {window_secs} seconds of starting. Last exit: {reason}. Last stderr lines: {stderr}",
        retryable = "false",
        internal = "false"
    )]
    DaemonCrashLoop {
        /// The daemon's resource ID
        resource_id: String,
        /// How many quick exits in a row
        exits: u32,
        /// A run shorter than this counts as a quick exit
        window_secs: u64,
        /// How the last process ended, for example its exit code
        reason: String,
        /// The last lines the process wrote to stderr
        stderr: String,
    },

    /// Resource configuration validation failed.
    #[error(
        code = "RESOURCE_CONFIG_INVALID",
        message = "Resource configuration validation failed: {message}",
        retryable = "false",
        internal = "false"
    )]
    ResourceConfigInvalid {
        /// Human-readable description of the validation failure
        message: String,
        /// ID of the resource that failed validation
        resource_id: Option<String>,
    },

    /// The install holds signing settings, but the deployment config it was handed has none, so
    /// rendering its management permissions would treat a protected install as unprotected.
    #[error(
        code = "SIGNING_SETTINGS_MISSING_FROM_CONFIG",
        message = "Resource '{resource_id}' belongs to a protected install (signing settings at '{settings_location}'), but the deployment config has no signing settings",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    SigningSettingsMissingFromConfig {
        /// The resource whose permissions were about to be rendered
        resource_id: String,
        /// Where the install's signing settings are
        settings_location: String,
    },

    /// A protected install's verifier refused to apply the release to a resource.
    #[error(
        code = "RELEASE_REFUSED_BY_VERIFIER",
        message = "The install's verifier '{verifier}' refused to apply the release to '{resource_id}': {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 403
    )]
    ReleaseRefusedByVerifier {
        /// The resource the release was applied to
        resource_id: String,
        /// The verifier that refused, `<prefix>-verifier`
        verifier: String,
        /// The verifier's reason, as it gave it
        reason: String,
    },

    /// A protected install's verifier answered with a failure that isn't a refusal, such as a
    /// cloud call that failed or a write that raced another; applying again may succeed.
    #[error(
        code = "VERIFIER_FAILED",
        message = "The install's verifier '{verifier}' failed to apply the release to '{resource_id}' ({code}): {reason}",
        retryable = "true",
        internal = "false",
        http_status_code = 502
    )]
    VerifierFailed {
        /// The resource the release was applied to
        resource_id: String,
        /// The verifier, `<prefix>-verifier`
        verifier: String,
        /// The verifier's error code, or the cloud's when the verifier didn't answer
        code: String,
        /// What the verifier reported
        reason: String,
    },

    /// A required vault-native deployer secret is not in the deployment's
    /// secrets vault, so the workload does not start.
    #[error(
        code = "DEPLOYER_SECRET_MISSING",
        message = "missing: {label} (no value at '{secret_name}' in the deployment's secrets vault)",
        retryable = "true",
        internal = "false"
    )]
    DeployerSecretMissing {
        /// The stack input's label
        label: String,
        /// Name the deployer writes the value under
        secret_name: String,
    },

    /// A resource to delete has no controller state, and its record doesn't show it was adopted
    /// from a binding, so nothing tells whether releasing it is safe.
    #[error(
        code = "RESOURCE_PROVENANCE_UNKNOWN",
        message = "Can't delete '{resource_id}': it has no controller state and its record doesn't say it was adopted from a binding. It is most likely a binding supplied where the deployment was installed (a Helm value or the chart's database), recorded before bindings were recorded, so Alien can't tell whether releasing it is safe. Nothing was deleted",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    ResourceProvenanceUnknown {
        /// ID of the resource that can't be deleted or released
        resource_id: String,
    },

    /// A resource adopted from a binding must change, but this executor doesn't have the binding.
    #[error(
        code = "EXTERNAL_BINDING_MISSING",
        message = "Can't update '{resource_id}': it was adopted from a binding this run doesn't have. A binding supplied where the deployment was installed (a Helm value or the chart's database) is known only there, so apply the change there",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    ExternalBindingMissing {
        /// ID of the adopted resource that can't be updated
        resource_id: String,
    },

    /// Resource state serialization or deserialization failed.
    #[error(
        code = "RESOURCE_STATE_SERIALIZATION_FAILED",
        message = "Resource state serialization failed for '{resource_id}': {message}",
        retryable = "false",
        internal = "true"
    )]
    ResourceStateSerializationFailed {
        /// ID of the resource whose state failed to serialize/deserialize
        resource_id: String,
        /// Human-readable description of the serialization failure
        message: String,
    },

    /// Circular dependency detected in resource dependency graph.
    #[error(
        code = "CIRCULAR_DEPENDENCY_DETECTED",
        message = "Circular dependency detected in resource graph involving: {resource_ids:?}",
        retryable = "false",
        internal = "false"
    )]
    CircularDependencyDetected {
        /// List of resource IDs involved in the circular dependency
        resource_ids: Vec<String>,
    },

    /// Required dependency resource not found in stack configuration.
    #[error(
        code = "DEPENDENCY_NOT_FOUND",
        message = "Resource '{resource_id}' depends on '{dependency_id}' which is not defined in the stack",
        retryable = "false",
        internal = "false"
    )]
    DependencyNotFound {
        /// ID of the resource that has the dependency
        resource_id: String,
        /// ID of the missing dependency resource
        dependency_id: String,
    },

    /// Resource depends on another resource that was filtered out by lifecycle filter.
    #[error(
        code = "FILTERED_DEPENDENCY_CONFLICT",
        message = "Resource '{resource_id}' depends on '{dependency_id}' which is excluded by the lifecycle filter",
        retryable = "false",
        internal = "false"
    )]
    FilteredDependencyConflict {
        /// ID of the resource that has the dependency
        resource_id: String,
        /// ID of the dependency that was filtered out
        dependency_id: String,
    },

    /// Dependency resource is not ready for consumption.
    #[error(
        code = "DEPENDENCY_NOT_READY",
        message = "Resource '{resource_id}' depends on '{dependency_id}' which is not yet ready",
        retryable = "true",
        internal = "false"
    )]
    DependencyNotReady {
        /// ID of the resource waiting for the dependency
        resource_id: String,
        /// ID of the dependency that's not ready
        dependency_id: String,
    },

    /// Persisted resource state is missing lifecycle ownership metadata.
    #[error(
        code = "RESOURCE_LIFECYCLE_MISSING",
        message = "Resource '{resource_id}' is missing lifecycle metadata required for scoped deletion",
        retryable = "false",
        internal = "false"
    )]
    ResourceLifecycleMissing {
        /// ID of the resource missing lifecycle metadata
        resource_id: String,
    },

    /// Duplicate resource ID detected in stack configuration.
    #[error(
        code = "DUPLICATE_RESOURCE_ID",
        message = "Duplicate resource ID '{resource_id}' found in stack configuration",
        retryable = "false",
        internal = "false"
    )]
    DuplicateResourceId {
        /// The duplicate resource ID
        resource_id: String,
    },

    /// Controller received unexpected resource type.
    #[error(
        code = "CONTROLLER_RESOURCE_TYPE_MISMATCH",
        message = "Controller expected resource type '{expected}' but received '{actual}' for resource '{resource_id}'",
        retryable = "false",
        internal = "true"
    )]
    ControllerResourceTypeMismatch {
        /// The expected resource type
        expected: ResourceType,
        /// The actual resource type received
        actual: ResourceType,
        /// ID of the resource with the type mismatch
        resource_id: String,
    },

    /// Controller received unexpected internal state type.
    #[error(
        code = "CONTROLLER_STATE_TYPE_MISMATCH",
        message = "Controller expected state type '{expected}' but received different type for resource '{resource_id}'",
        retryable = "false",
        internal = "true"
    )]
    ControllerStateTypeMismatch {
        /// The expected state type name
        expected: String,
        /// ID of the resource with the state type mismatch
        resource_id: String,
    },

    /// No controller available for the specified resource type and platform combination.
    #[error(
        code = "CONTROLLER_NOT_AVAILABLE",
        message = "No controller available for resource type '{resource_type}' on platform '{platform}'",
        retryable = "false",
        internal = "false"
    )]
    ControllerNotAvailable {
        /// The resource type that needs a controller
        resource_type: ResourceType,
        /// The platform where the controller is needed
        platform: Platform,
    },

    /// A custom resource's extension ships a controller that this process has not loaded.
    #[error(
        code = "EXTENSION_CONTROLLER_NOT_LOADED",
        message = "The controller of extension '{extension}' for {resource_type} on {platform} can't run: this process has not loaded the extension's controller",
        retryable = "false",
        internal = "false"
    )]
    ExtensionControllerNotLoaded {
        /// The extension that ships the controller
        extension: String,
        /// The custom resource type
        resource_type: ResourceType,
        /// The platform the controller is for
        platform: Platform,
    },

    /// Stack execution reached maximum steps without completing.
    #[error(
        code = "EXECUTION_MAX_STEPS_REACHED",
        message = "Stack execution reached maximum steps ({max_steps}) without completion. Pending resources: {pending_resources:?}",
        retryable = "false",
        internal = "false"
    )]
    ExecutionMaxStepsReached {
        /// Maximum number of steps that were allowed
        max_steps: u64,
        /// List of resource IDs that were still pending
        pending_resources: Vec<String>,
    },

    /// Stack execution step failed unexpectedly.
    #[error(
        code = "EXECUTION_STEP_FAILED",
        message = "Stack execution step failed: {message}",
        retryable = "true",
        internal = "false"
    )]
    ExecutionStepFailed {
        /// Human-readable description of the execution failure
        message: String,
        /// ID of the resource that caused the failure, if applicable
        resource_id: Option<String>,
    },

    /// A polling handler exhausted its Stay budget without the condition being met.
    #[error(
        code = "RESOURCE_POLLING_TIMEOUT",
        message = "Polling timed out after {max_times} attempts in state '{state}'",
        retryable = "false",
        internal = "false",
        http_status_code = 500
    )]
    PollingTimeout {
        /// The controller state that was being polled when the timeout occurred
        state: String,
        /// The maximum number of Stay attempts that were allowed
        max_times: u32,
    },

    /// The delete half of a replace was denied; the replace waits for an explicit retry.
    #[error(
        code = "REPLACE_DELETE_DENIED",
        message = "Cannot replace '{resource_id}': {message}",
        retryable = "false",
        internal = "false",
        http_status_code = 403
    )]
    ReplaceDeleteDenied {
        /// The resource being replaced
        resource_id: String,
        /// What was denied and what to do
        message: String,
    },

    /// A delete step gave up on a cloud object that other objects still depend on.
    #[error(
        code = "RESOURCE_DELETE_BLOCKED",
        message = "Cannot delete {object} of resource '{resource_id}'; still in use by: {blockers}",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    ResourceDeleteBlocked {
        /// The resource being deleted
        resource_id: String,
        /// The cloud object that cannot be deleted yet
        object: String,
        /// What still holds it, with enough detail to find it
        blockers: String,
    },

    /// The management identity lacks a grant that only rerunning the installation's setup adds.
    ///
    /// Not retryable: the grant cannot appear by itself. See [`requires_setup_rerun`] for how
    /// a setup run resumes the failed step.
    #[error(
        code = "MANAGEMENT_PERMISSION_MISSING",
        message = "Cannot {operation} for resource '{resource_id}': the installation's management role is not allowed {action}. Rerun the installation's setup to grant it",
        retryable = "false",
        internal = "false",
        http_status_code = 403
    )]
    ManagementPermissionMissing {
        /// The resource whose step was denied
        resource_id: String,
        /// What the step was doing, such as "grow EBS volume vol-1"
        operation: String,
        /// The denied cloud action, such as "ec2:DescribeVolumesModifications"
        action: String,
    },

    /// Setup-owned configuration, such as who may assume a workload role, does not allow the
    /// step, and only rerunning the installation's setup rewrites it.
    ///
    /// Not retryable: runtime credentials cannot change it. See [`requires_setup_rerun`].
    #[error(
        code = "SETUP_RERUN_REQUIRED",
        message = "Resource '{resource_id}' cannot continue until the installation's setup runs again: {message}",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    SetupRerunRequired {
        /// The resource whose step cannot continue
        resource_id: String,
        /// What setup must change, naming the setup-owned objects involved
        message: String,
    },

    /// The management grant needs more managed policies than one IAM role can hold.
    ///
    /// Not retryable: the grant is the same on every attempt.
    #[error(
        code = "MANAGEMENT_POLICIES_EXCEED_ROLE_LIMIT",
        message = "The management permissions for resource '{resource_id}' need {policy_count} managed IAM policies, more than the {limit} Alien attaches to one role. AWS allows 20 by default.",
        retryable = "false",
        internal = "false"
    )]
    ManagementPoliciesExceedRoleLimit {
        /// The resource whose role would hold the policies
        resource_id: String,
        /// How many managed policies the grant packs into
        policy_count: usize,
        /// The most Alien attaches to one role
        limit: usize,
    },

    /// A cloud provider limit refuses the step until a later time, which the message names.
    ///
    /// Not retryable: retrying before that time fails the same way.
    #[error(
        code = "CLOUD_LIMIT_REACHED",
        message = "Cannot {operation} for resource '{resource_id}': {message}",
        retryable = "false",
        internal = "false",
        http_status_code = 429
    )]
    CloudLimitReached {
        /// The resource whose step was refused
        resource_id: String,
        /// What the step was doing, such as "grow EBS volume vol-1"
        operation: String,
        /// The provider's explanation, including when the step may run again
        message: String,
    },

    /// A workload update was accepted, but its rollout was not confirmed before the wait ended.
    ///
    /// The accepted configuration stays desired downstream, so the rollout can still complete
    /// later. Retrying the update checks it again.
    #[error(
        code = "ROLLOUT_UNCONFIRMED",
        message = "The update to '{resource_id}' was accepted, but its rollout was not confirmed in time. It may still complete once the workload's machines can receive it. Retry to check again.",
        retryable = "false",
        internal = "false"
    )]
    RolloutUnconfirmed {
        /// ID of the resource whose update was accepted
        resource_id: String,
    },

    /// The cloud provider reported that a create or update of the resource failed.
    ///
    /// Not retryable: the provider keeps reporting the same failure until the cause is fixed
    /// and the resource is changed again.
    #[error(
        code = "CLOUD_RESOURCE_FAILED",
        message = "{operation} of '{resource_id}' failed: {reason}",
        retryable = "false",
        internal = "false"
    )]
    CloudResourceFailed {
        /// The resource whose operation failed
        resource_id: String,
        /// What was being waited for, such as "Lambda function create"
        operation: String,
        /// The provider's failure status and reason
        reason: String,
    },

    /// A bounded wait for a cloud resource ended before the resource was ready.
    ///
    /// The provider may still finish the operation; retrying the step waits again.
    #[error(
        code = "CLOUD_RESOURCE_WAIT_TIMEOUT",
        message = "Timed out after {waited_seconds}s (limit {limit_seconds}s) waiting for {operation} of '{resource_id}'. Still pending: {pending}",
        retryable = "false",
        internal = "false"
    )]
    CloudResourceWaitTimeout {
        /// The resource that was not ready in time
        resource_id: String,
        /// What was being waited for, such as "Lambda function create"
        operation: String,
        /// How long the wait ran
        waited_seconds: u64,
        /// The wait's limit
        limit_seconds: u64,
        /// The provider status that was still pending at the last read
        pending: String,
    },

    /// Platform configuration is missing or invalid.
    #[error(
        code = "client_config_INVALID",
        message = "Platform configuration invalid for '{platform}': {message}",
        retryable = "false",
        internal = "false"
    )]
    ClientConfigInvalid {
        /// The platform that has invalid configuration
        platform: Platform,
        /// Human-readable description of the configuration issue
        message: String,
    },

    /// Platform configuration is invalid (legacy variant for backwards compatibility).
    #[error(
        code = "INVALID_client_config",
        message = "Platform configuration invalid: {message}",
        retryable = "false",
        internal = "false"
    )]
    InvalidClientConfig {
        /// Human-readable description of the configuration issue
        message: String,
        /// Optional nested errors
        errors: Option<Vec<String>>,
    },

    /// Input validation failed.
    #[error(
        code = "INVALID_INPUT",
        message = "Invalid input: {message}",
        retryable = "false",
        internal = "false"
    )]
    InvalidInput {
        /// Human-readable description of the validation failure
        message: String,
        /// The field that was invalid
        field_name: Option<String>,
    },

    /// Deployment target configuration is invalid.
    #[error(
        code = "DEPLOYMENT_TARGET_INVALID",
        message = "Deployment target configuration invalid: {message}",
        retryable = "false",
        internal = "false"
    )]
    DeploymentTargetInvalid {
        /// Human-readable description of the validation failure
        message: String,
        /// The deployment target field that was invalid
        field_name: Option<String>,
    },

    /// Remote access configuration is invalid.
    #[error(
        code = "REMOTE_ACCESS_INVALID",
        message = "Remote access configuration invalid: {message}",
        retryable = "false",
        internal = "false"
    )]
    RemoteAccessInvalid {
        /// Human-readable description of the validation failure
        message: String,
        /// The remote access field that was invalid
        field_name: Option<String>,
    },

    /// Authentication or impersonation failed.
    #[error(
        code = "AUTHENTICATION_FAILED",
        message = "Authentication failed: {message}",
        retryable = "inherit",
        internal = "false"
    )]
    AuthenticationFailed {
        /// Human-readable description of the authentication failure
        message: String,
        /// The authentication method that failed
        method: Option<String>,
    },

    /// Wrong platform configuration provided for the operation.
    #[error(
        code = "client_config_MISMATCH",
        message = "Operation requires '{required_platform:?}' platform configuration, but '{found_platform:?}' configuration was provided",
        retryable = "false",
        internal = "false"
    )]
    ClientConfigMismatch {
        /// The platform configuration that was required
        required_platform: Platform,
        /// The platform configuration that was actually found
        found_platform: Platform,
    },

    /// Resource controller configuration error.
    #[error(
        code = "RESOURCE_CONTROLLER_CONFIG_ERROR",
        message = "Resource controller configuration error for '{resource_id}': {message}",
        retryable = "false",
        internal = "false"
    )]
    ResourceControllerConfigError {
        /// ID of the resource with configuration error
        resource_id: String,
        /// Human-readable description of the configuration error
        message: String,
    },

    /// Resource readiness probe failed.
    #[error(
        code = "READINESS_PROBE_FAILED",
        message = "Readiness probe failed for resource '{resource_id}': {reason}",
        retryable = "true",
        internal = "false"
    )]
    ReadinessProbeFailure {
        /// ID of the resource whose readiness probe failed
        resource_id: String,
        /// Reason for the probe failure
        reason: String,
        /// The probe URL that was tested
        probe_url: String,
    },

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

    /// Resource configuration has drifted from expected state.
    #[error(
        code = "RESOURCE_DRIFT",
        message = "Resource '{resource_id}' has drifted from expected configuration: {message}",
        retryable = "false",
        internal = "false"
    )]
    ResourceDrift {
        /// ID of the resource that has drifted
        resource_id: String,
        /// Human-readable description of the drift
        message: String,
    },

    /// A workload is not ready yet (pods still rolling out, or none running). This is a health
    /// observation, not a difference from the configuration: it is retried and recovers on its
    /// own when the workload becomes ready.
    #[error(
        code = "WORKLOAD_NOT_READY",
        message = "Resource '{resource_id}' is not ready: {message}",
        retryable = "true",
        internal = "false"
    )]
    WorkloadNotReady {
        /// ID of the resource whose workload is not ready
        resource_id: String,
        /// Human-readable description of what is not ready
        message: String,
    },

    /// A cloud object with the name a resource uses already exists and this deployment did not create it.
    #[error(
        code = "EXISTING_CLOUD_RESOURCE_NOT_OWNED",
        message = "{object} already exists and is not managed by this deployment. Resource '{resource_id}' will not use or change it; remove the existing one or give the resource a different ID.",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    ExistingCloudResourceNotOwned {
        /// Resource that would have used the name
        resource_id: String,
        /// The existing object, named as the cloud names it (for example "S3 bucket 'x'")
        object: String,
    },

    /// A cloud object setup would create already exists and is not one setup can safely adopt.
    #[error(
        code = "SETUP_SCAFFOLDING_NOT_ADOPTABLE",
        message = "Cannot adopt existing {object} for resource '{resource_id}': {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    SetupScaffoldingNotAdoptable {
        /// Resource the scaffolding was being created for
        resource_id: String,
        /// The existing object, named as the cloud names it
        object: String,
        /// Every property that differs from what setup would have created
        reason: String,
    },

    /// A controller exhausted its bounded retries of terminal cloud operations.
    #[error(
        code = "CLOUD_OPERATION_RETRIES_EXHAUSTED",
        message = "{operation} for resource '{resource_id}' failed after {attempts} terminal operations: {message}",
        retryable = "false",
        internal = "inherit"
    )]
    CloudOperationRetriesExhausted {
        resource_id: String,
        operation: String,
        attempts: u32,
        message: String,
    },

    /// A retained resource cannot yet be identified. Retry after restoring provider access.
    #[error(
        code = "DURABLE_RESOURCE_LOOKUP_FAILED",
        message = "Cannot verify durable resource '{resource_id}': {message}. Restore provider access and retry deletion",
        retryable = "true",
        internal = "false"
    )]
    DurableResourceLookupFailed {
        resource_id: String,
        message: String,
    },

    /// Errors originating from cloud platform operations.
    #[error(
        code = "CLOUD_PLATFORM_ERROR",
        message = "Cloud platform operation failed: {message}",
        retryable = "inherit",
        internal = "inherit"
    )]
    CloudPlatformError {
        /// Human-readable description of the platform error
        message: String,
        /// The resource ID affected by the error, if applicable
        resource_id: Option<String>,
    },

    /// GCP refuses a custom role ID because a role with that ID is being permanently deleted.
    #[error(
        code = "GCP_CUSTOM_ROLE_ID_UNAVAILABLE",
        message = "GCP custom role ID '{role_id}' cannot be reused yet: {message}",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    GcpCustomRoleIdUnavailable {
        /// The custom role ID that GCP rejected
        role_id: String,
        /// Why the ID is unavailable and what the operator can do
        message: String,
    },

    /// Local platform service not available.
    #[error(
        code = "LOCAL_SERVICES_NOT_AVAILABLE",
        message = "Local platform service '{service_name}' is not available",
        retryable = "false",
        internal = "false"
    )]
    LocalServicesNotAvailable {
        /// Name of the service that is not available
        service_name: String,
    },

    /// An imported setup handoff cannot be continued safely.
    #[error(
        code = "IMPORTED_SETUP_STATE_INVALID",
        message = "Imported setup state is invalid: {message}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    ImportedSetupStateInvalid {
        /// Actionable description of the invalid handoff.
        message: String,
        /// Resource involved in the invalid handoff, if known.
        resource_id: Option<String>,
    },

    /// Generic catch-all error for uncommon cases.
    #[error(
        code = "INFRASTRUCTURE_ERROR",
        message = "Infrastructure operation failed: {message}",
        retryable = "true",
        internal = "true"
    )]
    InfrastructureError {
        /// Human-readable description of the error
        message: String,
        /// Context about what operation was being performed
        operation: Option<String>,
        /// The resource ID affected by the error, if applicable
        resource_id: Option<String>,
    },

    /// Managed container API call failed.
    #[error(
        code = "HORIZON_API_ERROR",
        message = "Managed container API call failed: {message}",
        retryable = "true",
        internal = "false"
    )]
    HorizonApiError {
        /// Human-readable description of the error
        message: String,
        /// The cluster ID involved, if applicable
        cluster_id: Option<String>,
    },

    /// Managed container API rejected a request that retrying will not fix.
    #[error(
        code = "HORIZON_API_REQUEST_REJECTED",
        message = "Managed container API rejected the request: {message}",
        retryable = "false",
        internal = "false"
    )]
    HorizonApiRequestRejected {
        /// Human-readable description of the rejection
        message: String,
        /// The cluster ID involved, if applicable
        cluster_id: Option<String>,
    },

    /// A managed workload reached a provider-reported terminal runtime failure.
    #[error(
        code = "MANAGED_WORKLOAD_FAILED",
        message = "Managed workload '{resource_id}' failed ({reason}): {message}",
        retryable = "false",
        internal = "false"
    )]
    ManagedWorkloadFailed {
        /// Alien resource ID of the failed workload.
        resource_id: String,
        /// Provider lifecycle status at observation time.
        status: String,
        /// Provider machine-readable failure reason.
        reason: String,
        /// Provider human-readable failure detail.
        message: String,
    },

    /// A step of an extension's controller failed, or the controller could not be reached or
    /// understood. The error's `code` and `retryable` are replaced with the step's own: the
    /// controller's for a `failed` reply, or one of the step protocol's codes.
    #[error(
        code = "EXTENSION_STEP_FAILED",
        message = "{message}",
        retryable = "false",
        internal = "false"
    )]
    ExtensionStepFailed {
        /// Alien resource ID of the custom resource.
        resource_id: String,
        /// What the controller or the transport reported.
        message: String,
    },

    /// A stack lists extensions the process running it has not loaded, so its controllers would
    /// run without the extensions' interceptors and controllers.
    #[error(
        code = "EXTENSIONS_NOT_LOADED",
        message = "Stack '{stack_id}' uses extensions {extensions:?} this process has not loaded: {message}",
        retryable = "false",
        internal = "false"
    )]
    ExtensionsNotLoaded {
        /// ID of the stack.
        stack_id: String,
        /// Names of the extensions the process has not loaded, in the order the stack lists them.
        extensions: Vec<String>,
        /// What is missing.
        message: String,
    },

    /// An object of an extension's bundle failed its check, so nothing in it runs: its sha256 is
    /// not the one pinned for it, the core zip is not a bundle, the bundle has no controller for
    /// the machine, or the runtime refuses one of its modules.
    #[error(
        code = "EXTENSION_BUNDLE_REFUSED",
        message = "Extension '{extension}': its bundle's {object} was refused: {reason}",
        retryable = "false",
        internal = "false"
    )]
    ExtensionBundleRefused {
        /// Name of the extension.
        extension: String,
        /// Which object: the core zip, or a controller binary for a target.
        object: String,
        /// Why it was refused.
        reason: String,
    },

    /// An object of an extension's bundle could not be downloaded or stored.
    #[error(
        code = "EXTENSION_BUNDLE_UNAVAILABLE",
        message = "Extension '{extension}': its bundle's {object} is unavailable: {message}",
        retryable = "true",
        internal = "false"
    )]
    ExtensionBundleUnavailable {
        /// Name of the extension.
        extension: String,
        /// Which object: the core zip, or a controller binary for a target.
        object: String,
        /// What failed.
        message: String,
    },

    /// Work that runs an extension's hooks panicked, or the runtime shut down before it ran.
    #[error(
        code = "HOOKS_STOPPED",
        message = "The work running the stack's extension hooks stopped before it finished: {reason}",
        retryable = "false",
        internal = "true"
    )]
    HooksStopped {
        /// The panic's message, or why the work never ran.
        reason: String,
    },
}

pub type Result<T> = alien_error::Result<T, ErrorData>;

/// Codes of the resource errors that only a setup run resolves.
const SETUP_RERUN_CODES: [&str; 2] = ["MANAGEMENT_PERMISSION_MISSING", "SETUP_RERUN_REQUIRED"];

/// Whether a resource failed at a step that only rerunning the installation's setup unblocks:
/// the error, or an error it wraps, is [`ErrorData::ManagementPermissionMissing`] or
/// [`ErrorData::SetupRerunRequired`].
///
/// The deployment reports such a failure as needing setup, so the platform waits for a setup
/// run instead of retrying it, and the setup run's handoff resumes the failed step.
pub fn requires_setup_rerun<T>(error: &AlienError<T>) -> bool
where
    T: AlienErrorData + Clone + std::fmt::Debug + Serialize,
{
    SETUP_RERUN_CODES.contains(&error.code.as_str())
        || std::iter::successors(error.source.as_deref(), |source| source.source.as_deref())
            .any(|source| SETUP_RERUN_CODES.contains(&source.code.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_client_core::ErrorData as CloudClientErrorData;
    use alien_error::{AlienError, ContextError};

    /// A controller error that only setup resolves keeps that meaning when the executor or a
    /// caller wraps it, and other final errors do not acquire it.
    #[test]
    fn setup_rerun_errors_are_recognized_through_wrapping() {
        let denied = AlienError::new(CloudClientErrorData::RemoteAccessDenied {
            resource_type: "EC2 Resource".to_string(),
            resource_name: "vol-1".to_string(),
        })
        .context(ErrorData::ManagementPermissionMissing {
            resource_id: "db".to_string(),
            operation: "inspect EBS volume growth".to_string(),
            action: "ec2:DescribeVolumesModifications".to_string(),
        });
        assert!(requires_setup_rerun(&denied));
        let wrapped = denied.context(ErrorData::CloudPlatformError {
            message: "Failed to grow 'db'".to_string(),
            resource_id: Some("db".to_string()),
        });
        assert!(requires_setup_rerun(&wrapped));
        assert!(requires_setup_rerun(&wrapped.into_generic()));

        let trust = AlienError::new(ErrorData::SetupRerunRequired {
            resource_id: "api".to_string(),
            message: "workload role 'x-sa' does not trust node role 'x-node'".to_string(),
        });
        assert!(requires_setup_rerun(&trust));
        assert!(!trust.retryable);

        let invalid = AlienError::new(ErrorData::ResourceConfigInvalid {
            message: "bad".to_string(),
            resource_id: Some("api".to_string()),
        });
        assert!(!requires_setup_rerun(&invalid));
        assert!(!requires_setup_rerun(&AlienError::new(
            CloudClientErrorData::RemoteAccessDenied {
                resource_type: "EC2 Resource".to_string(),
                resource_name: "vol-1".to_string(),
            }
        )));
    }

    /// Controllers wrap the provider's error, which the cloud client marks retryable. The
    /// wrapper must still be final, or the executor spends its retries on a step that only
    /// a setup rerun, or waiting until the stated time, can fix.
    #[test]
    fn denied_and_limited_steps_are_final_over_a_retryable_cause() {
        let denied = AlienError::new(CloudClientErrorData::RemoteAccessDenied {
            resource_type: "EC2 Resource".to_string(),
            resource_name: "vol-1".to_string(),
        });
        assert!(denied.retryable);
        let error = denied.context(ErrorData::ManagementPermissionMissing {
            resource_id: "db".to_string(),
            operation: "inspect EBS volume growth".to_string(),
            action: "ec2:DescribeVolumesModifications".to_string(),
        });
        assert_eq!(error.code, "MANAGEMENT_PERMISSION_MISSING");
        assert!(!error.retryable);
        assert_eq!(error.http_status_code, Some(403));
        assert_eq!(
            error.message,
            "Cannot inspect EBS volume growth for resource 'db': the installation's management \
             role is not allowed ec2:DescribeVolumesModifications. Rerun the installation's \
             setup to grant it"
        );
        assert_eq!(
            error.source.as_ref().map(|source| source.code.as_str()),
            Some("REMOTE_ACCESS_DENIED")
        );

        let limited = AlienError::new(CloudClientErrorData::QuotaExceeded {
            message: "VolumeModificationRateExceeded: Wait until 2026-10-09T18:11:57.403Z"
                .to_string(),
        });
        assert!(limited.retryable);
        let error = limited.context(ErrorData::CloudLimitReached {
            resource_id: "db".to_string(),
            operation: "grow EBS volume vol-1".to_string(),
            message: "Wait until 2026-10-09T18:11:57.403Z".to_string(),
        });
        assert_eq!(error.code, "CLOUD_LIMIT_REACHED");
        assert!(!error.retryable);
        assert_eq!(error.http_status_code, Some(429));
        assert_eq!(
            error.message,
            "Cannot grow EBS volume vol-1 for resource 'db': Wait until 2026-10-09T18:11:57.403Z"
        );
    }
}
