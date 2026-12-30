use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use alien_core::{
    import::ImportSourceKind,
    sync::{ObservedApplicationReport, OperatorCapabilityReport, OperatorImageReport},
    ComputeCluster, ComputeSettings, DeploymentConfig, DeploymentModel, DeploymentState,
    DeploymentStatus, EnvironmentInfo, EnvironmentVariable, GcpEnvironmentInfo, ManagementConfig,
    ObservedInventoryBatch, Platform, ResourceHeartbeat, RuntimeMetadata, SetupManagement, Stack,
    StackSettings, StackState,
};
use alien_error::AlienError;

pub(crate) fn deployment_status_from_record(status: &str) -> Option<DeploymentStatus> {
    serde_json::from_value(serde_json::Value::String(status.to_string())).ok()
}

/// Release stacks an external control plane resolved for one deployment.
///
/// A control plane that changes only these stacks, keeping the release id,
/// must deliver the deployment as `UpdatePending`: a `Running` deployment
/// starts an update only when its desired release id differs from the
/// current one, so a same-release difference is otherwise never applied.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuppliedStacks {
    /// Stack for `current_release_id`: what is installed.
    pub current: Option<Stack>,
    /// Stack for `desired_release_id`: what an update installs.
    pub desired: Option<Stack>,
}

/// A deployment record as stored in the database.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentRecord {
    pub id: String,
    /// Workspace this deployment belongs to. Always `"default"` in OSS.
    #[serde(default = "super::default_string")]
    pub workspace_id: String,
    /// Project this deployment belongs to. Always `"default"` in OSS.
    #[serde(default = "super::default_string")]
    pub project_id: String,
    pub name: String,
    pub deployment_group_id: String,
    pub platform: Platform,
    pub deployment_protocol_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_platform: Option<Platform>,
    pub status: String,
    /// `None` when a record is built from a source that doesn't carry stack
    /// settings; records produced by this crate's stores always set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack_settings: Option<StackSettings>,
    pub stack_state: Option<StackState>,
    pub environment_info: Option<EnvironmentInfo>,
    pub runtime_metadata: Option<RuntimeMetadata>,
    pub current_release_id: Option<String>,
    pub desired_release_id: Option<String>,
    /// Opaque revision supplied with the resolved configuration by its owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configuration_revision: Option<String>,
    /// Setup source that created this deployment, if it was imported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_source: Option<ImportSourceKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_metadata: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_fingerprint_version: Option<u32>,
    /// Digest of the release's permission sets the control plane recorded at the last accepted
    /// setup event. `None` for installs that predate it or for a control plane that does not
    /// send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_drift_digest: Option<String>,
    pub user_environment_variables: Option<Vec<EnvironmentVariable>>,
    /// Management config from the platform API (platform mode only).
    /// In standalone/E2E mode this is None — the credential resolver derives it from bindings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub management_config: Option<ManagementConfig>,
    /// Full config supplied by an external control plane.
    ///
    /// This can include deployment secrets, so records may deserialize it from
    /// trusted control-plane responses but never serialize it back to clients.
    #[serde(default, skip_serializing)]
    pub deployment_config: Option<DeploymentConfig>,
    /// Stacks an external control plane resolved for this deployment's
    /// releases. A control plane may add deployment-specific resources to a
    /// release's stack, so when these are set the deployment loop deploys
    /// them instead of reading the release again.
    #[serde(default, skip_serializing)]
    pub supplied_stacks: Option<SuppliedStacks>,
    /// Raw deployment token for proxy pull auth.
    /// Set during deployment creation. Used by the deployment loop to
    /// configure registry credentials (Container App secrets, K8s imagePullSecrets).
    #[serde(default, skip_serializing)]
    pub deployment_token: Option<String>,
    /// Deployer-provided stack input values, keyed by input id. Gated live
    /// resources resolve against these on every reconcile; without them a
    /// stored deployment would fall back to declared defaults. Values can be
    /// sensitive and must not be included in diagnostics.
    #[serde(default)]
    pub input_values: HashMap<String, serde_json::Value>,
    pub retry_requested: bool,
    pub locked_by: Option<String>,
    pub locked_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: Option<DateTime<Utc>>,
    pub error: Option<serde_json::Value>,
}

impl DeploymentRecord {
    /// Legacy deletion checkpoints still require a retention-aware actor.
    pub fn required_deployment_protocol_version(&self) -> u32 {
        if matches!(
            self.status.as_str(),
            "delete-pending"
                | "deleting"
                | "delete-failed"
                | "teardown-required"
                | "teardown-failed"
                | "retention-required"
                | "retained"
        ) {
            self.deployment_protocol_version
                .max(alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION)
        } else {
            self.deployment_protocol_version
        }
    }
}

