//! Error types for alien-manager.

use alien_core::Platform;
use alien_error::AlienErrorData;
use serde::{Deserialize, Serialize};

/// Errors for alien-manager operations.
#[derive(Debug, Clone, AlienErrorData, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorData {
    /// The telemetry backend refused an OTLP request.
    #[error(
        code = "TELEMETRY_BACKEND_REJECTED",
        message = "Telemetry backend rejected the request (HTTP {status})",
        retryable = "false",
        internal = "false",
        http_status_code = 502
    )]
    TelemetryBackendRejected { status: u16 },

    /// Deployment not found
    #[error(
        code = "DEPLOYMENT_NOT_FOUND",
        message = "Deployment '{deployment_id}' not found",
        retryable = "false",
        internal = "false",
        http_status_code = 404
    )]
    DeploymentNotFound { deployment_id: String },

    /// The requested vault key does not exist.
    #[error(
        code = "VAULT_SECRET_NOT_FOUND",
        message = "Secret not found in vault '{vault_name}'",
        retryable = "false",
        internal = "false",
        http_status_code = 404
    )]
    VaultSecretNotFound { vault_name: String },

    /// Deployment is locked by another session
    #[error(
        code = "DEPLOYMENT_LOCKED",
        message = "Deployment '{deployment_id}' is locked",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    DeploymentLocked {
        deployment_id: String,
        locked_by: Option<String>,
    },

    /// A setup cleanup lease prevents changing the deletion policy.
    #[error(
        code = "DEPLOYMENT_SETUP_CLEANUP_IN_PROGRESS",
        message = "Setup cleanup for deployment '{deployment_id}' is in progress; retry deletion after it finishes",
        retryable = "true",
        internal = "false",
        http_status_code = 409
    )]
    DeploymentSetupCleanupInProgress { deployment_id: String },

    /// Deployment is already in a deletion state
    #[error(
        code = "DEPLOYMENT_ALREADY_DELETING",
        message = "Deployment '{deployment_id}' is already in status '{status}'",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    DeploymentAlreadyDeleting {
        deployment_id: String,
        status: String,
    },

    /// Override settings cannot change while a deployment is active or locked.
    #[error(
        code = "QUOTA_OVERRIDES_NOT_SAVED",
        message = "Quota warning overrides for deployment '{deployment_id}' were not saved; wait until it is idle and unlocked, then try again",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    QuotaOverridesNotSaved { deployment_id: String },

    /// Deployment group not found
    #[error(
        code = "DEPLOYMENT_GROUP_NOT_FOUND",
        message = "Deployment group '{deployment_group_id}' not found",
        retryable = "false",
        internal = "false",
        http_status_code = 404
    )]
    DeploymentGroupNotFound { deployment_group_id: String },

    /// Deployment name already exists in deployment group
    #[error(
        code = "DEPLOYMENT_NAME_CONFLICT",
        message = "Deployment name '{name}' already exists in deployment group '{deployment_group_id}'",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    DeploymentNameConflict {
        name: String,
        deployment_group_id: String,
    },

    /// Imported deployment setup fingerprint mismatch or non-idempotent re-import
    #[error(
        code = "IMPORTED_DEPLOYMENT_CONFLICT",
        message = "{reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    ImportedDeploymentConflict { reason: String },

    /// A setup registration waits for the deployment's step in progress to settle
    #[error(
        code = "IMPORTED_DEPLOYMENT_BUSY",
        message = "{reason}",
        retryable = "true",
        internal = "false",
        http_status_code = 503
    )]
    ImportedDeploymentBusy { reason: String },

    /// A conditional write found the deployment changed since it was read
    #[error(
        code = "DEPLOYMENT_CHANGED_CONCURRENTLY",
        message = "Deployment '{deployment_id}' changed since it was read",
        retryable = "true",
        internal = "false",
        http_status_code = 409
    )]
    DeploymentChangedConcurrently { deployment_id: String },

    /// Deployment group has reached max deployments
    #[error(
        code = "MAX_DEPLOYMENTS_REACHED",
        message = "Deployment group '{deployment_group_id}' has reached maximum deployments ({max_deployments})",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    MaxDeploymentsReached {
        deployment_group_id: String,
        max_deployments: i64,
    },

    /// Release not found
    #[error(
        code = "RELEASE_NOT_FOUND",
        message = "Release '{release_id}' not found",
        retryable = "false",
        internal = "false",
        http_status_code = 404
    )]
    ReleaseNotFound { release_id: String },

    /// The deployment's desired release could not be loaded, so remote binding access cannot be
    /// checked against it yet.
    #[error(
        code = "REMOTE_BINDING_DESIRED_RELEASE_UNAVAILABLE",
        message = "Desired release '{release_id}' of deployment '{deployment_id}' could not be loaded to check remote binding access: {reason}",
        retryable = "true",
        internal = "false",
        http_status_code = 503
    )]
    RemoteBindingDesiredReleaseUnavailable {
        /// Deployment whose remote binding was requested.
        deployment_id: String,
        /// Desired release that could not be loaded.
        release_id: String,
        /// Why the release could not be loaded.
        reason: String,
    },

    /// The target-side management identity could not yet be impersonated.
    #[error(
        code = "REMOTE_CREDENTIAL_HANDOFF_FAILED",
        message = "Remote credential handoff failed for deployment '{deployment_id}' on '{platform}'",
        retryable = "inherit",
        internal = "inherit",
        human = "transparent"
    )]
    RemoteCredentialHandoffFailed {
        deployment_id: String,
        platform: Platform,
    },

    /// A provider failed while turning a refreshable identity into a bearer token.
    #[error(
        code = "CREDENTIAL_MATERIALIZATION_FAILED",
        message = "Failed to materialize {platform} credentials for {purpose}",
        retryable = "inherit",
        internal = "inherit",
        http_status_code = "inherit",
        human = "transparent"
    )]
    CredentialMaterializationFailed { platform: Platform, purpose: String },

    /// A deployment's stack trusts a managing identity this manager holds no binding for.
    #[error(
        code = "MANAGING_IDENTITY_NOT_HELD",
        message = "Deployment '{deployment_id}' trusts the managing identity '{managing_identity}', which this manager has no management binding for",
        retryable = "false",
        internal = "true",
        http_status_code = 500
    )]
    ManagingIdentityNotHeld {
        deployment_id: String,
        managing_identity: String,
    },

    /// A cloud registry refused or failed to create a project's image repository.
    #[error(
        code = "IMAGE_REPOSITORY_PROVISIONING_FAILED",
        message = "Failed to provision the {platform} image repository for project '{project_id}'",
        retryable = "inherit",
        internal = "inherit",
        http_status_code = "inherit",
        human = "transparent"
    )]
    ImageRepositoryProvisioningFailed {
        project_id: String,
        platform: Platform,
    },

    /// Registry permissions could not be removed during deployment cleanup.
    #[error(
        code = "REGISTRY_ACCESS_CLEANUP_FAILED",
        message = "Registry access cleanup failed for deployment '{deployment_id}': {reason}",
        retryable = "true",
        internal = "true"
    )]
    RegistryAccessCleanupFailed {
        deployment_id: String,
        reason: String,
    },

    /// The registry denied removing a deployment's access, so the manager lacks a permission.
    #[error(
        code = "REGISTRY_ACCESS_REVOKE_DENIED",
        message = "The registry denied revoking access to repository '{repository}' for deployment '{deployment_id}'. Grant the manager's registry role permission to change that repository's policy, then retry the delete.",
        retryable = "false",
        internal = "false"
    )]
    RegistryAccessRevokeDenied {
        deployment_id: String,
        repository: String,
    },

    /// The deployment's images have no replica in its region yet, so its step is not accepted.
    #[error(
        code = "REGISTRY_REPLICA_PENDING",
        message = "Deployment '{deployment_id}' waits for its images to replicate to its region; the step is retried until they have.",
        retryable = "true",
        internal = "false",
        http_status_code = 503
    )]
    RegistryReplicaPending { deployment_id: String },

    /// The deployment's AWS region has no copy of the manager's artifact registry.
    #[error(
        code = "REGISTRY_REGION_NOT_SUPPORTED",
        message = "AWS region '{region}' is not served by this manager's artifact registry, so workers there cannot pull their images. Deploy to one of the supported regions: {supported_regions}.",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    RegistryRegionNotSupported {
        region: String,
        supported_regions: String,
    },

    /// Command not found
    #[error(
        code = "COMMAND_NOT_FOUND",
        message = "Command '{command_id}' not found",
        retryable = "false",
        internal = "false",
        http_status_code = 404
    )]
    CommandNotFound { command_id: String },

    /// Unauthorized - authentication required
    #[error(
        code = "UNAUTHORIZED",
        message = "{reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 401
    )]
    Unauthorized { reason: String },

    /// The credentials could not be checked right now (for example the
    /// service that verifies them is unreachable). The same request can
    /// succeed later; this says nothing about whether the credentials are valid.
    #[error(
        code = "AUTHENTICATION_UNAVAILABLE",
        message = "Could not verify the credentials right now; retry the request",
        retryable = "true",
        internal = "false",
        http_status_code = 503
    )]
    AuthenticationUnavailable,

    /// Forbidden - insufficient permissions
    #[error(
        code = "FORBIDDEN",
        message = "{reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 403
    )]
    Forbidden { reason: String },

    /// No extension bundle object is stored under the digest.
    #[error(
        code = "EXTENSION_BUNDLE_OBJECT_NOT_FOUND",
        message = "No extension bundle object is stored under {digest}",
        retryable = "false",
        internal = "false",
        http_status_code = 404
    )]
    ExtensionBundleObjectNotFound { digest: String },

    /// A release's stack pins an extension bundle this manager can't find.
    #[error(
        code = "EXTENSION_BUNDLE_MISSING",
        message = "{message}",
        retryable = "false",
        internal = "false",
        http_status_code = 404
    )]
    ExtensionBundleMissing { message: String },

    /// A release's stack pins an extension bundle this manager refused or could not load, so
    /// the release's extensions can't run. The message names the extension.
    #[error(
        code = "EXTENSION_BUNDLE_UNUSABLE",
        message = "{message}",
        retryable = "false",
        internal = "false",
        http_status_code = 422
    )]
    ExtensionBundleUnusable { message: String },

    /// A release's stack pins an extension bundle this manager could not fetch now. The message
    /// names the extension.
    #[error(
        code = "EXTENSION_BUNDLE_UNAVAILABLE",
        message = "{message}",
        retryable = "true",
        internal = "false",
        http_status_code = 503
    )]
    ExtensionBundleUnavailable { message: String },

    /// A code made from a deployment token cannot be issued or redeemed once
    /// the deployment's operator has a key.
    #[error(
        code = "ENROLLMENT_KEY_EXISTS",
        message = "Deployment '{deployment_id}' already has an operator key; ask an administrator for an enrollment code",
        retryable = "false",
        internal = "false",
        http_status_code = 403
    )]
    EnrollmentKeyExists { deployment_id: String },

    /// A deployment that is being removed or retained gets no key for a rerun.
    #[error(
        code = "DEPLOYMENT_REMOVING",
        message = "Deployment '{deployment_id}' is being removed or retained",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    DeploymentRemoving { deployment_id: String },

    /// A value is larger than the store accepts.
    #[error(
        code = "VALUE_TOO_LARGE",
        message = "Value for '{slot}' is {bytes} bytes; the limit is 24,000 bytes",
        retryable = "false",
        internal = "false",
        http_status_code = 413
    )]
    ValueTooLarge {
        slot: String,
        bytes: usize,
        max_bytes: usize,
    },

    /// A request to the value endpoints carries too many values or bytes.
    #[error(
        code = "VALUES_REQUEST_TOO_LARGE",
        message = "{reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 413
    )]
    ValuesRequestTooLarge { reason: String },

    /// A value slot has no stored value.
    #[error(
        code = "VALUE_NOT_FOUND",
        message = "No value is stored for '{slot}' in '{scope}'",
        retryable = "false",
        internal = "false",
        http_status_code = 404
    )]
    ValueNotFound { scope: String, slot: String },

    /// A conditional PUT carries more or fewer than one value.
    #[error(
        code = "VALUES_CONDITION_SINGLE_SLOT",
        message = "A PUT with 'If-None-Match: *' must carry exactly one value, got {count}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    ValuesConditionSingleSlot { count: usize },

    /// A conditional PUT found the slot already holding a value.
    #[error(
        code = "VALUE_ALREADY_EXISTS",
        message = "A value is already stored for '{slot}' in '{scope}'",
        retryable = "false",
        internal = "false",
        http_status_code = 412
    )]
    ValueAlreadyExists { scope: String, slot: String },

    /// The deployment runs without some of its stack inputs. Shown on the deployment; it
    /// names inputs, variables and workloads, never a value.
    #[error(
        code = "STACK_INPUTS_NOT_APPLIED",
        message = "Some stack inputs are not applied to this deployment. {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    StackInputsNotApplied { reason: String },

    /// There is no place to keep values.
    #[error(
        code = "VALUES_UNAVAILABLE",
        message = "Values cannot be stored here: {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 501
    )]
    ValuesUnavailable { reason: String },

    /// The key that protects stored values cannot be used right now.
    #[error(
        code = "VALUE_STORE_KEY_UNAVAILABLE",
        message = "The key that protects stored values is unavailable: {reason}",
        retryable = "true",
        internal = "false",
        http_status_code = 503
    )]
    ValueStoreKeyUnavailable { reason: String },

    /// A stored value could not be decrypted: it was damaged or moved to another slot.
    #[error(
        code = "STORED_VALUE_UNREADABLE",
        message = "The stored value for '{slot}' cannot be read: {reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 500
    )]
    StoredValueUnreadable { slot: String, reason: String },

    /// A deployment's held value differs from the digest its update was planned with.
    #[error(
        code = "DEPLOYMENT_VALUES_CHANGED",
        message = "The value for '{slot}' changed since the update was planned; plan the update again",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    DeploymentValuesChanged { deployment_id: String, slot: String },

    /// A deployment names a held value that the store does not have.
    #[error(
        code = "DEPLOYMENT_VALUE_MISSING",
        message = "No value is stored for '{slot}'; set it again",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    DeploymentValueMissing { deployment_id: String, slot: String },

    /// Too many verification attempts for a scope.
    #[error(
        code = "VALUE_VERIFY_RATE_LIMITED",
        message = "Too many value verifications for '{scope}'; try again in a minute",
        retryable = "true",
        internal = "false",
        http_status_code = 429
    )]
    ValueVerifyRateLimited { scope: String },

    /// Invalid request payload
    #[error(
        code = "BAD_REQUEST",
        message = "{reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    BadRequest { reason: String },

    /// Setup import payload version is outside this manager's supported range.
    #[error(
        code = "INCOMPATIBLE_SETUP_IMPORT",
        message = "Setup import format version {found_version} is not supported; this manager supports {min_supported_version} through {current_version}. {repair}",
        retryable = "false",
        internal = "false",
        http_status_code = 400
    )]
    IncompatibleSetupImport {
        found_version: u32,
        min_supported_version: u32,
        current_version: u32,
        repair: String,
    },

    /// Database operation failed
    #[error(
        code = "DATABASE_ERROR",
        message = "Database operation failed: {message}",
        retryable = "true",
        internal = "true"
    )]
    DatabaseError { message: String },

    /// Server initialization failed
    #[error(
        code = "SERVER_INIT_FAILED",
        message = "Failed to initialize server: {reason}",
        retryable = "false",
        internal = "true"
    )]
    ServerInitFailed { reason: String },

    /// A protected setup registered without a release id, and no release signed for its
    /// platform and channel installs that setup.
    #[error(
        code = "PROTECTED_SETUP_RELEASE_NOT_FOUND",
        message = "No release signed for {platform} on channel '{channel}' installs this setup (setup fingerprint {setup_fingerprint}, version {setup_fingerprint_version})",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    ProtectedSetupReleaseNotFound {
        /// Platform the setup installs.
        platform: Platform,
        /// Channel the setup pins.
        channel: String,
        /// Setup fingerprint the setup reported.
        setup_fingerprint: String,
        /// Version of the fingerprint scheme.
        setup_fingerprint_version: u32,
    },

    /// A signed statement conflicts with one already stored.
    #[error(
        code = "SIGNED_STATEMENT_CONFLICT",
        message = "{reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    SignedStatementConflict { reason: String },

    /// Signing was already turned on for the project: a different signer
    /// list version 1 is stored.
    #[error(
        code = "SIGNING_ALREADY_ON",
        message = "Signing was already turned on for project '{project}' by {enabled_by}",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    SigningAlreadyOn {
        project: String,
        enabled_by: String,
        enabled_at: String,
    },

    /// A signer list version skips one, or differs from the stored version.
    #[error(
        code = "SIGNER_LIST_CONFLICT",
        message = "{reason}",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    SignerListConflict { reason: String },

    /// No pending change has this id.
    #[error(
        code = "PENDING_CHANGE_NOT_FOUND",
        message = "Pending change '{id}' not found",
        retryable = "false",
        internal = "false",
        http_status_code = 404
    )]
    PendingChangeNotFound { id: String },

    /// An export asked for a slot that holds no value
    #[error(
        code = "VALUE_EXPORT_SLOT_MISSING",
        message = "Slot '{slot}' holds no value to export",
        retryable = "false",
        internal = "false",
        http_status_code = 404
    )]
    ValueExportSlotMissing { slot: String },

    /// The manager an export sends to refused or could not be reached
    #[error(
        code = "VALUE_EXPORT_FAILED",
        message = "Exporting values failed: {reason}",
        retryable = "true",
        internal = "false",
        http_status_code = 502
    )]
    ValueExportFailed { reason: String },

    /// A deployment's release has an image this manager's registry does not hold.
    #[error(
        code = "RELEASE_IMAGE_NOT_IN_REGISTRY",
        message = "Release '{release_id}' can't run on this manager because the image of '{resource_id}' is not in this manager's registry. Create a new release with `alien release` from alien CLI v3.3.81 or later (`alien upgrade`), which pushes the images to every manager of the project. If it warns that the images did not reach a manager, fix that and release again.",
        retryable = "false",
        internal = "false",
        http_status_code = 409
    )]
    ReleaseImageNotInRegistry {
        /// The release being deployed.
        release_id: String,
        /// The resource whose image is missing.
        resource_id: String,
    },

    /// Internal server error
    #[error(
        code = "INTERNAL_ERROR",
        message = "{message}",
        retryable = "false",
        internal = "true"
    )]
    InternalError { message: String },
}

