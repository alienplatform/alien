pub mod auth_validator;
pub mod bundle_sources;
pub mod credential_resolver;
pub mod deployment_store;
pub mod extension_bundle_store;
pub mod project_store;
pub mod release_channel_store;
pub mod release_store;
pub mod server_bindings;
pub mod signing_store;
pub mod telemetry_backend;
pub mod token_store;

/// Workspace/project default value used by OSS rows and as the `serde(default)`
/// for [`release_store::ReleaseRecord`] / [`deployment_store::DeploymentRecord`]
/// / [`deployment_store::DeploymentGroupRecord`] when reading older snapshots
/// that predate the schema migration.
pub(crate) fn default_string() -> String {
    "default".to_string()
}

pub use auth_validator::{AuthValidator, TokenType};
pub use bundle_sources::{
    deploy_cli_downloads, BundleSource, BundleSourceResolver, BundleSources, SourceCredentials,
    ToolDownload,
};
pub use credential_resolver::{
    CredentialResolver, ExtensionIdentity, ManagementExternalIdSource,
    RemoteStorageCredentialSource, ResolvedCredentials,
};
pub(crate) use deployment_store::deployment_status_from_record;
pub use deployment_store::{
    compute_kept_over_setup, drop_removed_pools, AcquiredDeployment, CreateDeploymentGroupParams,
    CreateDeploymentParams, CreateImportedDeploymentParams, DeploymentAcquireMode,
    DeploymentAcquireResult, DeploymentAcquireUnavailableReason, DeploymentFilter,
    DeploymentGroupRecord, DeploymentGroupSetup, DeploymentRecord, DeploymentStore, ReconcileData,
    ReconcileInput, ReconcileInputBuilder, ReconcileOutcome, SetupLane, SetupReservation,
    SuppliedStacks, UnacquiredDeployment, UpdateImportedDeploymentParams,
};
pub use extension_bundle_store::{BundleObject, ExtensionBundleStore};
pub use project_store::{ProjectRecord, ProjectStore};
pub use release_channel_store::{
    DeploymentRouting, ReleaseChannelRecord, ReleaseChannelStore, DEFAULT_CHANNEL,
};
pub use release_store::{
    CreateReleaseParams, ProtectedSetupQuery, ReleaseRecord, ReleaseStore, SetupTemplateBytes,
    StoredChart,
};
pub use server_bindings::ServerBindings;
pub use signing_store::{
    PendingChangeRecord, PendingChangeStatus, SignerListRecord, SignerListWrite, SigningStore,
};
pub use telemetry_backend::{TelemetryBackend, TelemetryCaller, TelemetrySignal};
pub use token_store::{CreateTokenParams, TokenRecord, TokenStore};