impl std::fmt::Debug for DeploymentRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeploymentRecord")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("deployment_group_id", &self.deployment_group_id)
            .field("platform", &self.platform)
            .field(
                "deployment_protocol_version",
                &self.deployment_protocol_version,
            )
            .field("status", &self.status)
            .field("stack_settings", &self.stack_settings)
            .field("stack_state", &self.stack_state)
            .field("environment_info", &self.environment_info)
            .field("runtime_metadata", &self.runtime_metadata)
            .field("current_release_id", &self.current_release_id)
            .field("desired_release_id", &self.desired_release_id)
            .field("import_source", &self.import_source)
            .field("setup_method", &self.setup_method)
            .field("setup_metadata", &self.setup_metadata)
            .field("setup_target", &self.setup_target)
            .field("setup_fingerprint", &self.setup_fingerprint)
            .field("setup_fingerprint_version", &self.setup_fingerprint_version)
            .field(
                "user_environment_variables",
                &self
                    .user_environment_variables
                    .as_ref()
                    .map(|_| "[REDACTED]"),
            )
            .field("management_config", &self.management_config)
            .field("supplied_stacks", &self.supplied_stacks.is_some())
            .field(
                "deployment_config",
                &self.deployment_config.as_ref().map(|_| "[PRESENT]"),
            )
            .field(
                "deployment_token",
                &self.deployment_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("input_values", &"[REDACTED]")
            .field("retry_requested", &self.retry_requested)
            .field("locked_by", &self.locked_by)
            .field("locked_at", &self.locked_at)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .field("error", &self.error)
            .finish()
    }
}

/// Parameters for creating a new deployment.
#[derive(Debug, Clone)]
pub struct CreateDeploymentParams {
    pub name: String,
    pub deployment_group_id: String,
    pub platform: Platform,
    pub deployment_protocol_version: u32,
    pub base_platform: Option<Platform>,
    pub stack_settings: StackSettings,
    pub stack_state: Option<StackState>,
    pub environment_variables: Option<Vec<EnvironmentVariable>>,
    /// Optional generated-domain subdomain requested by the deployer.
    pub public_subdomain: Option<String>,
    /// Stack input values collected before deployment creation.
    pub input_values: HashMap<String, serde_json::Value>,
    /// Customer setup item selected from the deployment-group contract.
    pub setup_item: Option<String>,
    /// Raw deployment token for proxy pull auth.
    pub deployment_token: Option<String>,
}

/// Immutable setup selection recorded before an installer creates cloud resources.
#[derive(Debug, Clone)]
pub struct SetupReservation {
    pub release_id: String,
    pub import_source: ImportSourceKind,
    pub setup_target: String,
    pub setup_fingerprint_version: u32,
}

/// Parameters for creating a deployment whose layer-2 stack state was produced
/// by a setup artifact (CloudFormation, Terraform, Helm).
#[derive(Debug, Clone)]
pub struct CreateImportedDeploymentParams {
    pub name: String,
    pub deployment_group_id: String,
    pub platform: Platform,
    pub deployment_protocol_version: u32,
    pub base_platform: Option<Platform>,
    pub stack_settings: StackSettings,
    pub stack_state: StackState,
    pub environment_info: Option<EnvironmentInfo>,
    pub runtime_metadata: RuntimeMetadata,
    /// Initial status — imported deployments normally start at
    /// `"provisioning"` so the manager can complete layer-3 runtime work.
    pub status: String,
    pub current_release_id: Option<String>,
    pub desired_release_id: Option<String>,
    pub import_source: Option<ImportSourceKind>,
    pub setup_metadata: Option<serde_json::Value>,
    pub setup_target: String,
    pub setup_fingerprint: String,
    pub setup_fingerprint_version: u32,
    pub deployment_token: Option<String>,
    pub management_config: Option<ManagementConfig>,
    /// Stack input values collected by setup artifacts.
    pub input_values: HashMap<String, serde_json::Value>,
}

/// The setup a deployment was installed with: its target, its fingerprint and
/// the fingerprint's version, recorded together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupLane {
    pub target: String,
    pub fingerprint: String,
    pub fingerprint_version: u32,
}

/// The compute an installed deployment runs its next update with, when its store keeps compute
/// over setup ([`DeploymentStore::keeps_compute_over_setup`]): its own choices, plus setup's for a
/// pool or container it does not have yet. Anything installed without a stored choice stays as it
/// runs. `None` when setup's compute is used as sent.
pub fn compute_kept_over_setup(
    existing: &DeploymentRecord,
    release_id: Option<&str>,
    from_setup: &StackSettings,
) -> Option<ComputeSettings> {
    existing.import_source.as_ref()?;
    let settings = existing.stack_settings.as_ref()?;
    let mut kept = settings.compute.clone()?;
    if from_setup.setup_management == SetupManagement::Automatic
        && settings.setup_management != SetupManagement::Automatic
    {
        return None;
    }
    let (Some(sent), Some(installed), Some(installed_release)) = (
        from_setup.compute.as_ref(),
        existing.stack_state.as_ref(),
        existing.current_release_id.as_deref(),
    ) else {
        return Some(kept);
    };
    // An install with pinned signers takes compute only from what its vendor signed.
    if release_id == Some(installed_release) || settings.signing.is_some() {
        return Some(kept);
    }
    let installed_pools: HashSet<&str> = installed
        .resources
        .values()
        .filter_map(|resource| resource.config.downcast_ref::<ComputeCluster>())
        .flat_map(|cluster| &cluster.capacity_groups)
        .map(|group| group.group_id.as_str())
        .collect();
    for (pool, choice) in &sent.pools {
        if !installed_pools.contains(pool.as_str()) {
            kept.pools
                .entry(pool.clone())
                .or_insert_with(|| choice.clone());
        }
    }
    for (container, choice) in &sent.containers {
        if !installed.resources.contains_key(container) {
            kept.containers
                .entry(container.clone())
                .or_insert_with(|| choice.clone());
        }
    }
    Some(kept)
}

