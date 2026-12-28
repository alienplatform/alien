pub mod azure;
pub mod compatibility;
pub mod compile_time;
pub mod controller_available;
pub mod deployment_prerequisites;
pub mod error;
pub mod mutations;
pub mod quotas;
mod remote_storage;
pub mod runner;
pub mod runtime;

use crate::error::Result;
use alien_core::{DeploymentConfig, Platform, Stack, StackState};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[cfg(feature = "runtime-checks")]
use alien_core::ClientConfig;

#[cfg(feature = "openapi")]
use utoipa::ToSchema;

/// Result of a preflight check
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "camelCase")]
pub struct CheckResult {
    /// Stable machine-readable check code
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Machine-readable check status
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<CheckStatus>,
    /// Description of the check
    pub check_description: Option<String>,
    /// Whether the check passed
    pub success: bool,
    /// Error messages (if any)
    pub errors: Vec<String>,
    /// Warning messages (if any)
    pub warnings: Vec<String>,
    /// Provider identities and observations for cloud quota checks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quota_results: Vec<quotas::QuotaResult>,
}

/// Machine-readable preflight status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[serde(rename_all = "camelCase")]
pub enum CheckStatus {
    Passed,
    Failed,
    Warning,
    Skipped,
    Unknown,
}

impl CheckResult {
    /// Create a successful check result
    pub fn success() -> Self {
        Self {
            code: None,
            status: Some(CheckStatus::Passed),
            success: true,
            errors: Vec::new(),
            warnings: Vec::new(),
            check_description: None,
            quota_results: Vec::new(),
        }
    }

    /// Create a check result with warnings
    pub fn with_warnings(warnings: Vec<String>) -> Self {
        Self {
            code: None,
            status: Some(CheckStatus::Warning),
            success: true,
            errors: Vec::new(),
            warnings,
            check_description: None,
            quota_results: Vec::new(),
        }
    }

    /// Create a failed check result
    pub fn failed(errors: Vec<String>) -> Self {
        Self {
            code: None,
            status: Some(CheckStatus::Failed),
            success: false,
            errors,
            warnings: Vec::new(),
            check_description: None,
            quota_results: Vec::new(),
        }
    }

    /// Create a failed check result with warnings
    pub fn failed_with_warnings(errors: Vec<String>, warnings: Vec<String>) -> Self {
        Self {
            code: None,
            status: Some(CheckStatus::Failed),
            success: false,
            errors,
            warnings,
            check_description: None,
            quota_results: Vec::new(),
        }
    }

    /// Add an error to the result
    pub fn add_error(&mut self, error: String) {
        self.errors.push(error);
        self.success = false;
        self.status = Some(CheckStatus::Failed);
    }

    /// Add a warning to the result
    pub fn add_warning(&mut self, warning: String) {
        self.warnings.push(warning);
        if self.success {
            self.status = Some(CheckStatus::Warning);
        }
    }

    /// Merge another check result into this one
    pub fn merge(&mut self, other: CheckResult) {
        self.quota_results.extend(other.quota_results);
        self.errors.extend(other.errors);
        self.warnings.extend(other.warnings);
        if !other.success {
            self.success = false;
        }
        self.status = Some(Self::status_for(self.success, &self.warnings));
    }

    /// Set the check description for this result
    pub fn with_check_description(mut self, check_description: String) -> Self {
        self.check_description = Some(check_description);
        self
    }

    /// Set stable metadata supplied by the registered check.
    pub fn with_check_metadata(
        mut self,
        code: Option<&'static str>,
        check_description: &'static str,
    ) -> Self {
        self.code = code.map(str::to_string);
        self.check_description = Some(check_description.to_string());
        // Preserve a non-derivable status a check set itself (skipped/unknown);
        // otherwise derive it from the pass/fail/warning outcome.
        if !matches!(
            self.status,
            Some(CheckStatus::Skipped) | Some(CheckStatus::Unknown)
        ) {
            self.status = Some(Self::status_for(self.success, &self.warnings));
        }
        self
    }