/// Convenience constructors for common errors.
impl ErrorData {
    pub fn unauthorized(reason: impl Into<String>) -> alien_error::AlienError<ErrorData> {
        alien_error::AlienError::new(ErrorData::Unauthorized {
            reason: reason.into(),
        })
    }

    pub fn forbidden(reason: impl Into<String>) -> alien_error::AlienError<ErrorData> {
        alien_error::AlienError::new(ErrorData::Forbidden {
            reason: reason.into(),
        })
    }

    pub fn bad_request(reason: impl Into<String>) -> alien_error::AlienError<ErrorData> {
        alien_error::AlienError::new(ErrorData::BadRequest {
            reason: reason.into(),
        })
    }

    pub fn not_found_deployment(id: impl Into<String>) -> alien_error::AlienError<ErrorData> {
        alien_error::AlienError::new(ErrorData::DeploymentNotFound {
            deployment_id: id.into(),
        })
    }

    pub fn not_found_group(id: impl Into<String>) -> alien_error::AlienError<ErrorData> {
        alien_error::AlienError::new(ErrorData::DeploymentGroupNotFound {
            deployment_group_id: id.into(),
        })
    }

    pub fn not_found_release(id: impl Into<String>) -> alien_error::AlienError<ErrorData> {
        alien_error::AlienError::new(ErrorData::ReleaseNotFound {
            release_id: id.into(),
        })
    }

    pub fn internal(message: impl Into<String>) -> alien_error::AlienError<ErrorData> {
        alien_error::AlienError::new(ErrorData::InternalError {
            message: message.into(),
        })
    }
}

/// Convenient type alias.
pub type Result<T> = alien_error::Result<T, ErrorData>;