/// Drops the kept choice of a pool the installed release's stacks name and the target release's
/// don't: that release removed it. Kept compute only ever gains pools, so the update would
/// otherwise be prepared, and saved, with a pool its own stack lacks. A pool no release names,
/// such as one a stack mutation adds, stays.
pub fn drop_removed_pools<'a>(
    compute: &mut ComputeSettings,
    installed: impl IntoIterator<Item = &'a Stack>,
    target: impl IntoIterator<Item = &'a Stack>,
) {
    let target = declared_pools(target);
    let removed: HashSet<String> = declared_pools(installed)
        .into_iter()
        .filter(|pool| !target.contains(pool))
        .collect();
    compute.pools.retain(|id, _| !removed.contains(id));
}

/// The pools a release's stacks name: a cluster's capacity groups and the workloads' pools.
fn declared_pools<'a>(stacks: impl IntoIterator<Item = &'a Stack>) -> HashSet<String> {
    stacks
        .into_iter()
        .flat_map(|stack| stack.resources.values())
        .flat_map(|entry| {
            entry
                .config
                .downcast_ref::<ComputeCluster>()
                .into_iter()
                .flat_map(|cluster| cluster.capacity_groups.iter().map(|g| g.group_id.clone()))
                .chain(alien_core::compute_planner::workload_pool(&entry.config))
        })
        .collect()
}

/// Import-owned fields replaced when setup re-registers a deployment.
#[derive(Debug, Clone)]
pub struct UpdateImportedDeploymentParams {
    /// Complete deployment settings resolved by the setup artifact.
    ///
    /// A launch-time reservation contains only the choices known before the
    /// customer runs setup. Registration must replace those placeholders with
    /// the concrete network and compute selections that created the imported
    /// infrastructure.
    pub stack_settings: StackSettings,
    pub stack_state: StackState,
    pub environment_info: Option<EnvironmentInfo>,
    pub runtime_metadata: RuntimeMetadata,
    pub setup_metadata: Option<serde_json::Value>,
    pub current_release_id: Option<String>,
    /// The setup lane to record. `None` keeps the stored lane as it is.
    pub setup_lane: Option<SetupLane>,
    /// Initial status when this import activates a launch-time reservation.
    /// Ordinary re-imports leave this unset and preserve their current status.
    pub activation_status: Option<String>,
    /// Move the deployment to `update-pending` in the same write as the import data.
    pub schedule_reconciliation: bool,
    /// When set, write only if the stored `updated_at` still equals this value;
    /// otherwise fail with `DeploymentChangedConcurrently` and write nothing.
    /// Callers that built the snapshot from an earlier read use this so a
    /// checkpoint that landed in between is not overwritten.
    pub expected_updated_at: Option<DateTime<Utc>>,
    /// Deployer stack input values carried by the re-import; they overwrite
    /// the stored map — the edit surface for gate flips.
    pub input_values: HashMap<String, serde_json::Value>,
}

/// A deployment group record.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentGroupRecord {
    pub id: String,
    /// Workspace this deployment group belongs to. Always `"default"` in OSS.
    #[serde(default = "super::default_string")]
    pub workspace_id: String,
    /// Project this deployment group belongs to. Always `"default"` in OSS.
    #[serde(default = "super::default_string")]
    pub project_id: String,
    pub name: String,
    pub max_deployments: i64,
    pub deployment_count: i64,
    pub created_at: DateTime<Utc>,
    /// Values the developer set for every deployment created in this group.
    #[serde(default)]
    pub setup: DeploymentGroupSetup,
}

/// Developer-provided configuration applied to each deployment a group's
/// token creates: stack input values and environment variables.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentGroupSetup {
    /// Stack input values, keyed by input ID.
    #[serde(default)]
    pub input_values: HashMap<String, serde_json::Value>,
    /// Environment variables, including secret ones.
    #[serde(default)]
    pub environment_variables: Vec<EnvironmentVariable>,
}

impl DeploymentGroupSetup {
    /// Whether the group carries no setup values.
    pub fn is_empty(&self) -> bool {
        self.input_values.is_empty() && self.environment_variables.is_empty()
    }
}

/// Parameters for creating a deployment group.
#[derive(Debug, Clone)]
pub struct CreateDeploymentGroupParams {
    pub name: String,
    pub max_deployments: i64,
    /// Developer-provided values applied to each deployment the group creates.
    pub setup: DeploymentGroupSetup,
}

/// Filter for listing deployments.
#[derive(Debug, Clone, Default)]
pub struct DeploymentFilter {
    pub deployment_group_id: Option<String>,
    pub name: Option<String>,
    pub deployment_ids: Option<Vec<String>>,
    /// IDs acquisition must skip, applied before its limit.
    pub excluded_deployment_ids: Vec<String>,
    /// Filter unsupported records before discovery acquisition applies its limit.
    pub max_deployment_protocol_version: Option<u32>,
    pub statuses: Option<Vec<String>>,
    pub platforms: Option<Vec<Platform>>,
    pub setup_method: Option<String>,
    pub acquire_mode: Option<DeploymentAcquireMode>,
    pub deployment_model: Option<DeploymentModel>,
    pub limit: Option<u32>,
}