    fn status_for(success: bool, warnings: &[String]) -> CheckStatus {
        if !success {
            CheckStatus::Failed
        } else if !warnings.is_empty() {
            CheckStatus::Warning
        } else {
            CheckStatus::Passed
        }
    }
}

/// Where a Kubernetes deployment's cluster runs, as far as the caller knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClusterCloud {
    /// Not known: a release, a build or the one chart every Kubernetes target installs.
    Unknown,
    /// In no cloud Alien manages, such as a cluster on-premises.
    NoCloud,
    /// In this cloud: an eks, gke or aks cluster.
    Cloud(Platform),
}

impl ClusterCloud {
    /// The cluster of a deployment, whose config names its cloud or none.
    pub fn of_deployment(base_platform: Option<Platform>) -> Self {
        base_platform.map_or(Self::NoCloud, Self::Cloud)
    }

    /// The cluster a template or a build is for: the cloud a target names, or any cluster.
    pub fn of_target(base_platform: Option<Platform>) -> Self {
        base_platform.map_or(Self::Unknown, Self::Cloud)
    }
}

/// Validates stack configuration without requiring cloud access.
/// Can run during build time for early error detection.
#[async_trait::async_trait]
pub trait CompileTimeCheck: Send + Sync {
    /// Stable machine-readable check code
    fn code(&self) -> Option<&'static str> {
        None
    }

    /// User-facing description of what this check validates
    fn description(&self) -> &'static str;

    /// Condition to determine if this check should run
    fn should_run(&self, stack: &Stack, platform: Platform) -> bool;

    /// Run the check without cloud access
    async fn check(&self, stack: &Stack, platform: Platform) -> Result<CheckResult>;

    /// Run the check for a deployment on `platform` whose Kubernetes cluster runs where `cloud`
    /// says. Only a check whose answer depends on that cloud reads it.
    async fn check_on(
        &self,
        stack: &Stack,
        platform: Platform,
        _cloud: ClusterCloud,
    ) -> Result<CheckResult> {
        self.check(stack, platform).await
    }
}

/// Validates that the deployment target provides required environment capabilities.
///
/// Unlike compile-time checks, these checks need `DeploymentConfig` and therefore
/// run only during deployment preflights after stack mutations have added any
/// implicit infrastructure resources.
#[async_trait::async_trait]
pub trait DeploymentPrerequisiteCheck: Send + Sync {
    /// Stable machine-readable check code
    fn code(&self) -> Option<&'static str> {
        None
    }

    /// User-facing description of what this check validates
    fn description(&self) -> &'static str;

    /// Condition to determine if this check should run
    fn should_run(
        &self,
        stack: &Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> bool;

    /// Run the check without cloud access
    async fn check(
        &self,
        stack: &Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> Result<CheckResult>;
}

/// Validates cloud environment readiness with cloud client access.
/// Only runs during deployment time.
#[cfg(feature = "runtime-checks")]
#[async_trait::async_trait]
pub trait RuntimeCheck: Send + Sync {
    /// Stable machine-readable check code
    fn code(&self) -> Option<&'static str> {
        None
    }

    /// User-facing description of what this check validates
    fn description(&self) -> &'static str;

    /// Condition to determine if this check should run
    fn should_run(&self, stack: &Stack, platform: Platform) -> bool;

    /// Run the check with cloud client access
    async fn check(
        &self,
        stack: &Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
        client_config: &ClientConfig,
    ) -> Result<CheckResult>;
}

/// Validates compatibility between old and new stack configurations.
/// Runs during stack updates to prevent breaking changes.
#[async_trait::async_trait]
pub trait StackCompatibilityCheck: Send + Sync {
    /// Stable machine-readable check code
    fn code(&self) -> Option<&'static str> {
        None
    }

    /// User-facing description of what this check validates
    fn description(&self) -> &'static str;

    /// Compare old and new stacks for compatibility
    async fn check(&self, old_stack: &Stack, new_stack: &Stack) -> Result<CheckResult>;

    /// Compare stacks with the deployment settings that govern derived state.
    async fn check_with_config(
        &self,
        old_stack: &Stack,
        new_stack: &Stack,
        _config: &DeploymentConfig,
        _platform: alien_core::Platform,
    ) -> Result<CheckResult> {
        self.check(old_stack, new_stack).await
    }
}