/// Ownership mode for deployment acquisition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeploymentAcquireMode {
    Runtime,
    SetupRun,
    SetupTeardown,
}

/// Result of acquiring deployments for processing.
#[derive(Debug, Clone)]
pub struct AcquiredDeployment {
    pub deployment: DeploymentRecord,
    pub execution_claim: Option<ExecutionClaim>,
}

/// Why an explicitly requested deployment was not acquired.
///
/// These reasons are intentionally bounded and do not identify the session
/// that owns a competing lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub enum DeploymentAcquireUnavailableReason {
    Contended,
    Deferred,
    StatusMismatch,
    DeploymentModelMismatch,
    PlatformMismatch,
    SetupMethodMismatch,
    AcquireModeMismatch,
    LimitReached,
}

/// Atomic outcome for one explicitly requested deployment that was not acquired.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct UnacquiredDeployment {
    pub deployment_id: String,
    pub reason: DeploymentAcquireUnavailableReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<DateTime<Utc>>,
}

/// Atomic deployment acquisition result.
#[derive(Debug, Clone)]
pub struct DeploymentAcquireResult {
    pub deployments: Vec<AcquiredDeployment>,
    pub not_acquired: Vec<UnacquiredDeployment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct ExecutionClaim {
    pub operation_id: String,
    pub attempt_id: String,
}

/// Data for reconciling a deployment after processing.
#[derive(Debug, Clone)]
pub struct ReconcileData {
    pub deployment_id: String,
    pub session: String,
    pub state: DeploymentState,
    pub update_heartbeat: bool,
    pub suggested_delay_ms: Option<u64>,
    pub heartbeats: Vec<ResourceHeartbeat>,
    pub observed_inventory_batches: Vec<ObservedInventoryBatch>,
    pub capabilities: Vec<OperatorCapabilityReport>,
    pub operator_version: Option<String>,
    pub execution_claim: Option<ExecutionClaim>,
    /// The Operator's self-reported operations-plugin catalog and loaded
    /// bundle hash, opaque to OSS beyond forwarding it. Platform embedders use
    /// this to detect drift against a project's enabled-plugin-set hash.
    pub operations_report: Option<alien_core::sync::OperationsReport>,
}

/// Extensible input for reconciliation metadata that is not part of the
/// long-standing [`ReconcileData`] struct-literal contract.
#[derive(Debug, Clone)]
pub struct ReconcileInput {
    data: ReconcileData,
    operator_image: Option<OperatorImageReport>,
    application: Option<ObservedApplicationReport>,
    dynamic_containers: Option<Vec<alien_core::sync::DynamicContainerReport>>,
    operations_config: Option<alien_core::OperationsConfig>,
    applied_configuration_revision: Option<String>,
    deployment_token_revocable: bool,
    generated_slots: Vec<crate::values::ValueMeta>,
}

impl ReconcileInput {
    pub fn builder(data: ReconcileData) -> ReconcileInputBuilder {
        ReconcileInputBuilder {
            data,
            operator_image: None,
            application: None,
            dynamic_containers: None,
            operations_config: None,
            applied_configuration_revision: None,
            deployment_token_revocable: false,
            generated_slots: Vec::new(),
        }
    }

    /// Whether the deployment's static token is safe to revoke. The manager
    /// sets it when the Operator reported that the pull Secret its Deployment
    /// references holds its own registry credential (or that no such Secret
    /// needs one). Command receivers built before capability files do not hold
    /// the token; they hold the deployment's commands-only key, which the
    /// manager revokes itself. Embedders that revoke the token wait for this.
    pub fn deployment_token_revocable(&self) -> bool {
        self.deployment_token_revocable
    }

    /// Secret inputs the manager generated for the deployment, as metadata
    /// only: the slot, its kind, a keyed digest and when it was written. The
    /// values stay in the manager's value store. Every step lists all of the
    /// deployment's generated slots, so a report that was lost is repeated.
    /// An embedder records a slot it does not know yet and leaves one it
    /// already tracks alone: a developer may have set the value themselves.
    pub fn generated_slots(&self) -> &[crate::values::ValueMeta] {
        &self.generated_slots
    }

    /// Approved configuration revision confirmed Running by an offline site.
    pub fn applied_configuration_revision(&self) -> Option<&str> {
        self.applied_configuration_revision.as_deref()
    }

    /// Operations an Operator installed without a release declares, without
    /// setting values. Opaque to OSS beyond forwarding it.
    pub fn operations_config(&self) -> Option<&alien_core::OperationsConfig> {
        self.operations_config.as_ref()
    }

    /// Application release the Operator observed in its environment, opaque
    /// to OSS beyond forwarding it. Read it before [`Self::into_parts`].
    pub fn application(&self) -> Option<&ObservedApplicationReport> {
        self.application.as_ref()
    }

    pub fn dynamic_containers(&self) -> Option<&[alien_core::sync::DynamicContainerReport]> {
        self.dynamic_containers.as_deref()
    }

    pub fn into_parts(self) -> (ReconcileData, Option<OperatorImageReport>) {
        (self.data, self.operator_image)
    }
}

/// Builder for optional reconciliation receipts. New optional metadata belongs
/// here so adding it does not break downstream [`ReconcileData`] literals.
pub struct ReconcileInputBuilder {
    data: ReconcileData,
    operator_image: Option<OperatorImageReport>,
    application: Option<ObservedApplicationReport>,
    dynamic_containers: Option<Vec<alien_core::sync::DynamicContainerReport>>,
    operations_config: Option<alien_core::OperationsConfig>,
    applied_configuration_revision: Option<String>,
    deployment_token_revocable: bool,
    generated_slots: Vec<crate::values::ValueMeta>,
}

impl ReconcileInputBuilder {
    /// Attach the metadata of the deployment's generated secret inputs.
    pub fn generated_slots(mut self, slots: Vec<crate::values::ValueMeta>) -> Self {
        self.generated_slots = slots;
        self
    }

    /// Attach the approved configuration revision confirmed by the site.
    pub fn applied_configuration_revision(mut self, revision: String) -> Self {
        self.applied_configuration_revision = Some(revision);
        self
    }

    pub fn operations_config(mut self, config: alien_core::OperationsConfig) -> Self {
        self.operations_config = Some(config);
        self
    }

    /// Attach whether the deployment's static token is safe to revoke.
    pub fn deployment_token_revocable(mut self, revocable: bool) -> Self {
        self.deployment_token_revocable = revocable;
        self
    }

    pub fn operator_image(mut self, operator_image: OperatorImageReport) -> Self {
        self.operator_image = Some(operator_image);
        self
    }

    pub fn application(mut self, application: ObservedApplicationReport) -> Self {
        self.application = Some(application);
        self
    }

    pub fn dynamic_containers(
        mut self,
        reports: Vec<alien_core::sync::DynamicContainerReport>,
    ) -> Self {
        self.dynamic_containers = Some(reports);
        self
    }

    pub fn build(self) -> ReconcileInput {
        ReconcileInput {
            data: self.data,
            operator_image: self.operator_image,
            application: self.application,
            dynamic_containers: self.dynamic_containers,
            operations_config: self.operations_config,
            applied_configuration_revision: self.applied_configuration_revision,
            deployment_token_revocable: self.deployment_token_revocable,
            generated_slots: self.generated_slots,
        }
    }
}

/// Result of a successful [`DeploymentStore::reconcile`] call.
pub struct ReconcileOutcome {
    pub record: DeploymentRecord,
    /// Bundles the Operator should download to catch up to the target
    /// enabled-plugin-set hash, opaque to OSS beyond forwarding it back to the
    /// Operator's next sync response.
    pub target_operations_bundle_set: Option<alien_core::sync::TargetOperationsBundleSet>,
    /// Complete container target set supplied by a multi-tenant embedder.
    pub target_dynamic_containers: Option<Vec<alien_core::sync::TargetDynamicContainer>>,
    /// Operator image this deployment's Operator should run, supplied by a
    /// multi-tenant embedder. The sync response sends it only when this
    /// manager serves no charts of its own.
    pub target_operator_image: Option<String>,
}

/// Persistence for deployments and deployment groups.
///
/// Every method takes `caller: &Subject`. Single-tenant impls
/// (`SqliteDeploymentStore`) ignore it. Multi-tenant embedders that proxy
/// through an upstream API can use `caller.bearer_token` to forward the
/// original request's authentication, so cross-tenant calls remain gated
/// by the inbound caller's scope rather than the embedder's own service
/// credential. Internal callers without an inbound request (background
/// loops, startup hooks) pass [`Subject::system`]; embedders that need to
/// know whether to fall back to a service credential must check
/// [`Subject::is_system`] explicitly — never use an empty `bearer_token`
/// as an implicit fallback signal, since a buggy validator could otherwise
/// silently escalate privilege.
///
/// `caller` is metadata-about-who; the per-method `params` / IDs are
/// data-to-act-on — never conflate the two on a single struct.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait DeploymentStore: Send + Sync {
    /// Record a successfully signed release bundle for an air-gapped deployment.
    /// Stores that expose download history record their own server timestamp.
    async fn record_airgapped_bundle_signed(
        &self,
        _caller: &crate::auth::Subject,
        _deployment_id: &str,
        _release_id: &str,
    ) -> Result<(), AlienError> {
        Ok(())
    }

    /// Record the version an Operator reports, without changing anything else
    /// about the deployment. Used when the sync is rejected (for example a
    /// protocol the Operator is too old for), so the deployment still shows
    /// which Operator is stuck. Stores that do not track it keep the default.
    async fn record_operator_version(
        &self,
        _caller: &crate::auth::Subject,
        _deployment_id: &str,
        _operator_version: &str,
    ) -> Result<(), AlienError> {
        Ok(())
    }

    /// Whether acquisition honors excluded IDs before applying its limit.
    /// Stores must opt in after their entire acquisition path supports exclusions.
    /// Other stores retain candidate-list filtering to avoid reacquiring skipped
    /// work while preserving their existing per-tick batching.
    fn supports_acquire_exclusions(&self) -> bool {
        false
    }