/// Modifies the stack to ensure successful deployment.
/// Always runs at deployment time but does NOT query cloud state.
/// Mutations should only modify the stack based on stack configuration and stack state.
#[async_trait::async_trait]
pub trait StackMutation: Send + Sync {
    /// User-facing description of what this mutation does
    fn description(&self) -> &'static str;

    /// Condition to determine if this mutation should run
    fn should_run(
        &self,
        stack: &Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> bool;

    /// Apply the mutation to the stack
    async fn mutate(
        &self,
        stack: Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> Result<Stack>;

    /// This mutation for a deployment whose compute is known, when that changes what it does.
    fn for_deployment<'a>(
        &self,
        _deployment: mutations::DeploymentCompute<'a>,
    ) -> Option<Box<dyn StackMutation + 'a>> {
        None
    }
}

/// Registry of all available checks and mutations
pub struct PreflightRegistry {
    compile_time_checks: Vec<Box<dyn CompileTimeCheck>>,
    /// Compile-time checks that run only when building a new stack, never while deploying or
    /// rendering a setup template for an already-released one.
    build_time_checks: Vec<Box<dyn CompileTimeCheck>>,
    deployment_prerequisite_checks: Vec<Box<dyn DeploymentPrerequisiteCheck>>,
    #[cfg(feature = "runtime-checks")]
    runtime_checks: Vec<Box<dyn RuntimeCheck>>,
    compatibility_checks: Vec<Box<dyn StackCompatibilityCheck>>,
    mutations: Vec<Box<dyn StackMutation>>,
    /// Registered check codes; codes are a stable machine-readable namespace,
    /// so registration panics on a duplicate (a programming error).
    registered_check_codes: HashSet<&'static str>,
}

impl PreflightRegistry {
    /// Create a new empty registry
    pub fn new() -> Self {
        Self {
            compile_time_checks: Vec::new(),
            build_time_checks: Vec::new(),
            deployment_prerequisite_checks: Vec::new(),
            #[cfg(feature = "runtime-checks")]
            runtime_checks: Vec::new(),
            compatibility_checks: Vec::new(),
            mutations: Vec::new(),
            registered_check_codes: HashSet::new(),
        }
    }

    fn register_check_code(&mut self, code: Option<&'static str>) {
        if let Some(code) = code {
            assert!(
                self.registered_check_codes.insert(code),
                "duplicate preflight check code registered: {code}"
            );
        }
    }

    /// Create a registry with built-in checks and mutations
    pub fn with_built_ins() -> Self {
        let mut registry = Self::new();

        // Add compile-time checks
        registry.add_compile_time_check(Box::new(compile_time::AllowedUserResourcesCheck));
        registry.add_compile_time_check(Box::new(compile_time::UniqueResourcesCheck));
        registry.add_compile_time_check(Box::new(compile_time::ResourceEnabledValidCheck));
        registry.add_compile_time_check(Box::new(compile_time::FrozenResourceLifecycleCheck));
        registry.add_compile_time_check(Box::new(compile_time::ContainerLifecycleCheck));
        registry.add_compile_time_check(Box::new(compile_time::ContainerNetworkSettingsCheck));
        registry.add_compile_time_check(Box::new(compile_time::KubernetesWorkloadSettingsCheck));
        registry.add_compile_time_check(Box::new(compile_time::PublicWorkerLifecycleCheck));
        registry.add_compile_time_check(Box::new(compile_time::MachinesResourcesCheck));
        registry.add_compile_time_check(Box::new(compile_time::ComputePoolDataDiskCheck));
        registry.add_compile_time_check(Box::new(compile_time::LiveProvisionPermissionsCheck));
        registry.add_compile_time_check(Box::new(compile_time::ValidResourceDependenciesCheck));
        registry.add_compile_time_check(Box::new(compile_time::ResourceReferencesExistCheck));
        registry.add_compile_time_check(Box::new(compile_time::TriggerEdgeOwnershipCheck));
        registry.add_compile_time_check(Box::new(compile_time::SingleQueueTriggerCheck));
        registry.add_compile_time_check(Box::new(compile_time::LinkEnvironmentCheck));
        registry.add_compile_time_check(Box::new(
            compile_time::ServiceAccountImpersonateValidationCheck,
        ));
        registry.add_compile_time_check(Box::new(compile_time::NetworkSettingsPlatformCheck));
        registry.add_compile_time_check(Box::new(compile_time::PublicSubnetsRequiredCheck));
        registry.add_compile_time_check(Box::new(
            compile_time::sandbox_build_role_name::SandboxBuildRoleNameCheck,
        ));
        registry.add_compile_time_check(Box::new(
            compile_time::sandbox_platform_support::SandboxPlatformSupportCheck,
        ));
        registry.add_compile_time_check(Box::new(compile_time::sandbox_links::SandboxLinksCheck));
        registry.add_compile_time_check(Box::new(
            compile_time::sandbox_grants_placeable::SandboxGrantsPlaceableCheck,
        ));
        registry.add_compile_time_check(Box::new(
            compile_time::sandbox_template_permissions::SandboxTemplatePermissionsCheck,
        ));
        registry.add_compile_time_check(Box::new(
            compile_time::sandbox_image_permissions::SandboxImagePermissionsCheck,
        ));
        registry.add_compile_time_check(Box::new(compile_time::PermissionProfilesExistCheck));
        registry.add_compile_time_check(Box::new(compile_time::PermissionSetsExistCheck));
        registry.add_compile_time_check(Box::new(compile_time::IamInlinePolicySizeCheck));
        registry.add_compile_time_check(Box::new(compile_time::SingleExposedPortCheck));
        registry.add_compile_time_check(Box::new(compile_time::ResourceNameLengthCheck));
        registry.add_compile_time_check(Box::new(compile_time::ResourceIdPatternCheck));
        registry.add_compile_time_check(Box::new(compile_time::RedisPersistenceCheck));
        registry.add_compile_time_check(Box::new(compile_time::WorkerMemoryCheck));
        registry.add_compile_time_check(Box::new(compile_time::StorageLifecycleRulesCheck));
        registry.add_compile_time_check(Box::new(compile_time::StorageCorsCheck));
        registry.add_compile_time_check(Box::new(compile_time::StorageNotificationsCheck));
        registry.add_compile_time_check(Box::new(compile_time::QueueDeadLetterCheck));
        registry.add_compile_time_check(Box::new(compile_time::VolumeBackupsCheck));
        registry.add_compile_time_check(Box::new(compile_time::HealthCheckStartupTimeoutCheck));
        registry.add_compile_time_check(Box::new(
            compile_time::kubernetes_compute::KubernetesComputeCheck,
        ));

        registry.add_compile_time_check(Box::new(compile_time::StackInputsDefinitionCheck));

        // Add build-time-only checks. A rule added here applies to new releases; stacks
        // released before it existed keep deploying and updating.
        registry.add_build_time_check(Box::new(compile_time::StackInputPlatformsCheck));
        registry.add_build_time_check(Box::new(compile_time::StackInputEnvironmentConflictsCheck));
        registry.add_build_time_check(Box::new(compile_time::UniqueEndpointHostLabelsCheck));
        registry.add_build_time_check(Box::new(
            compile_time::MachinesContainerPublicEndpointsCheck,
        ));
        registry.add_build_time_check(Box::new(compile_time::MachinesDaemonPublicEndpointsCheck));
        registry.add_build_time_check(Box::new(compile_time::DaemonHostAccessPermissionsCheck));

        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::SandboxEgressGatewayCheck,
        ));
        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::AzureInternetSandboxGatewayProtocolCheck,
        ));
        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::AzureSandboxGroupFromSetupCheck,
        ));
        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::GcpInternetSandboxUnavailableCheck,
        ));

        // Add deployment prerequisite checks. These validate the concrete
        // deployment target/config, so they run only after deployment-time
        // mutations have produced the final stack shape.
        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::PrivateEndpointAccessCheck,
        ));
        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::KubernetesBaseDomainCheck,
        ));
        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::ManagedContainerBackendRequiredCheck,
        ));
        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::DomainMetadataRequiredCheck,
        ));
        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::AwsLiveManagementPermissionsSetupCheck,
        ));
        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::AwsExactPermissionsSetupOwnedCheck,
        ));
        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::TargetResourcesResolveCheck,
        ));
        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::MachinesInfrastructureFrozenCheck,
        ));
        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::ExternalBindingsRequiredCheck,
        ));
        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::ExternalBindingsTypeCheck,
        ));
        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::ControllerAvailableCheck,
        ));
        registry.add_deployment_prerequisite_check(Box::new(remote_storage::ExternalBindingCheck));
        registry.add_deployment_prerequisite_check(Box::new(
            deployment_prerequisites::ExternalBindingStillBoundCheck,
        ));
        registry
            .add_deployment_prerequisite_check(Box::new(compile_time::CapacityGroupProfileCheck));

        // Add compatibility checks
        registry.add_compatibility_check(Box::new(compatibility::PermissionProfilesUnchangedCheck));
        registry.add_compatibility_check(Box::new(compatibility::SandboxSetupInputsUnchangedCheck));
        registry.add_compatibility_check(Box::new(compile_time::ContainerNetworkSettingsCheck));

        // Add runtime checks
        #[cfg(feature = "runtime-checks")]
        {
            // TODO: Add runtime checks
            // registry.add_runtime_check(Box::new(runtime::CloudConnectivityCheck));
            registry.add_runtime_check(Box::new(runtime::CloudQuotasCheck));
            registry.add_runtime_check(Box::new(runtime::aws_replication::ReplicationRulesCheck));
            registry.add_runtime_check(Box::new(
                runtime::gcp_sandbox_gateway::GcpSandboxGatewayRegionCheck,
            ));
            registry.add_runtime_check(Box::new(
                runtime::gcp_sandbox_gateway::GcpSandboxPlacementCheck,
            ));
            // registry.add_runtime_check(Box::new(runtime::CloudApisEnabledCheck));
            // registry.add_runtime_check(Box::new(runtime::SufficientPermissionsCheck));
        }

        // Add mutations in order of execution.
        //
        // Mutations are evaluated incrementally: each mutation's should_run() is checked
        // against the current (already-mutated) stack, not the original. This is critical
        // because some mutations create resources (e.g., SecretsVaultMutation adds a vault)
        // that later mutations need to see.
        //
        // The ordering follows four phases:
        //
        //   Phase 1 — Global infrastructure (always needed, no resource-type checks)
        //   Phase 2 — Resource creation (adds new resources based on user config)
        //   Phase 3 — Platform infrastructure & service activations (react to resource types)
        //   Phase 4 — Dependency wiring (must run last, after all resources exist)
        //
        // Phase 3 MUST run after Phase 2 so it can see all resource types, including
        // mutation-created ones. For example, GcpServiceActivationMutation needs to see the
        // vault created by SecretsVaultMutation to add enable-secret-manager.
        //
        // Within each phase, order doesn't affect correctness — provisioning order is
        // determined by the dependency graph, not mutation order.

        // Phase 0: Platform normalization (adjust values before anything else)
        registry.add_mutation(Box::new(mutations::ProtectedManagementRefusalMutation));
        registry.add_mutation(Box::new(mutations::ProtectedRedisRefusalMutation));
        registry.add_mutation(Box::new(mutations::SandboxSetupOwnedMutation));
        registry.add_mutation(Box::new(mutations::ContainerResourcesMutation));
        registry.add_mutation(Box::new(mutations::AzureMemoryAdjustmentMutation));

        // Phase 1: Global infrastructure
        registry.add_mutation(Box::new(mutations::NetworkMutation));
        registry.add_mutation(Box::new(mutations::AzureResourceGroupMutation));

        // Phase 2: Resource creation
        registry.add_mutation(Box::new(mutations::KubernetesClusterMutation));
        // Add the gateway before compute sizing, vault grants, and service accounts.
        registry.add_mutation(Box::new(mutations::SandboxGatewayMutation));
        registry.add_mutation(Box::new(mutations::ComputeClusterMutation));
        registry.add_mutation(Box::new(mutations::AzurePublicEndpointIdentityMutation));
        registry.add_mutation(Box::new(mutations::RemoteStackManagementMutation));
        registry.add_mutation(Box::new(mutations::SigningVerifierMutation));
        registry.add_mutation(Box::new(mutations::SecretsVaultMutation));
        registry.add_mutation(Box::new(mutations::DeployerSecretsVaultMutation));
        registry.add_mutation(Box::new(mutations::SandboxBundleStorageMutation));
        registry.add_mutation(Box::new(mutations::RemoteBindingsMutation));
        registry.add_mutation(Box::new(mutations::ResourceLinkPermissionsMutation));
        registry.add_mutation(Box::new(mutations::ServiceAccountMutation));
        registry.add_mutation(Box::new(mutations::ExtensionIdentityMutation));

        // Phase 3: Service activations and platform infrastructure
        // These scan resource types to decide what to create, so they must see all
        // resources from Phase 2 (vault, etc.)
        registry.add_mutation(Box::new(mutations::AzureServiceActivationMutation));
        registry.add_mutation(Box::new(mutations::GcpAgentPlatformEngineMutation));
        registry.add_mutation(Box::new(mutations::GcpServiceActivationMutation));
        registry.add_mutation(Box::new(mutations::AzureContainerAppsEnvironmentMutation));
        registry.add_mutation(Box::new(mutations::AzureServiceBusNamespaceMutation));
        registry.add_mutation(Box::new(mutations::AzureStorageAccountMutation));

        // Phase 3b: Management permissions (must run AFTER all resource-creating mutations
        // so it can see every resource including service activations, service accounts,
        // vaults, etc. and generate the correct permission profile)
        registry.add_mutation(Box::new(mutations::ManagementPermissionProfileMutation));

        // Phase 4: Dependency wiring (must be last, after all resources exist)
        registry.add_mutation(Box::new(mutations::SandboxGatewayLinksMutation));
        registry.add_mutation(Box::new(mutations::ServiceAccountDependenciesMutation));
        registry.add_mutation(Box::new(mutations::InfrastructureDependenciesMutation));

        registry
    }

    /// Add a compile-time check
    /// The registered mutations in run order, for a test that depends on one running before
    /// another. Test-only: the order is an implementation detail everywhere else.
    #[cfg(test)]
    pub(crate) fn mutation_descriptions(&self) -> Vec<&'static str> {
        self.mutations
            .iter()
            .map(|mutation| mutation.description())
            .collect()
    }

    pub fn add_compile_time_check(&mut self, check: Box<dyn CompileTimeCheck>) {
        self.register_check_code(check.code());
        self.compile_time_checks.push(check);
    }

    /// Add a compile-time check that runs only when building a new stack.
    pub fn add_build_time_check(&mut self, check: Box<dyn CompileTimeCheck>) {
        self.register_check_code(check.code());
        self.build_time_checks.push(check);
    }

    /// Add a deployment prerequisite check
    pub fn add_deployment_prerequisite_check(
        &mut self,
        check: Box<dyn DeploymentPrerequisiteCheck>,
    ) {
        self.register_check_code(check.code());
        self.deployment_prerequisite_checks.push(check);
    }

    /// Add a runtime check
    #[cfg(feature = "runtime-checks")]
    pub fn add_runtime_check(&mut self, check: Box<dyn RuntimeCheck>) {
        self.register_check_code(check.code());
        self.runtime_checks.push(check);
    }

    /// Add a compatibility check
    pub fn add_compatibility_check(&mut self, check: Box<dyn StackCompatibilityCheck>) {
        self.register_check_code(check.code());
        self.compatibility_checks.push(check);
    }

    /// Add a mutation
    pub fn add_mutation(&mut self, mutation: Box<dyn StackMutation>) {
        self.mutations.push(mutation);
    }

    /// Keep only the mutations `keep` accepts, in their order.
    pub fn retain_mutations(&mut self, mut keep: impl FnMut(&dyn StackMutation) -> bool) {
        self.mutations.retain(|mutation| keep(mutation.as_ref()));
    }

    /// Get compile-time checks that should run for the given stack and platform
    pub fn get_compile_time_checks(
        &self,
        stack: &Stack,
        platform: Platform,
    ) -> Vec<&dyn CompileTimeCheck> {
        self.compile_time_checks
            .iter()
            .filter(|check| check.should_run(stack, platform))
            .map(|check| check.as_ref())
            .collect()
    }

    /// Get the checks that run only when building a new stack.
    pub fn get_build_time_checks(
        &self,
        stack: &Stack,
        platform: Platform,
    ) -> Vec<&dyn CompileTimeCheck> {
        self.build_time_checks
            .iter()
            .filter(|check| check.should_run(stack, platform))
            .map(|check| check.as_ref())
            .collect()
    }

    /// Get compile-time checks for template generation.
    pub fn get_template_checks(
        &self,
        stack: &Stack,
        platform: Platform,
    ) -> Vec<&dyn CompileTimeCheck> {
        self.compile_time_checks
            .iter()
            .filter(|check| check.should_run(stack, platform))
            .map(|check| check.as_ref())
            .collect()
    }

    /// Get deployment prerequisite checks that should run for the final stack/config.
    pub fn get_deployment_prerequisite_checks(
        &self,
        stack: &Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> Vec<&dyn DeploymentPrerequisiteCheck> {
        self.deployment_prerequisite_checks
            .iter()
            .filter(|check| check.should_run(stack, stack_state, config))
            .map(|check| check.as_ref())
            .collect()
    }

    /// Get runtime checks that should run for the given stack and platform
    #[cfg(feature = "runtime-checks")]
    pub fn get_runtime_checks(&self, stack: &Stack, platform: Platform) -> Vec<&dyn RuntimeCheck> {
        self.runtime_checks
            .iter()
            .filter(|check| check.should_run(stack, platform))
            .map(|check| check.as_ref())
            .collect()
    }

    /// Get all compatibility checks
    pub fn get_compatibility_checks(&self) -> Vec<&dyn StackCompatibilityCheck> {
        self.compatibility_checks
            .iter()
            .map(|check| check.as_ref())
            .collect()
    }

    /// Get mutations that should run for the given stack, stack state, and config.
    ///
    /// NOTE: This filters against a single snapshot of the stack. For incremental
    /// evaluation (where each mutation sees the stack modified by prior mutations),
    /// use `get_all_mutations()` and check `should_run()` in the execution loop.
    pub fn get_mutations(
        &self,
        stack: &Stack,
        stack_state: &StackState,
        config: &DeploymentConfig,
    ) -> Vec<&dyn StackMutation> {
        self.mutations
            .iter()
            .filter(|mutation| mutation.should_run(stack, stack_state, config))
            .map(|mutation| mutation.as_ref())
            .collect()
    }

    /// Get all registered mutations in execution order, without filtering.
    ///
    /// Used by the runner to evaluate `should_run()` incrementally against the
    /// current stack state after each mutation has been applied.
    pub fn get_all_mutations(&self) -> Vec<&dyn StackMutation> {
        self.mutations
            .iter()
            .map(|mutation| mutation.as_ref())
            .collect()
    }
}