    /// Whether executable deployment targets require an operation claim.
    ///
    /// Stores backed by a control plane with durable deployment operations
    /// override this. The standalone SQLite store retains its single-row
    /// execution model and therefore has no operation to claim.
    fn requires_execution_claims(&self) -> bool {
        false
    }

    // --- Deployment CRUD ---

    async fn create_deployment(
        &self,
        caller: &crate::auth::Subject,
        params: CreateDeploymentParams,
    ) -> Result<DeploymentRecord, AlienError>;

    /// Allocate the installation identity and durable token without starting setup.
    /// The later import activates this same record. Implementations must persist
    /// the reservation and deployment together, including the original inputs.
    async fn create_setup_reservation(
        &self,
        _caller: &crate::auth::Subject,
        _params: CreateDeploymentParams,
        _reservation: SetupReservation,
    ) -> Result<DeploymentRecord, AlienError> {
        Err(AlienError::new(alien_error::GenericError {
            message: "This deployment store does not support setup reservations".to_string(),
        }))
    }

    /// Persist a deployment whose stack state was produced by a setup artifact
    /// (CloudFormation custom resource, Terraform provider, or Helm chart).
    /// Same idempotency contract as
    /// [`Self::get_deployment_by_name`] — callers should look up the existing
    /// record first; this method only handles the "doesn't exist yet" path.
    ///
    /// Implementations that proxy to an upstream API (platform mode) translate
    /// this into the upstream's import endpoint; SQLite-backed standalone
    /// stores insert directly with `stack_state` populated and `status` set
    /// from the params.
    async fn create_with_state(
        &self,
        caller: &crate::auth::Subject,
        params: CreateImportedDeploymentParams,
    ) -> Result<DeploymentRecord, AlienError>;

    /// Merge import-owned `stack_state` resources (and pin
    /// `current_release_id`) on an existing
    /// imported deployment. Used by `POST /v1/stack/import` when the request
    /// re-imports a deployment that was created by an earlier call —
    /// CloudFormation Update events, Terraform refresh+apply cycles, and Helm
    /// upgrades all fire this path. Implementations must update only
    /// import-owned fields/resources from the import payload and leave fields outside the
    /// import contract (status, deployment token, environment variables, …)
    /// untouched. `setup_metadata` advances the durable replay baseline for
    /// the registration operation that produced this update.
    async fn update_imported_stack_state(
        &self,
        caller: &crate::auth::Subject,
        deployment_id: &str,
        params: UpdateImportedDeploymentParams,
    ) -> Result<DeploymentRecord, AlienError>;

    /// Persist a cloud-verified setup import. Implementations must lock the
    /// current deployment assignment and setup binding, then recheck the
    /// binding revision and authority deadline before committing any change.
    /// No fallback to the ordinary credential-bearing mutation is permitted.
    async fn update_verified_setup_import(
        &self,
        _caller: &crate::auth::Subject,
        _authority: &crate::auth::verified_setup::VerifiedSetupImport,
        _params: UpdateImportedDeploymentParams,
    ) -> Result<DeploymentRecord, AlienError> {
        Err(crate::error::ErrorData::forbidden(
            "This deployment store does not support verified setup imports",
        )
        .into_generic())
    }

    async fn get_deployment(
        &self,
        caller: &crate::auth::Subject,
        id: &str,
    ) -> Result<Option<DeploymentRecord>, AlienError>;

    /// Save quota warning overrides without replacing other stack settings or
    /// scheduling execution. Callers must authorize deployment updates first.
    ///
    /// Implementations must validate identities for the deployment's cloud and
    /// atomically refuse missing, locked, or non-idle deployments. `false` means
    /// no write occurred; unsupported stores return an error. A failed preflight
    /// remains failed until the caller explicitly requests a retry.
    async fn set_quota_warning_overrides(
        &self,
        _caller: &crate::auth::Subject,
        _id: &str,
        _overrides: &[String],
    ) -> Result<bool, AlienError> {
        Err(crate::error::ErrorData::bad_request(
            "This manager cannot update saved quota warning overrides",
        )
        .into_generic())
    }

    async fn get_deployment_by_name(
        &self,
        caller: &crate::auth::Subject,
        deployment_group_id: &str,
        name: &str,
    ) -> Result<Option<DeploymentRecord>, AlienError>;

    async fn list_deployments(
        &self,
        caller: &crate::auth::Subject,
        filter: &DeploymentFilter,
    ) -> Result<Vec<DeploymentRecord>, AlienError>;

    /// IDs of the deployments matching `filter`.
    ///
    /// The deployment loop narrows acquisition to these when the store cannot exclude IDs itself.
    /// A store that can read IDs without decoding the rest of every record should, so that one
    /// record with stack or runtime state the current types reject does not stop the loop for
    /// every other deployment. Acquisition decodes each record it hands out on its own.
    async fn list_deployment_ids(
        &self,
        caller: &crate::auth::Subject,
        filter: &DeploymentFilter,
    ) -> Result<Vec<String>, AlienError> {
        Ok(self
            .list_deployments(caller, filter)
            .await?
            .into_iter()
            .map(|record| record.id)
            .collect())
    }

    /// Whether a deployment other than `excluding_deployment_id`, not deleted, runs in the GCP
    /// project numbered `project_number` using the same Alien `project_id`, or any Alien project
    /// when `project_id` is `None` (a repository every project shared).
    ///
    /// Cloud Run pulls as a project-scoped service agent, so every deployment in one project
    /// shares a registry grant for each repository. A revoke asks this before removing that grant, and the
    /// answer must cover every deployment: a missed one loses its image pulls.
    ///
    /// The answer depends only on each deployment's id, project, status and environment. A store that
    /// can read those without decoding the rest of every record should, so that one record with
    /// stack or runtime state the current types reject does not fail the revoke of every other
    /// deployment.
    async fn has_other_gcp_project_deployment(
        &self,
        caller: &crate::auth::Subject,
        project_number: &str,
        project_id: Option<String>,
        excluding_deployment_id: &str,
    ) -> Result<bool, AlienError> {
        let deployments = self
            .list_deployments(
                caller,
                &DeploymentFilter {
                    platforms: Some(vec![Platform::Gcp]),
                    ..Default::default()
                },
            )
            .await?;
        Ok(deployments.iter().any(|deployment| {
            deployment.id != excluding_deployment_id
                && project_id
                    .as_deref()
                    .is_none_or(|project_id| deployment.project_id == project_id)
                && !matches!(
                    deployment.status.as_str(),
                    "deleted" | "teardown-required" | "retention-required" | "retained"
                )
                && matches!(
                    &deployment.environment_info,
                    Some(EnvironmentInfo::Gcp(GcpEnvironmentInfo {
                        project_number: other,
                        ..
                    })) if other == project_number
                )
        }))
    }

    async fn delete_deployment(
        &self,
        caller: &crate::auth::Subject,
        id: &str,
    ) -> Result<(), AlienError>;

    /// Internal cleanup defaults to preserving durable data.
    async fn set_delete_pending(
        &self,
        caller: &crate::auth::Subject,
        id: &str,
    ) -> Result<(), AlienError> {
        self.set_delete_pending_with_policy(caller, id, alien_core::DeletionPolicy::Retain)
            .await
    }

    async fn set_delete_pending_with_policy(
        &self,
        caller: &crate::auth::Subject,
        id: &str,
        policy: alien_core::DeletionPolicy,
    ) -> Result<(), AlienError>;

    /// Whether this store decides if a retry is accepted.
    ///
    /// By default the manager applies its own rule to the stored record's
    /// status. A store whose record cannot show why a deployment needs a retry
    /// (for example, an update paused while the deployment keeps running)
    /// returns true: the manager then always calls `set_retry_requested` and
    /// returns that call's error to the caller unchanged.
    fn decides_retry_acceptance(&self) -> bool {
        false
    }

    /// Whether the controllers this manager runs enforce `endpointSourceRanges`
    /// on the deployment's public endpoints. A manager that does not enforce
    /// them refuses a non-empty list: a list that is saved while the endpoint
    /// stays open to everyone would say "restricted" and not be.
    ///
    /// Off by default; an embedder whose controllers apply the ranges returns true.
    fn enforces_endpoint_source_ranges(&self) -> bool {
        false
    }

    /// Whether this store keeps an installed deployment's compute when setup registers again,
    /// whatever the setup source sends. Registration then prepares the release with the kept
    /// compute, which is what the update runs with. The store still gets what setup sent, and
    /// saves [`compute_kept_over_setup`] without the pools the release removes
    /// ([`drop_removed_pools`]).
    ///
    /// Off by default: with no other way to change compute, setup is what changes it.
    fn keeps_compute_over_setup(&self) -> bool {
        false
    }

    async fn set_retry_requested(
        &self,
        caller: &crate::auth::Subject,
        id: &str,
    ) -> Result<(), AlienError>;

    async fn set_redeploy(&self, caller: &crate::auth::Subject, id: &str)
        -> Result<(), AlienError>;

    /// Set desired_release_id on a specific deployment.
    async fn set_deployment_desired_release(
        &self,
        caller: &crate::auth::Subject,
        deployment_id: &str,
        release_id: &str,
    ) -> Result<(), AlienError>;

    /// Queue an update to `target_release_id` for a deployment that settled
    /// Running on `current_release_id` with nothing queued. Returns whether it
    /// was queued; false when the deployment changed in the meantime.
    ///
    /// `routing` is the channel and pin the target was chosen from. A store
    /// that keeps routing queues the update only while the deployment's routing
    /// is still that, so a channel or pin change made after the choice is not
    /// overridden by it.
    ///
    /// Stores that decide targets themselves keep the default, which queues
    /// nothing.
    async fn retarget_settled_deployment(
        &self,
        _caller: &crate::auth::Subject,
        _deployment_id: &str,
        _current_release_id: &str,
        _target_release_id: &str,
        _routing: Option<crate::traits::DeploymentRouting>,
    ) -> Result<bool, AlienError> {
        Ok(false)
    }

    /// Set desired_release_id on eligible deployments when a new release is created.
    async fn set_desired_release(
        &self,
        caller: &crate::auth::Subject,
        release_id: &str,
        platform: Option<Platform>,
    ) -> Result<(), AlienError>;