impl Default for PreflightRegistry {
    fn default() -> Self {
        Self::with_built_ins()
    }
}

/// `text` with `\` and each control, bidi or line separator character escaped (`\\`,
/// `\u{1b}`, `\n`, `\u{202e}`), so it prints as the text it holds. A check message quotes what
/// the stack and its extensions' manifests hold through this; whatever prints a message passes
/// it through [`escape_for_display`], which leaves `\` alone, so quoted text is escaped once.
pub fn escape_control_characters(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => escaped.push_str("\\\\"),
            c if changes_how_text_prints(c) => escaped.extend(c.escape_default()),
            c => escaped.push(c),
        }
    }
    escaped
}

/// `text` with each control, bidi or line separator character escaped but its line breaks and
/// `\`, for printing a message whose quoted text [`escape_control_characters`] escaped.
pub fn escape_for_display(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => escaped.push(c),
            c if changes_how_text_prints(c) => escaped.extend(c.escape_default()),
            c => escaped.push(c),
        }
    }
    escaped
}

fn changes_how_text_prints(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}')
}

#[cfg(test)]
mod escape_tests {
    use super::{escape_control_characters, escape_for_display};

    /// A real escape and the text `\u{1b}` print apart, and a bidi override or line separator
    /// prints as its code point instead of reordering or breaking the line.
    #[test]
    fn quoted_text_prints_as_the_text_it_holds() {
        assert_eq!(
            escape_control_characters(
                "a\u{1b}[2J \\u{1b}[2J \u{202e}b\u{2066}\u{2028}\n\u{7f}\u{85}"
            ),
            "a\\u{1b}[2J \\\\u{1b}[2J \\u{202e}b\\u{2066}\\u{2028}\\n\\u{7f}\\u{85}"
        );
    }