    // --- Deployment loop coordination ---

    /// Acquire deployments that need processing. Sets locked_by on matched rows.
    async fn acquire(
        &self,
        caller: &crate::auth::Subject,
        session: &str,
        filter: &DeploymentFilter,
        limit: u32,
    ) -> Result<Vec<AcquiredDeployment>, AlienError>;

    /// Acquire deployments that need processing and explain explicit misses.
    ///
    /// Stores can override this when they can classify misses in the same
    /// transaction as acquisition. The default preserves compatibility for
    /// stores that only implement acquisition.
    async fn acquire_with_reasons(
        &self,
        caller: &crate::auth::Subject,
        session: &str,
        filter: &DeploymentFilter,
        limit: u32,
    ) -> Result<DeploymentAcquireResult, AlienError> {
        Ok(DeploymentAcquireResult {
            deployments: self.acquire(caller, session, filter, limit).await?,
            not_acquired: Vec::new(),
        })
    }

    /// Write new state back after processing.
    async fn reconcile(
        &self,
        caller: &crate::auth::Subject,
        data: ReconcileData,
    ) -> Result<ReconcileOutcome, AlienError>;

    /// Reconcile with optional process receipts supplied by newer callers.
    ///
    /// The default preserves compatibility for existing store implementations.
    /// Embedders that persist Operator image identity override this method and
    /// consume [`ReconcileInput::into_parts`].
    async fn reconcile_request(
        &self,
        caller: &crate::auth::Subject,
        request: ReconcileInput,
    ) -> Result<ReconcileOutcome, AlienError> {
        let (data, _) = request.into_parts();
        self.reconcile(caller, data).await
    }

    /// Renew an acquired deployment lease without changing deployment state.
    /// Implementations must compare the active session atomically and return a
    /// non-retryable error when the session no longer owns the deployment.
    async fn renew_lease(
        &self,
        caller: &crate::auth::Subject,
        deployment_id: &str,
        session: &str,
        execution_claim: Option<ExecutionClaim>,
    ) -> Result<(), AlienError>;

    /// Acknowledge an exact completed pull execution without applying its report.
    /// Returns false when completion cannot be established. Implementations must
    /// preserve any newer attempt and its lease, including within the same session.
    /// Stores that do not issue execution claims cannot establish completion and
    /// deliberately decline recovery. Claim-capable embedders implement this hook.
    async fn acknowledge_completed_execution(
        &self,
        _caller: &crate::auth::Subject,
        _deployment_id: &str,
        _session: &str,
        _execution_claim: &ExecutionClaim,
    ) -> Result<bool, AlienError> {
        Ok(false)
    }

    /// Release lock on a deployment.
    async fn release(
        &self,
        caller: &crate::auth::Subject,
        deployment_id: &str,
        session: &str,
        execution_claim: Option<ExecutionClaim>,
    ) -> Result<(), AlienError>;

    /// Undo an acquisition whose deployment never reached the runner.
    ///
    /// Releases the lease and puts back anything the acquire consumed, so the
    /// next runner acquires the deployment as this one would have. The default
    /// only releases: it suits stores whose acquire derives the runner's view
    /// (such as the retry request) from the claimed operation instead of
    /// consuming stored state. A store whose acquire clears stored state
    /// restores it here.
    async fn release_unused_acquisition(
        &self,
        caller: &crate::auth::Subject,
        acquired: &AcquiredDeployment,
        session: &str,
    ) -> Result<(), AlienError> {
        self.release(
            caller,
            &acquired.deployment.id,
            session,
            acquired.execution_claim.clone(),
        )
        .await
    }

    // --- Deployment groups ---

    async fn create_deployment_group(
        &self,
        caller: &crate::auth::Subject,
        params: CreateDeploymentGroupParams,
    ) -> Result<DeploymentGroupRecord, AlienError>;

    /// Create a deployment group with a specific ID (for dev mode well-known IDs).
    async fn create_deployment_group_with_id(
        &self,
        caller: &crate::auth::Subject,
        id: &str,
        params: CreateDeploymentGroupParams,
    ) -> Result<DeploymentGroupRecord, AlienError>;

    async fn get_deployment_group(
        &self,
        caller: &crate::auth::Subject,
        id: &str,
    ) -> Result<Option<DeploymentGroupRecord>, AlienError>;

    async fn list_deployment_groups(
        &self,
        caller: &crate::auth::Subject,
    ) -> Result<Vec<DeploymentGroupRecord>, AlienError>;

    /// Clean up stale locks from crashed sessions. Called on startup with
    /// `Subject::system()` from the standalone binary; embedders that mount
    /// the manager's startup hook into a request context can pass the request
    /// caller instead.
    async fn cleanup_stale_locks(&self, _caller: &crate::auth::Subject) -> Result<u64, AlienError> {
        Ok(0)
    }
}

impl DeploymentRecord {
    /// Authorization namespace from the registered record, never imported target metadata.
    pub fn gcp_federation_scope(&self) -> alien_core::GcpFederationScope {
        alien_core::GcpFederationScope {
            deployment_id: self.id.clone(),
        }
    }
}