    /// Printing a message whose quoted text was escaped leaves that text as it is, and still
    /// escapes what the message holds unquoted, keeping its line breaks.
    #[test]
    fn a_printed_message_is_escaped_once() {
        let quoted = escape_control_characters("acme\u{1b}[2J \\ \u{202e}");
        let message = format!("Extension name '{quoted}' is refused:\nfix\r\u{1b}[31m it");
        assert_eq!(
            escape_for_display(&message),
            "Extension name 'acme\\u{1b}[2J \\\\ \\u{202e}' is refused:\nfix\\r\\u{1b}[31m it"
        );
    }
}

/// Summary of all preflight results
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreflightSummary {
    /// Number of checks that passed
    pub passed_checks: usize,
    /// Number of checks that failed
    pub failed_checks: usize,
    /// Total number of warnings
    pub warning_count: usize,
    /// All check results
    pub results: Vec<CheckResult>,
    /// Whether all checks passed
    pub success: bool,
}

impl PreflightSummary {
    /// Create a new preflight summary from results
    pub fn from_results(results: Vec<CheckResult>) -> Self {
        let passed_checks = results.iter().filter(|r| r.success).count();
        let failed_checks = results.iter().filter(|r| !r.success).count();
        let warning_count = results.iter().map(|r| r.warnings.len()).sum();
        let success = failed_checks == 0;

        Self {
            passed_checks,
            failed_checks,
            warning_count,
            results,
            success,
        }
    }

    /// Get all error messages
    pub fn get_errors(&self) -> Vec<String> {
        self.results
            .iter()
            .flat_map(|result| {
                let name = result
                    .check_description
                    .as_deref()
                    .unwrap_or("Unknown check");
                result
                    .errors
                    .iter()
                    .map(move |err| format!("{}: {}", name, err))
            })
            .collect()
    }

    /// Get all warning messages
    pub fn get_warnings(&self) -> Vec<String> {
        self.results
            .iter()
            .flat_map(|result| {
                let name = result
                    .check_description
                    .as_deref()
                    .unwrap_or("Unknown check");
                result
                    .warnings
                    .iter()
                    .map(move |warn| format!("{}: {}", name, warn))
            })
            .collect()
    }
}
