//! # Infrastructure Controller Testing Guide
//!
//! This module provides utilities and guidance for testing infrastructure controllers.
//! When you're writing tests for a new controller, you'll want to cover three main scenarios.
//!
//! ## Testing Strategy for Infrastructure Controllers
//!
//! ### Volume Tests: Testing the Happy Path
//!
//! Start with volume tests that verify your controller works correctly across many different
//! resource configurations. These tests focus on the core lifecycle: creating resources,
//! updating them, and cleaning them up.
//!
//! For example, if you're testing a role controller, you might test it with:
//! - A basic role with no permissions
//! - A role with storage permissions
//! - A role with complex mixed permissions
//! - A management role with special settings
//!
//! These tests use basic mocks and run quickly, making them perfect for catching regressions
//! when you refactor controller logic. Use `#[rstest]` with multiple fixtures to test
//! many configurations at once.
//!
//! ### Resilience Tests: When Things Go Wrong
//!
//! Real cloud infrastructure is messy. Resources get deleted outside your control, APIs fail,
//! and cleanup operations need to handle missing resources gracefully. Test these scenarios
//! by mocking cloud APIs to return "not found" errors.
//!
//! For example, test what happens when you try to delete a role but:
//! - The IAM policy was already deleted
//! - The role itself is missing
//! - Both the policy and role are gone
//!
//! Your controller should handle these cases without failing, since the end goal
//! (the resource is gone) is achieved.
//!
//! ### Validation Tests: Getting the Details Right
//!
//! Finally, write focused tests that validate the exact API calls your controller makes.
//! These tests ensure you're sending the right data to cloud APIs - correct policy documents,
//! proper resource names, valid configurations.
//!
//! Use `.withf()` expectations to inspect the actual requests being made. For example,
//! verify that a management role generates the correct assume role policy, or that
//! storage permissions result in the expected S3 actions in the policy document.
//!
//! ## How to Write Controller Tests
//!
//! ### Setting Up Mocks
//!
//! All cloud client APIs in Alien come with built-in mock support using [MockAll](https://github.com/asomers/mockall).
//! This makes it easy to simulate cloud API responses:
//!
//! ```rust
//! use alien_aws_clients::iam::{MockIamApi, CreateRoleResponse, CreateRoleResult, Role};
//!
//! # fn create_successful_response() -> CreateRoleResponse {
//! #     CreateRoleResponse {
//! #         create_role_result: CreateRoleResult {
//! #             role: Role {
//! #                 path: "/".to_string(),
//! #                 role_name: "test-role".to_string(),
//! #                 role_id: "AROAEXAMPLE123".to_string(),
//! #                 arn: "arn:aws:iam::123456789012:role/test-role".to_string(),
//! #                 create_date: "2023-01-01T00:00:00Z".to_string(),
//! #                 assume_role_policy_document: None,
//! #                 description: None,
//! #                 max_session_duration: None,
//! #                 permissions_boundary: None,
//! #                 tags: None,
//! #                 role_last_used: None,
//! #             },
//! #         },
//! #     }
//! # }
//! let mut mock_iam = MockIamApi::new();
//! mock_iam
//!     .expect_create_role()
//!     .returning(|_| Ok(create_successful_response()));
//!
//! // For validation tests, inspect the actual requests:
//! mock_iam
//!     .expect_create_role()
//!     .withf(|request| {
//!         request.role_name == "test-role" &&
//!         request.assume_role_policy_document.contains("sts:AssumeRole")
//!     })
//!     .returning(|_| Ok(create_successful_response()));
//! ```
//!
//! ### Organizing Test Data with Fixtures
//!
//! Create a `fixtures.rs` module alongside your tests. Use `rstest::fixture` to define
//! different resource configurations you want to test:
//!
//! ```rust
//! # use alien_core::{Storage, Worker, WorkerCode};
//! use rstest::fixture;
//!
//! #[fixture]
//! pub(crate) fn basic_storage() -> Storage {
//!     Storage::new("basic-storage".to_string()).build()
//! }
//!
//! #[fixture]
//! pub(crate) fn basic_function() -> Worker {
//!     Worker::new("basic-function".to_string())
//!         .code(WorkerCode::Image { image: "test:latest".to_string() })
//!         .permissions("execute".to_string())
//!         .build()
//! }
//! ```
//!
//! Create a separate section in your fixtures file for dependency resources that multiple
//! test configurations need:
//!
//! ```rust
//! # use alien_core::{Storage, Worker, WorkerCode};
//! # use rstest::fixture;
//! // ─────────────── DEPENDENCY FIXTURES ───────────────────────────────
//!
//! #[fixture]
//! pub(crate) fn test_storage() -> Storage {
//!     Storage::new("test-storage".to_string()).build()
//! }
//!
//! #[fixture]
//! pub(crate) fn test_function() -> Worker {
//!     Worker::new("test-function".to_string())
//!         .code(WorkerCode::Image { image: "test:latest".to_string() })
//!         .permissions("execute".to_string())
//!         .build()
//! }
//! ```
//!
//! ### The SingleControllerExecutor
//!
//! This module provides a `SingleControllerExecutor` that lets you test a controller in isolation.
//! Set up your resource, mock dependencies, and run through the complete lifecycle:
//!
//! ```rust,no_run
//! # use alien_infra::controller_test::SingleControllerExecutor;
//! # use alien_infra::AwsStorageController;
//! # use alien_core::{Storage, Platform, ResourceStatus};
//! # #[tokio::main]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let storage = Storage::new("test-storage".to_string()).build();
//! # let updated_storage = Storage::new("test-storage".to_string()).versioning(true).build();
//! let mut executor = SingleControllerExecutor::builder()
//!     .resource(storage)
//!     .controller(AwsStorageController::default())
//!     .platform(Platform::Aws)
//!     .build()
//!     .await
//!     .unwrap();
//!
//! // Create the resource
//! executor.run_until_terminal().await.unwrap();
//! assert_eq!(executor.status(), ResourceStatus::Running);
//!
//! // Update it
//! executor.update(updated_storage).unwrap();
//! executor.run_until_terminal().await.unwrap();
//!
//! // Clean it up
//! executor.delete().unwrap();
//! executor.run_until_terminal().await.unwrap();
//! assert_eq!(executor.status(), ResourceStatus::Deleted);
//! # Ok(())
//! # }
//! ```
//!
//! ## Putting It All Together
//!
//! Here's what a complete test file structure looks like:
//!
//! ```rust,ignore
//! use rstest::rstest;
//!
//! // Volume test: test many configurations with minimal setup
//! #[rstest]
//! #[case::basic(basic_role())]
//! #[case::with_permissions(role_with_storage_permissions())]
//! #[case::complex(role_complex_permissions())]
//! #[tokio::test]
//! async fn test_create_and_delete_flow_succeeds(#[case] role: Role) {
//!     let mock_provider = setup_happy_path_mocks(&role.id);
//!     
//!     let mut executor = SingleControllerExecutor::builder()
//!         .resource(role)
//!         .controller(AwsRoleController::default())
//!         .platform(Platform::Aws)
//!         .service_provider(mock_provider)
//!         .build()
//!         .await
//!         .unwrap();
//!     
//!     executor.run_until_terminal().await.unwrap();
//!     assert_eq!(executor.status(), ResourceStatus::Running);
//!     
//!     executor.delete().unwrap();
//!     executor.run_until_terminal().await.unwrap();
//!     assert_eq!(executor.status(), ResourceStatus::Deleted);
//! }
//!
//! // Resilience test: what happens when things are already gone?
//! #[tokio::test]
//! async fn test_deletion_when_policy_missing() {
//!     let mut mock_iam = MockIamApi::new();
//!     mock_iam
//!         .expect_delete_role_policy()
//!         .returning(|_, _| Err(not_found_error()));
//!     mock_iam
//!         .expect_delete_role()
//!         .returning(|_| Ok(()));
//!     
//!     // Should succeed even though policy deletion failed
//!     // ... rest of test
//! }
//!
//! // Validation test: check the actual API calls
//! #[tokio::test]
//! async fn test_management_role_gets_correct_policy() {
//!     let mut mock_iam = MockIamApi::new();
//!     mock_iam
//!         .expect_create_role()
//!         .withf(|request| {
//!             request.assume_role_policy_document.contains("123456789012") &&
//!             request.assume_role_policy_document.contains("sts:AssumeRole")
//!         })
//!         .returning(|_| Ok(success_response()));
//!     
//!     // ... rest of test
//! }
//! ```

use crate::core::{
    DefaultPlatformServiceProvider, HeartbeatCollector, PlatformServiceProvider,
    ResourceController, ResourceControllerContext, ResourceControllerStepResult, ResourceRegistry,
};
use crate::error::{ErrorData, Result};
use crate::worker::{AwsWorkerController, AzureWorkerController, GcpWorkerController};
// Note: Role controllers removed - now using ServiceAccount and permission profiles
use crate::infra_requirements::AzureContainerAppsEnvironmentController;
use crate::infra_requirements::AzureResourceGroupController;
use crate::infra_requirements::AzureServiceBusNamespaceController;
use crate::infra_requirements::AzureStorageAccountController;
use crate::storage::{AwsStorageController, AzureStorageController, GcpStorageController};
use alien_aws_clients::{AwsClientConfig, AwsClientConfigExt as _};
use alien_azure_clients::{AzureClientConfig, AzureClientConfigExt as _};
use alien_core::ClientConfig;
use alien_core::{
    AwsManagementConfig, AzureContainerAppsEnvironment, AzureResourceGroup,
    AzureServiceBusNamespace, AzureStorageAccount, ComputeBackend, DeploymentConfig,
    DomainMetadata, EnvironmentVariablesSnapshot, ExternalBinding, ExternalBindings,
    ManagementConfig, Platform, Resource, ResourceDefinition, ResourceEntry, ResourceHeartbeat,
    ResourceLifecycle, ResourceOutputs, ResourceRef, ResourceStatus, Stack, StackResourceState,
    StackSettings, StackState, Storage, Worker, WorkerCode,
};
use alien_error::{AlienError, Context, IntoAlienError};
use alien_gcp_clients::{GcpClientConfig, GcpClientConfigExt as _};
use alien_preflights::runner::PreflightRunner;
use indexmap::IndexMap;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tracing::{debug, info};

/// Asserts that no wait suggested during one phase (create, update, delete) is shorter than
/// `min_delay`; a shorter wait would hammer the cloud API in production.
pub fn assert_polling_delays(delays: &[Duration], min_delay: Duration, phase: &str) {
    assert!(
        delays.iter().all(|delay| *delay >= min_delay),
        "{phase} polls should each wait at least {min_delay:?}, got {delays:?}"
    );
}

/// How [`SingleControllerExecutor`] waits between controller steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DelayMode {
    /// Record each suggested delay and continue at once. Mocked providers answer
    /// immediately, so sleeping only adds wall-clock time.
    #[default]
    Record,
    /// Sleep for each suggested delay. For tests against real cloud APIs.
    Real,
}

/// Longest delay a controller may suggest between steps. Anything longer is a polling bug
/// (for example a seconds/milliseconds mix-up) that would stall a real deployment.
pub const MAX_SUGGESTED_DELAY: Duration = Duration::from_secs(10 * 60);

/// A simplified executor for testing a single controller.
///
/// This executor allows you to test a controller in isolation, including update and delete operations.
///
/// # Example
/// ```rust,no_run
/// use alien_infra::controller_test::SingleControllerExecutor;
/// use alien_infra::AwsStorageController;
/// use alien_core::{Storage, Platform, ResourceStatus};
///
/// #[tokio::test]
/// async fn test_storage_lifecycle() {
///     let storage = Storage::new("test-storage".to_string()).build();
///     let updated_storage = Storage::new("test-storage".to_string()).versioning(true).build();
///
///     let mut executor = SingleControllerExecutor::builder()
///         .resource(storage)
///         .controller(AwsStorageController::default())
///         .platform(Platform::Aws)
///         .build()
///         .await
///         .unwrap();
///
///     executor.run_until_terminal().await.unwrap();
///     assert_eq!(executor.status(), ResourceStatus::Running);
///
///     executor.update(updated_storage).unwrap();
///     executor.run_until_terminal().await.unwrap();
///     assert_eq!(executor.status(), ResourceStatus::Running);
///
///     executor.delete().unwrap();
///     executor.run_until_terminal().await.unwrap();
///     assert_eq!(executor.status(), ResourceStatus::Deleted);
/// }
/// ```
/// The deployment id the harness runs every controller under.
pub const TEST_DEPLOYMENT_ID: &str = "dep_test";

pub struct SingleControllerExecutor {
    // The controller being tested
    controller: Box<dyn ResourceController>,
    // The resource ID
    resource_id: String,
    // Platform and config
    platform: Platform,
    client_config: ClientConfig,
    // User-provided stack settings
    stack_settings: StackSettings,
    release_statements: Option<alien_core::ReleaseStatements>,
    signed_config: Option<alien_core::SignedStatement>,
    input_values: std::collections::HashMap<String, serde_json::Value>,
    setup_run: bool,
    setup_run_id: Option<String>,
    // Platform management configuration
    management_config: Option<ManagementConfig>,
    management_external_id: Option<alien_core::ManagementExternalId>,
    gcp_federation_scope: Option<alien_core::GcpFederationScope>,
    // Compute backend configuration for managed containers
    compute_backend: Option<ComputeBackend>,
    // Environment variables snapshot for deployment config
    environment_variables: EnvironmentVariablesSnapshot,
    // External resource bindings exposed to the controller under test
    external_bindings: ExternalBindings,
    // Deployment monitoring configuration
    monitoring: Option<alien_core::OtlpConfig>,
    // Domain metadata for public resources (certificates, DNS)
    domain_metadata: Option<DomainMetadata>,
    // Volume restore requests carried in the deployment config
    volume_restores: Vec<alien_core::VolumeRestoreRequest>,
    deletion_policy: alien_core::DeletionPolicy,
    // Public endpoint URL overrides for testing.
    public_endpoints: Option<alien_core::PublicEndpointUrls>,
    runtime_identity_audience: Option<String>,
    deployment_token: Option<String>,
    // Stack and state
    desired_stack: Stack,
    stack_state: StackState,
    // Registry for environment providers
    registry: Arc<ResourceRegistry>,
    // Client provider
    service_provider: Arc<dyn PlatformServiceProvider>,
    // Resource prefix
    resource_prefix: String,
    // Heartbeats emitted by the most recent step.
    last_heartbeats: Vec<ResourceHeartbeat>,
    initial_setup_authority: alien_core::InitialSetupAuthority,
    // How to wait between steps, and the delays the controller suggested so far.
    delay_mode: DelayMode,
    suggested_delays: Vec<Duration>,
    manager_url: Option<String>,
    native_image_host: Option<String>,
}

/// The registry hosts a test asked for, over the config's defaults.
trait WithRegistryHosts {
    fn with_registry_hosts(
        self,
        manager_url: &Option<String>,
        native_host: &Option<String>,
    ) -> Self;
}

impl WithRegistryHosts for DeploymentConfig {
    fn with_registry_hosts(
        mut self,
        manager_url: &Option<String>,
        native_host: &Option<String>,
    ) -> Self {
        if let Some(url) = manager_url {
            self.manager_url = Some(url.clone());
        }
        self.native_image_host = native_host.clone();
        self
    }
}

impl SingleControllerExecutor {
    /// Creates a new builder for the SingleControllerExecutor.
    pub fn builder() -> SingleControllerExecutorBuilder {
        SingleControllerExecutorBuilder::new()
    }

    /// Runs a single step of the controller.
    pub async fn step(&mut self) -> Result<ResourceControllerStepResult> {
        // Get the desired config from the desired stack if it exists, otherwise use the current config from stack state
        // This handles the deletion case where the resource is removed from the desired stack
        let desired_config = if let Some(entry) =
            self.desired_stack.resources.get(&self.resource_id)
        {
            // Resource is still in desired stack (create/update case)
            entry.config.clone()
        } else {
            // Resource is not in desired stack (deletion case) - use current config from stack state
            self.stack_state
                .resources
                .get(&self.resource_id)
                .ok_or_else(|| {
                    AlienError::new(ErrorData::ResourceNotFound {
                        resource_id: self.resource_id.clone(),
                        available_resources: self.stack_state.resources.keys().cloned().collect(),
                    })
                })?
                .config
                .clone()
        };

        let context = ResourceControllerContext {
            desired_config: &desired_config,
            platform: self.platform,
            client_config: self.client_config.clone(),
            state: &self.stack_state,
            resource_prefix: &self.resource_prefix,
            registry: &self.registry,
            desired_stack: &self.desired_stack,
            service_provider: &self.service_provider,
            deployment_config: &DeploymentConfig::builder()
                .stack_settings(self.stack_settings.clone())
                .maybe_release_statements(self.release_statements.clone())
                .maybe_signed_config(self.signed_config.clone())
                .input_values(self.input_values.clone())
                .setup_run(self.setup_run)
                .maybe_setup_run_id(self.setup_run_id.clone())
                .deployment_id(TEST_DEPLOYMENT_ID.to_string())
                .maybe_management_config(self.management_config.clone())
                .maybe_management_external_id(self.management_external_id.clone())
                .maybe_gcp_federation_scope(self.gcp_federation_scope.clone())
                .maybe_compute_backend(self.compute_backend.clone())
                .environment_variables(self.environment_variables.clone())
                .maybe_monitoring(self.monitoring.clone())
                .external_bindings(self.external_bindings.clone())
                .allow_frozen_changes(false)
                .maybe_domain_metadata(self.domain_metadata.clone())
                .maybe_public_endpoints(self.public_endpoints.clone())
                .maybe_runtime_identity_audience(self.runtime_identity_audience.clone())
                .volume_restores(self.volume_restores.clone())
                .deletion_policy(self.deletion_policy)
                .manager_url("https://test-manager.alien.dev".to_string())
                .maybe_deployment_token(self.deployment_token.clone())
                .build()
                .with_registry_hosts(&self.manager_url, &self.native_image_host),
            initial_setup_authority: self.initial_setup_authority,
            heartbeat_collector: HeartbeatCollector::default(),
        };

        let step_result = self.controller.step(&context).await?;
        self.last_heartbeats = context.heartbeat_collector.drain();

        // Update the stack state with the new controller state
        if let Some(resource_state) = self.stack_state.resources.get_mut(&self.resource_id) {
            resource_state.status = self.controller.get_status();
            resource_state.outputs = self.controller.get_outputs();
            resource_state.internal_state = Some(
                crate::core::serialize_controller(&*self.controller)
                    .expect("controller serialization"),
            );
        }

        Ok(step_result)
    }

    /// Every delay the controller suggested between steps, in order. Tests assert on these
    /// to pin polling behavior; with the default [`DelayMode::Record`] they are not slept.
    pub fn suggested_delays(&self) -> &[Duration] {
        &self.suggested_delays
    }

    /// Returns the delays recorded since the last call and clears them, so a test can check
    /// one phase (create, update, delete) at a time.
    pub fn take_suggested_delays(&mut self) -> Vec<Duration> {
        std::mem::take(&mut self.suggested_delays)
    }

    /// Records the controller's suggested delay, rejects an implausible one, and waits
    /// before the next step according to the executor's [`DelayMode`].
    async fn wait_for_next_step(&mut self, suggested: Option<Duration>) -> Result<()> {
        if let Some(delay) = suggested {
            debug!("Controller suggested delay of {:?}", delay);
            if delay > MAX_SUGGESTED_DELAY {
                return Err(AlienError::new(ErrorData::InfrastructureError {
                    message: format!(
                        "Controller suggested waiting {delay:?} before its next step; \
                         more than {MAX_SUGGESTED_DELAY:?} would stall a real deployment"
                    ),
                    operation: Some("wait_for_next_step".to_string()),
                    resource_id: Some(self.resource_id.clone()),
                }));
            }
            self.suggested_delays.push(delay);
        }

        match self.delay_mode {
            DelayMode::Record => {
                #[cfg(not(target_arch = "wasm32"))]
                tokio::task::yield_now().await;
            }
            DelayMode::Real => {
                // Without a suggestion, a short pause keeps a live loop from spinning.
                #[cfg(not(target_arch = "wasm32"))]
                tokio::time::sleep(suggested.unwrap_or(Duration::from_millis(50))).await;
            }
        }
        Ok(())
    }

    /// Runs the controller until it reaches a "synced" state.
    ///
    /// For create/update operations, this means reaching `Running` status.
    /// For delete operations, this means reaching `Deleted` status.
    /// Also stops on failure states (`ProvisionFailed`, `UpdateFailed`, `DeleteFailed`, `RefreshFailed`).
    pub async fn run_until_terminal(&mut self) -> Result<()> {
        let max_steps = 100;
        let mut step_count = 0;

        while !self.is_synced() {
            if step_count >= max_steps {
                return Err(AlienError::new(ErrorData::ExecutionMaxStepsReached {
                    max_steps: max_steps as u64,
                    pending_resources: vec![self.resource_id.clone()],
                }));
            }

            debug!(
                "Step {}: Current status = {:?}",
                step_count,
                self.controller.get_status()
            );
            let step_result = self.step().await?;

            // Don't wait for suggested delays once we're synced - heartbeats suggest delays
            // but we want to stop as soon as we reach the desired state
            if !self.is_synced() {
                self.wait_for_next_step(step_result.suggested_delay).await?;
            }

            step_count += 1;
        }

        info!(
            "Controller reached synced state {:?} after {} steps",
            self.controller.get_status(),
            step_count
        );
        Ok(())
    }

    /// Runs the controller until it reaches the expected status.
    pub async fn run_until_status(&mut self, expected: ResourceStatus) -> Result<()> {
        let max_steps = 100;
        let mut step_count = 0;

        while self.controller.get_status() != expected {
            if self.is_synced() {
                return Err(AlienError::new(ErrorData::InfrastructureError {
                    message: format!(
                        "Controller reached terminal status {:?} before expected status {:?}",
                        self.controller.get_status(),
                        expected
                    ),
                    operation: Some("run_until_status".to_string()),
                    resource_id: Some(self.resource_id.clone()),
                }));
            }

            if step_count >= max_steps {
                return Err(AlienError::new(ErrorData::ExecutionMaxStepsReached {
                    max_steps: max_steps as u64,
                    pending_resources: vec![self.resource_id.clone()],
                }));
            }

            let step_result = self.step().await?;
            if self.controller.get_status() != expected {
                self.wait_for_next_step(step_result.suggested_delay).await?;
            }

            step_count += 1;
        }

        Ok(())
    }

    /// Checks if the controller has reached its desired state.
    ///
    /// Returns true when:
    /// - Status is `Running` (create/update succeeded)
    /// - Status is `Deleted` (delete succeeded)
    /// - Status is a failure state (`ProvisionFailed`, `UpdateFailed`, `DeleteFailed`, `RefreshFailed`)
    fn is_synced(&self) -> bool {
        matches!(
            self.controller.get_status(),
            ResourceStatus::Running
                | ResourceStatus::Deleted
                | ResourceStatus::ProvisionFailed
                | ResourceStatus::UpdateFailed
                | ResourceStatus::DeleteFailed
                | ResourceStatus::RefreshFailed
        )
    }

    /// Updates the resource configuration and transitions the controller to update state.
    pub fn update<R: ResourceDefinition>(&mut self, new_resource: R) -> Result<()> {
        let new_resource = Resource::new(new_resource);

        // Verify the resource ID matches
        if new_resource.id() != self.resource_id {
            return Err(AlienError::new(ErrorData::ResourceConfigInvalid {
                message: format!(
                    "Resource ID mismatch: expected '{}', got '{}'",
                    self.resource_id,
                    new_resource.id()
                ),
                resource_id: Some(self.resource_id.clone()),
            }));
        }

        // Update the desired stack
        if let Some(entry) = self.desired_stack.resources.get_mut(&self.resource_id) {
            entry.config = new_resource.clone();
        }

        // Update the current state in stack_state to trigger update
        if let Some(resource_state) = self.stack_state.resources.get_mut(&self.resource_id) {
            // Store previous config
            resource_state.previous_config = Some(resource_state.config.clone());
            // Update to new config
            resource_state.config = new_resource;
        }

        // Transition the controller to update state
        self.controller
            .transition_to_update()
            .context(ErrorData::InfrastructureError {
                message: "Failed to transition controller to update state".to_string(),
                operation: Some("update_transition".to_string()),
                resource_id: Some(self.resource_id.clone()),
            })?;

        Ok(())
    }

    /// Deletes the resource by removing it from the desired stack and transitioning to delete state.
    pub fn delete(&mut self) -> Result<()> {
        // Remove from desired stack (making it effectively empty for this resource)
        self.desired_stack.resources.swap_remove(&self.resource_id);

        // Transition the controller to delete state
        self.controller
            .transition_to_delete_start()
            .context(ErrorData::InfrastructureError {
                message: "Failed to transition controller to delete state".to_string(),
                operation: Some("delete_transition".to_string()),
                resource_id: Some(self.resource_id.clone()),
            })?;

        Ok(())
    }

    /// Removes a resource from the desired stack without transitioning any controller, as when
    /// the deployment declaring it is deleted while this resource still runs.
    pub fn remove_desired_resource(&mut self, resource_id: &str) {
        self.desired_stack.resources.swap_remove(resource_id);
    }

    /// Transitions a resource from teardown-required into its teardown flow.
    pub fn teardown(&mut self) -> Result<()> {
        self.controller
            .transition_to_teardown_start()
            .context(ErrorData::InfrastructureError {
                message: "Failed to transition controller to teardown state".to_string(),
                operation: Some("teardown_transition".to_string()),
                resource_id: Some(self.resource_id.clone()),
            })?;

        Ok(())
    }

    /// Gets the current status of the controller.
    fn context_deployment_config(&self) -> DeploymentConfig {
        DeploymentConfig::builder()
            .stack_settings(self.stack_settings.clone())
            .maybe_release_statements(self.release_statements.clone())
            .maybe_signed_config(self.signed_config.clone())
            .input_values(self.input_values.clone())
            .setup_run(self.setup_run)
            .maybe_setup_run_id(self.setup_run_id.clone())
            .deployment_id(TEST_DEPLOYMENT_ID.to_string())
            .maybe_management_config(self.management_config.clone())
            .maybe_management_external_id(self.management_external_id.clone())
            .maybe_gcp_federation_scope(self.gcp_federation_scope.clone())
            .maybe_compute_backend(self.compute_backend.clone())
            .environment_variables(self.environment_variables.clone())
            .maybe_monitoring(self.monitoring.clone())
            .external_bindings(self.external_bindings.clone())
            .allow_frozen_changes(false)
            .maybe_domain_metadata(self.domain_metadata.clone())
            .maybe_public_endpoints(self.public_endpoints.clone())
            .maybe_runtime_identity_audience(self.runtime_identity_audience.clone())
            .volume_restores(self.volume_restores.clone())
            .deletion_policy(self.deletion_policy)
            .manager_url("https://test-manager.alien.dev".to_string())
            .maybe_deployment_token(self.deployment_token.clone())
            .build()
            .with_registry_hosts(&self.manager_url, &self.native_image_host)
    }

    /// Runs the controller's [`ResourceController::sync_membership`] with the context the
    /// next step would see. It cannot change the controller.
    pub async fn sync_membership(&self) -> Result<()> {
        let desired_config = self
            .desired_stack
            .resources
            .get(&self.resource_id)
            .map(|entry| entry.config.clone())
            .expect("the resource is in the desired stack");
        let deployment_config = self.context_deployment_config();
        let context = ResourceControllerContext {
            desired_config: &desired_config,
            platform: self.platform,
            client_config: self.client_config.clone(),
            state: &self.stack_state,
            resource_prefix: &self.resource_prefix,
            registry: &self.registry,
            desired_stack: &self.desired_stack,
            service_provider: &self.service_provider,
            deployment_config: &deployment_config,
            initial_setup_authority: self.initial_setup_authority,
            heartbeat_collector: HeartbeatCollector::default(),
        };
        self.controller.sync_membership(&context).await
    }

    /// Runs `f` with the controller context the next step would see, for
    /// checks that are not steps (for example `needs_update`).
    pub fn with_context<T>(&self, f: impl FnOnce(&ResourceControllerContext<'_>) -> T) -> T {
        let desired_config = self
            .desired_stack
            .resources
            .get(&self.resource_id)
            .map(|entry| entry.config.clone())
            .expect("the resource is in the desired stack");
        let deployment_config = self.context_deployment_config();
        let context = ResourceControllerContext {
            desired_config: &desired_config,
            platform: self.platform,
            client_config: self.client_config.clone(),
            state: &self.stack_state,
            resource_prefix: &self.resource_prefix,
            registry: &self.registry,
            desired_stack: &self.desired_stack,
            service_provider: &self.service_provider,
            deployment_config: &deployment_config,
            initial_setup_authority: self.initial_setup_authority,
            heartbeat_collector: HeartbeatCollector::default(),
        };
        f(&context)
    }

    /// Whether the controller asks for an update with an unchanged config.
    pub fn needs_update(&self) -> Result<bool> {
        self.with_context(|ctx| self.controller.needs_update(ctx))
    }

    /// Sets the ExternalId the next steps' deployment config carries.
    pub fn set_management_external_id(&mut self, id: Option<alien_core::ManagementExternalId>) {
        self.management_external_id = id;
    }

    /// The deletion policy the next steps run under, as deletion sets it from runtime metadata.
    pub fn set_deletion_policy(&mut self, policy: alien_core::DeletionPolicy) {
        self.deletion_policy = policy;
    }

    /// Replaces the volume restore requests the next steps see in the deployment config.
    pub fn set_volume_restores(&mut self, requests: Vec<alien_core::VolumeRestoreRequest>) {
        self.volume_restores = requests;
    }

    pub fn status(&self) -> ResourceStatus {
        self.controller.get_status()
    }

    /// Gets the current outputs of the controller.
    pub fn outputs(&self) -> Option<ResourceOutputs> {
        self.controller.get_outputs()
    }

    /// Returns heartbeats emitted by the most recent step.
    pub fn last_heartbeats(&self) -> &[ResourceHeartbeat] {
        &self.last_heartbeats
    }

    /// Gets a reference to the current stack state.
    pub fn stack_state(&self) -> &StackState {
        &self.stack_state
    }

    /// Records another resource in the saved stack state only, as one a deletion is still
    /// working through after the desired stack dropped it.
    pub fn insert_saved_resource(&mut self, resource_id: &str, state: StackResourceState) {
        self.stack_state
            .resources
            .insert(resource_id.to_string(), state);
    }

    /// Removes another resource from the saved stack state, as before it was first created.
    pub fn remove_saved_resource(&mut self, resource_id: &str) {
        self.stack_state.resources.remove(resource_id);
    }

    /// The desired stack's configuration of another resource, to change after the stack
    /// mutations ran, as a later release would.
    /// Adds a permission profile to the desired stack, as a stack edited between two setup runs.
    pub fn add_permission_profile(
        &mut self,
        name: impl Into<String>,
        profile: alien_core::permissions::PermissionProfile,
    ) {
        self.desired_stack
            .permissions
            .profiles
            .insert(name.into(), profile);
    }

    pub fn desired_resource_config_mut(&mut self, resource_id: &str) -> Option<&mut Resource> {
        self.desired_stack
            .resources
            .get_mut(resource_id)
            .map(|entry| &mut entry.config)
    }

    /// Gets a reference to the controller internal state.
    /// Attempts to downcast the controller to a specific type for typed access.
    /// Returns None if the controller is not of the expected type.
    pub fn internal_state<T: ResourceController + 'static>(&self) -> Option<&T> {
        self.controller.as_any().downcast_ref::<T>()
    }
}

/// Builder for SingleControllerExecutor
pub struct SingleControllerExecutorBuilder {
    resource: Option<Resource>,
    previous_resource: Option<Resource>,
    controller: Option<Box<dyn ResourceController>>,
    platform: Option<Platform>,
    stack_settings: StackSettings,
    release_statements: Option<alien_core::ReleaseStatements>,
    signed_config: Option<alien_core::SignedStatement>,
    input_values: std::collections::HashMap<String, serde_json::Value>,
    setup_run: bool,
    management_config: Option<ManagementConfig>,
    management_external_id: Option<alien_core::ManagementExternalId>,
    gcp_federation_scope: Option<alien_core::GcpFederationScope>,
    compute_backend: Option<ComputeBackend>,
    environment_variables: EnvironmentVariablesSnapshot,
    external_bindings: ExternalBindings,
    monitoring: Option<alien_core::OtlpConfig>,
    domain_metadata: Option<DomainMetadata>,
    // Volume restore requests carried in the deployment config
    volume_restores: Vec<alien_core::VolumeRestoreRequest>,
    deletion_policy: alien_core::DeletionPolicy,
    public_endpoints: Option<alien_core::PublicEndpointUrls>,
    runtime_identity_audience: Option<String>,
    deployment_token: Option<String>,
    dependencies: Vec<(ResourceRef, Resource, Box<dyn ResourceController>)>,
    dependency_lifecycles: HashMap<String, ResourceLifecycle>,
    stack_resources: Vec<(Resource, ResourceLifecycle)>,
    stack_resource_outputs: HashMap<String, ResourceOutputs>,
    stack_resource_states: std::collections::HashMap<String, serde_json::Value>,
    stack_inputs: Vec<alien_core::StackInputDefinition>,
    resource_gates: HashMap<String, String>,
    management_permissions: alien_core::permissions::ManagementPermissions,
    service_provider: Option<Arc<dyn PlatformServiceProvider>>,
    client_config: Option<ClientConfig>,
    resource_lifecycle: ResourceLifecycle,
    initial_setup_authority: alien_core::InitialSetupAuthority,
    resource_prefix: String,
    permission_profiles: Vec<(String, alien_core::permissions::PermissionProfile)>,
    remote_access: bool,
    extensions: Vec<alien_core::ExtensionManifest>,
    delay_mode: DelayMode,
    manager_url: Option<String>,
    native_image_host: Option<String>,
}

impl SingleControllerExecutorBuilder {
    fn new() -> Self {
        Self {
            resource: None,
            previous_resource: None,
            controller: None,
            platform: None,
            stack_settings: StackSettings::default(),
            release_statements: None,
            signed_config: None,
            input_values: Default::default(),
            setup_run: true,
            management_config: None,
            management_external_id: None,
            gcp_federation_scope: None,
            compute_backend: None,
            environment_variables: EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            },
            external_bindings: ExternalBindings::default(),
            monitoring: None,
            domain_metadata: None,
            volume_restores: Vec::new(),
            deletion_policy: alien_core::DeletionPolicy::Retain,
            public_endpoints: None,
            runtime_identity_audience: None,
            deployment_token: Some("test-deployment-token".to_string()),
            dependencies: Vec::new(),
            dependency_lifecycles: HashMap::new(),
            stack_resources: Vec::new(),
            stack_resource_outputs: HashMap::new(),
            stack_resource_states: std::collections::HashMap::new(),
            stack_inputs: Vec::new(),
            resource_gates: HashMap::new(),
            management_permissions: alien_core::permissions::ManagementPermissions::Auto,
            service_provider: None,
            client_config: None,
            resource_lifecycle: ResourceLifecycle::Live,
            initial_setup_authority: alien_core::InitialSetupAuthority::DirectSetup,
            resource_prefix: "test".to_string(),
            permission_profiles: Vec::new(),
            remote_access: false,
            extensions: Vec::new(),
            delay_mode: DelayMode::default(),
            manager_url: None,
            native_image_host: None,
        }
    }

    /// Point the deployment config at another manager than the default.
    pub fn manager_url(mut self, url: impl Into<String>) -> Self {
        self.manager_url = Some(url.into());
        self
    }

    /// The native registry host the deployment config names (default none).
    pub fn native_image_host(mut self, host: impl Into<String>) -> Self {
        self.native_image_host = Some(host.into());
        self
    }

    /// Sleeps for each delay the controller suggests. Use it for tests that drive real
    /// cloud APIs; mocked tests keep the default, which records delays without sleeping.
    pub fn real_delays(mut self) -> Self {
        self.delay_mode = DelayMode::Real;
        self
    }

    /// Sets the deployment's resource prefix. Defaults to `test`.
    pub fn resource_prefix(mut self, resource_prefix: impl Into<String>) -> Self {
        self.resource_prefix = resource_prefix.into();
        self
    }

    /// Sets the authority the controller runs under. Direct setup's by default; an update or
    /// the runtime loop runs as `ImportedHandoff`.
    pub fn initial_setup_authority(mut self, authority: alien_core::InitialSetupAuthority) -> Self {
        self.initial_setup_authority = authority;
        self
    }

    /// Sets the main resource's lifecycle in stack and state. Live by default; a controller
    /// that branches on ownership needs the Frozen shape to be constructible too.
    pub fn resource_lifecycle(mut self, lifecycle: ResourceLifecycle) -> Self {
        self.resource_lifecycle = lifecycle;
        self
    }

    /// Declares the resource under test with remote access, as `add_with_remote_access` does.
    pub fn remote_access(mut self, remote_access: bool) -> Self {
        self.remote_access = remote_access;
        self
    }

    /// Adds a permission profile to the stack, next to the default one every test stack has.
    pub fn permission_profile(
        mut self,
        name: impl Into<String>,
        profile: alien_core::permissions::PermissionProfile,
    ) -> Self {
        self.permission_profiles.push((name.into(), profile));
        self
    }

    /// Adds an extension to the stack.
    pub fn extension(mut self, manifest: alien_core::ExtensionManifest) -> Self {
        self.extensions.push(manifest);
        self
    }

    /// Sets the stack settings.
    /// Whether this invocation has the installer's credentials.
    pub fn setup_run(mut self, setup_run: bool) -> Self {
        self.setup_run = setup_run;
        self
    }

    pub fn stack_settings(mut self, settings: StackSettings) -> Self {
        self.stack_settings = settings;
        self
    }

    /// Sets the signed release, signer lists and signed config the runner hands a protected
    /// install's controllers.
    pub fn signed_release(
        mut self,
        statements: alien_core::ReleaseStatements,
        config: Option<alien_core::SignedStatement>,
    ) -> Self {
        self.release_statements = Some(statements);
        self.signed_config = config;
        self
    }

    /// Sets the values the deployer gave the stack's inputs.
    pub fn input_values(
        mut self,
        values: std::collections::HashMap<String, serde_json::Value>,
    ) -> Self {
        self.input_values = values;
        self
    }

    /// Sets the management configuration.
    pub fn gcp_federation_scope(mut self, scope: alien_core::GcpFederationScope) -> Self {
        self.gcp_federation_scope = Some(scope);
        self
    }

    pub fn management_config(mut self, config: ManagementConfig) -> Self {
        self.management_config = Some(config);
        self
    }

    /// Sets the ExternalId a setup run writes into managing-role trusts.
    pub fn management_external_id(mut self, id: alien_core::ManagementExternalId) -> Self {
        self.management_external_id = Some(id);
        self
    }

    /// Sets the compute backend configuration.
    pub fn compute_backend(mut self, backend: ComputeBackend) -> Self {
        self.compute_backend = Some(backend);
        self
    }

    /// Sets the environment variables snapshot.
    pub fn environment_variables(mut self, variables: EnvironmentVariablesSnapshot) -> Self {
        self.environment_variables = variables;
        self
    }

    /// Sets external bindings exposed to the controller under test.
    pub fn external_bindings(mut self, bindings: ExternalBindings) -> Self {
        self.external_bindings = bindings;
        self
    }

    /// Sets the deployment monitoring configuration.
    pub fn monitoring(mut self, monitoring: alien_core::OtlpConfig) -> Self {
        self.monitoring = Some(monitoring);
        self
    }

    /// Sets the domain metadata for public resources (certificates, DNS).
    pub fn domain_metadata(mut self, metadata: DomainMetadata) -> Self {
        self.domain_metadata = Some(metadata);
        self
    }

    /// Sets the volume restore requests in the deployment config.
    pub fn volume_restores(mut self, requests: Vec<alien_core::VolumeRestoreRequest>) -> Self {
        self.volume_restores = requests;
        self
    }

    /// Sets public endpoint URL overrides for testing.
    /// Overrides the FQDN-derived URL from domain_metadata, useful for pointing
    /// readiness probes at mock HTTP servers during tests.
    pub fn public_endpoints(mut self, urls: alien_core::PublicEndpointUrls) -> Self {
        self.public_endpoints = Some(urls);
        self
    }

    /// Enables bounded runtime identity in the actual controller context.
    pub fn runtime_identity_audience(mut self, audience: String) -> Self {
        self.runtime_identity_audience = Some(audience);
        self
    }

    /// Builds the deployment config with no deployment token, as a verified-setup install has.
    pub fn without_deployment_token(mut self) -> Self {
        self.deployment_token = None;
        self
    }

    /// Sets the resource to test.
    pub fn resource<R: ResourceDefinition>(mut self, resource: R) -> Self {
        self.resource = Some(Resource::new(resource));
        self
    }

    /// Sets the controller to test.
    /// Restores the previous config when resuming a persisted update handler.
    pub fn previous_resource<R: ResourceDefinition>(mut self, resource: R) -> Self {
        self.previous_resource = Some(Resource::new(resource));
        self
    }

    pub fn controller(mut self, controller: impl ResourceController + 'static) -> Self {
        self.controller = Some(Box::new(controller));
        self
    }

    /// Sets the platform.
    pub fn platform(mut self, platform: Platform) -> Self {
        self.platform = Some(platform);
        self
    }

    /// Adds a dependency resource with its controller.
    pub fn with_dependency<R: ResourceDefinition>(
        mut self,
        resource: R,
        controller: impl ResourceController + 'static,
    ) -> Self {
        let resource = Resource::new(resource);
        let resource_ref = ResourceRef::new(resource.resource_type(), resource.id());
        self.dependencies
            .push((resource_ref, resource, Box::new(controller)));
        self
    }

    /// Sets a dependency's setup/runtime ownership in both desired and saved state.
    pub fn dependency_lifecycle(mut self, resource_id: &str, lifecycle: ResourceLifecycle) -> Self {
        self.dependency_lifecycles
            .insert(resource_id.to_owned(), lifecycle);
        self
    }

    /// Adds a resource the stack declares that the main resource does not depend on, not yet
    /// created. For a controller whose behaviour depends on what else is in the stack.
    pub fn with_stack_resource<R: ResourceDefinition>(
        mut self,
        resource: R,
        lifecycle: ResourceLifecycle,
    ) -> Self {
        self.stack_resources
            .push((Resource::new(resource), lifecycle));
        self
    }

    /// Records `outputs` for a stack resource added with [`Self::with_stack_resource`], as if
    /// its controller had already published them.
    pub fn stack_resource_outputs(mut self, resource_id: &str, outputs: ResourceOutputs) -> Self {
        self.stack_resource_outputs
            .insert(resource_id.to_owned(), outputs);
        self
    }

    /// Gives another resource of the test stack a recorded controller state (its serialized
    /// `internal_state`), as when that resource has already run.
    pub fn with_stack_resource_state(
        mut self,
        id: &str,
        internal_state: serde_json::Value,
    ) -> Self {
        self.stack_resource_states
            .insert(id.to_string(), internal_state);
        self
    }

    /// Adds a gated resource and its deployer input to the test stack.
    pub fn with_gated_stack_resource<R: ResourceDefinition>(
        mut self,
        resource: R,
        lifecycle: ResourceLifecycle,
        input: alien_core::StackInputDefinition,
    ) -> Self {
        let resource = Resource::new(resource);
        self.resource_gates
            .insert(resource.id().to_string(), input.id.clone());
        self.stack_inputs.push(input);
        self.stack_resources.push((resource, lifecycle));
        self
    }

    /// Sets management permissions before the normal preflight mutations run.
    pub fn management_permissions(
        mut self,
        permissions: alien_core::permissions::ManagementPermissions,
    ) -> Self {
        self.management_permissions = permissions;
        self
    }

    /// Supplies the client config instead of the platform's mock.
    ///
    /// Needed for Kubernetes, whose controllers have no mockable surface, and for any test that
    /// wants to drive a controller against real infrastructure.
    pub fn client_config(mut self, config: ClientConfig) -> Self {
        self.client_config = Some(config);
        self
    }

    /// Sets a custom cloud client provider.
    pub fn service_provider(mut self, provider: Arc<dyn PlatformServiceProvider>) -> Self {
        self.service_provider = Some(provider);
        self
    }

    /// Adds all standard test dependencies with ready mock controllers.
    /// This includes: test-storage-1, test-storage-2, test-function-1, test-function-2, test-role-1, test-role-2
    /// Plus Azure infrastructure: azure-resource-group, azure-container-apps-environment, azure-storage-account
    /// Uses the appropriate platform-specific controllers based on the platform setting.
    pub fn with_test_dependencies(mut self) -> Self {
        let platform = self.platform.unwrap_or(Platform::Aws);

        match platform {
            Platform::Aws => {
                self = self
                    .with_dependency(
                        test_storage_1(),
                        AwsStorageController::mock_ready("test-storage-1"),
                    )
                    .with_dependency(
                        test_storage_2(),
                        AwsStorageController::mock_ready("test-storage-2"),
                    )
                    .with_dependency(
                        test_function_1(),
                        AwsWorkerController::mock_ready("test-function-1"),
                    )
                    .with_dependency(
                        test_function_2(),
                        AwsWorkerController::mock_ready("test-function-2"),
                    );
            }
            Platform::Gcp => {
                self = self
                    .with_dependency(
                        test_storage_1(),
                        GcpStorageController::mock_ready("test-storage-1"),
                    )
                    .with_dependency(
                        test_storage_2(),
                        GcpStorageController::mock_ready("test-storage-2"),
                    )
                    .with_dependency(
                        test_function_1(),
                        GcpWorkerController::mock_ready("test-function-1"),
                    )
                    .with_dependency(
                        test_function_2(),
                        GcpWorkerController::mock_ready("test-function-2"),
                    );
            }
            Platform::Azure => {
                self = self
                    .with_dependency(
                        test_storage_1(),
                        AzureStorageController::mock_ready("test-storage-1"),
                    )
                    .with_dependency(
                        test_storage_2(),
                        AzureStorageController::mock_ready("test-storage-2"),
                    )
                    .with_dependency(
                        test_function_1(),
                        AzureWorkerController::mock_ready("test-function-1"),
                    )
                    .with_dependency(
                        test_function_2(),
                        AzureWorkerController::mock_ready("test-function-2"),
                    )
                    // Azure infrastructure dependencies
                    .with_dependency(
                        test_azure_resource_group(),
                        AzureResourceGroupController::mock_ready("default-resource-group"),
                    )
                    .with_dependency(
                        test_azure_container_apps_environment(),
                        AzureContainerAppsEnvironmentController::mock_ready(
                            "default-container-env",
                        ),
                    )
                    .with_dependency(
                        test_azure_storage_account(),
                        AzureStorageAccountController::mock_ready("default-storage-account"),
                    )
                    .with_dependency(
                        test_azure_service_bus_namespace(),
                        AzureServiceBusNamespaceController::mock_ready(
                            "default-service-bus-namespace",
                        ),
                    );
            }
            _ => {
                // Fallback to AWS for unsupported platforms
                self = self
                    .with_dependency(
                        test_storage_1(),
                        AwsStorageController::mock_ready("test-storage-1"),
                    )
                    .with_dependency(
                        test_storage_2(),
                        AwsStorageController::mock_ready("test-storage-2"),
                    )
                    .with_dependency(
                        test_function_1(),
                        AwsWorkerController::mock_ready("test-function-1"),
                    )
                    .with_dependency(
                        test_function_2(),
                        AwsWorkerController::mock_ready("test-function-2"),
                    );
            }
        }

        self
    }

    /// Builds the SingleControllerExecutor.
    pub async fn build(self) -> Result<SingleControllerExecutor> {
        let resource = self.resource.ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Resource not set".to_string(),
                resource_id: None,
            })
        })?;

        let controller = self.controller.ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Controller not set".to_string(),
                resource_id: Some(resource.id().to_string()),
            })
        })?;

        let platform = self.platform.ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Platform not set".to_string(),
                resource_id: Some(resource.id().to_string()),
            })
        })?;

        // An explicitly supplied config wins, which is what lets a test drive a controller
        // against a real cluster instead of a mock.
        let client_config = match self.client_config {
            Some(config) => config,
            None => match platform {
                Platform::Aws => ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
                Platform::Gcp => ClientConfig::Gcp(Box::new(GcpClientConfig::mock())),
                Platform::Azure => ClientConfig::Azure(Box::new(AzureClientConfig::mock())),
                Platform::Test => ClientConfig::Test,
                // Local controllers (e.g. Local Postgres) carry no cloud client; the no-cloud test
                // config is enough to exercise their platform-agnostic handlers.
                Platform::Local => ClientConfig::Test,
                // Kubernetes has no mock config: every one of its controllers talks to an apiserver,
                // so a test must supply a real one via `client_config`.
                Platform::Kubernetes => {
                    return Err(AlienError::new(
                        crate::error::ErrorData::CloudPlatformError {
                            message: "Platform::Kubernetes needs an explicit client_config — its \
                              controllers have no mockable surface"
                                .to_string(),
                            resource_id: None,
                        },
                    ));
                }
                _ => panic!("Unsupported platform for testing: {:?}", platform),
            },
        };

        // Build stack and state directly
        let mut stack_resources = IndexMap::new();
        let mut stack_state = StackState::new(platform);
        let resource_id = resource.id().to_string();

        // Add dependencies first
        for (_dep_ref, dep_resource, dep_controller) in &self.dependencies {
            let dep_id = dep_resource.id().to_string();
            let lifecycle = self
                .dependency_lifecycles
                .get(&dep_id)
                .copied()
                .unwrap_or(ResourceLifecycle::Live);
            let dep_status = dep_controller.get_status();
            let dep_outputs = dep_controller.get_outputs();

            // Add to Stack resources map
            stack_resources.insert(
                dep_id.clone(),
                ResourceEntry {
                    config: dep_resource.clone(),
                    lifecycle,
                    dependencies: vec![],
                    display_name: None,
                    description: None,
                    remote_access: false,
                    enabled_when: None,
                },
            );

            // Serialize controller state
            let internal_state = if dep_status == ResourceStatus::Pending {
                None
            } else {
                Some(
                    crate::core::serialize_controller(&**dep_controller)
                        .expect("controller serialization"),
                )
            };

            // Add to StackState
            let stack_resource_state = StackResourceState::builder()
                .resource_type(dep_resource.resource_type().to_string())
                .status(dep_status)
                .config(dep_resource.clone())
                .maybe_internal_state(internal_state)
                .maybe_outputs(dep_outputs)
                .lifecycle(lifecycle)
                .dependencies(vec![])
                .build();

            stack_state.resources.insert(dep_id, stack_resource_state);
        }

        for (other, lifecycle) in &self.stack_resources {
            stack_resources.insert(
                other.id().to_string(),
                ResourceEntry {
                    config: other.clone(),
                    lifecycle: *lifecycle,
                    dependencies: vec![],
                    display_name: None,
                    description: None,
                    remote_access: false,
                    enabled_when: self.resource_gates.get(other.id()).cloned(),
                },
            );
            let mut other_state = StackResourceState::new_pending(
                other.resource_type().to_string(),
                other.clone(),
                Some(*lifecycle),
                vec![],
            );
            other_state.outputs = self.stack_resource_outputs.get(other.id()).cloned();
            if let Some(saved) = self.stack_resource_states.get(other.id()) {
                other_state.internal_state = Some(saved.clone());
            }
            stack_state
                .resources
                .insert(other.id().to_string(), other_state);
        }

        // Add the main resource
        let status = controller.get_status();
        let outputs = controller.get_outputs();

        // Add to Stack resources map
        stack_resources.insert(
            resource_id.clone(),
            ResourceEntry {
                config: resource.clone(),
                lifecycle: self.resource_lifecycle,
                dependencies: self
                    .dependencies
                    .iter()
                    .map(|(ref_obj, _, _)| ref_obj.clone())
                    .collect(),
                display_name: None,
                description: None,
                remote_access: self.remote_access,
                enabled_when: None,
            },
        );

        // Serialize controller state
        let internal_state = if status == ResourceStatus::Pending {
            None
        } else {
            Some(crate::core::serialize_controller(&*controller).expect("controller serialization"))
        };

        // Add to StackState
        let stack_resource_state = StackResourceState::builder()
            .resource_type(resource.resource_type().to_string())
            .status(status)
            .config(resource.clone())
            .maybe_previous_config(self.previous_resource)
            .maybe_internal_state(internal_state)
            .maybe_outputs(outputs)
            .lifecycle(self.resource_lifecycle)
            .dependencies(
                self.dependencies
                    .iter()
                    .map(|(ref_obj, _, _)| ref_obj.clone())
                    .collect(),
            )
            .build();

        stack_state
            .resources
            .insert(resource_id.clone(), stack_resource_state);

        // Create a default permission profile for test functions
        let mut default_profile = alien_core::permissions::PermissionProfile::new();
        default_profile.0.insert(
            "*".to_string(),
            vec![alien_core::permissions::PermissionSetReference::from_name(
                "worker/execute",
            )],
        );

        let mut permissions = IndexMap::new();
        permissions.insert("default-profile".to_string(), default_profile);
        permissions.extend(self.permission_profiles.clone());

        let mut stack = Stack {
            id: "test-stack".to_string(),
            resources: stack_resources,
            permissions: alien_core::permissions::PermissionsConfig {
                profiles: permissions,
                management: self.management_permissions.clone(),
            },
            supported_platforms: None,
            inputs: self.stack_inputs.clone(),
            dynamic_container_repositories: vec![],
            dynamic_container_image_resources: vec![],
            extensions: self.extensions.clone(),
            operations: None,
            built_architectures: Default::default(),
        };

        // Set resource prefix in stack state
        stack_state.resource_prefix = self.resource_prefix.clone();

        // Apply mutations only (skip compile-time checks) to process the stack
        let preflight_runner = PreflightRunner::new();
        let management_config = self.management_config.clone().or_else(|| match platform {
            Platform::Aws => Some(ManagementConfig::Aws(AwsManagementConfig {
                managing_role_arn: "arn:aws:iam::111122223333:role/alien-test-manager".to_string(),
            })),
            _ => None,
        });

        // Each executor stands for one setup run.
        let setup_run_id = self.setup_run.then(|| uuid::Uuid::new_v4().to_string());
        let mut config = DeploymentConfig::builder()
            .stack_settings(self.stack_settings.clone())
            .setup_run(self.setup_run)
            .maybe_setup_run_id(setup_run_id.clone())
            .deployment_id(TEST_DEPLOYMENT_ID.to_string())
            .maybe_management_config(management_config.clone())
            .maybe_management_external_id(self.management_external_id.clone())
            .maybe_gcp_federation_scope(self.gcp_federation_scope.clone())
            .maybe_compute_backend(self.compute_backend.clone())
            .environment_variables(self.environment_variables.clone())
            .external_bindings(self.external_bindings.clone())
            .allow_frozen_changes(false)
            .build();
        config.domain_metadata = self.domain_metadata.clone();

        let processed_stack = preflight_runner
            .apply_mutations(stack, &stack_state, &config)
            .await
            .context(ErrorData::InfrastructureError {
                message: "Cannot apply stack mutations".to_string(),
                operation: Some("apply_mutations".to_string()),
                resource_id: None,
            })?;
        stack = processed_stack;

        // After stack processing, add any new resources created by the stack processor to the stack state
        for (new_resource_id, new_resource_entry) in stack.resources() {
            if !stack_state.resources.contains_key(new_resource_id) {
                // This is a new resource created by the stack processor (like ServiceAccount, infrastructure resources)
                // Create a mock ready controller for it based on the resource type and platform
                let mock_controller: Box<dyn ResourceController> = match (new_resource_entry.config.resource_type().0.as_ref(), platform) {
                    ("network", Platform::Aws) => {
                        Box::new(crate::network::AwsNetworkController::mock_ready(new_resource_id, 2))
                    },
                    ("network", Platform::Gcp) => {
                        Box::new(crate::network::GcpNetworkController::mock_ready(new_resource_id))
                    },
                    ("network", Platform::Azure) => {
                        Box::new(crate::network::AzureNetworkController::mock_ready(new_resource_id))
                    },
                    ("service_activation", Platform::Gcp) => {
                        Box::new(crate::service_activation::GcpServiceActivationController::mock_ready(new_resource_id))
                    },
                    ("service_activation", Platform::Azure) => {
                        Box::new(crate::service_activation::AzureServiceActivationController::mock_ready(new_resource_id))
                    },
                    ("remote-stack-management", Platform::Aws) => {
                        Box::new(crate::remote_stack_management::AwsRemoteStackManagementController::mock_ready(new_resource_id))
                    },
                    ("remote-stack-management", Platform::Gcp) => {
                        Box::new(crate::remote_stack_management::GcpRemoteStackManagementController::mock_ready(new_resource_id))
                    },
                    ("remote-stack-management", Platform::Azure) => {
                        Box::new(crate::remote_stack_management::AzureRemoteStackManagementController::mock_ready(new_resource_id))
                    },
                    ("service-account", Platform::Aws) => {
                        Box::new(crate::service_account::AwsServiceAccountController::mock_ready(new_resource_id))
                    },
                    ("service-account", Platform::Gcp) => {
                        Box::new(crate::service_account::GcpServiceAccountController::mock_ready(new_resource_id))
                    },
                    ("service-account", Platform::Azure) => {
                        Box::new(crate::service_account::AzureServiceAccountController::mock_ready(new_resource_id))
                    },
                    ("azure-resource-group", Platform::Azure) => {
                        Box::new(crate::infra_requirements::AzureResourceGroupController::mock_ready(new_resource_id))
                    },
                    ("azure-container-apps-environment", Platform::Azure) => {
                        Box::new(crate::infra_requirements::AzureContainerAppsEnvironmentController::mock_ready(new_resource_id))
                    },
                    ("azure-storage-account", Platform::Azure) => {
                        Box::new(crate::infra_requirements::AzureStorageAccountController::mock_ready(new_resource_id))
                    },
                    ("vault", Platform::Aws) => {
                        Box::new(crate::vault::AwsVaultController {
                            state: crate::vault::AwsVaultState::Ready,
                            account_id: Some("123456789012".to_string()),
                            region: Some("us-east-1".to_string()),
                            vault_prefix: Some(new_resource_id.clone()),
                            ..Default::default()
                        })
                    },
                    ("vault", Platform::Gcp) => {
                        Box::new(crate::vault::GcpVaultController {
                            state: crate::vault::GcpVaultState::Ready,
                            project_id: Some("mock-project".to_string()),
                            location: Some("us-central1".to_string()),
                            vault_prefix: Some(new_resource_id.clone()),
                            ..Default::default()
                        })
                    },
                    ("vault", Platform::Azure) => {
                        Box::new(crate::vault::AzureVaultController::mock_ready(new_resource_id))
                    },
                    // For unrecognized resource types, create a basic mock
                    _ => {
                        // Create a generic "ready" controller for unrecognized types
                        // This is a fallback - ideally all resource types should be handled above
                        Box::new(crate::storage::AwsStorageController::mock_ready(new_resource_id))
                    }
                };

                let mock_status = mock_controller.get_status();
                let external_binding = self.external_bindings.get(new_resource_id);
                let mock_outputs = external_binding
                    .and_then(ExternalBinding::to_resource_outputs)
                    .or_else(|| mock_controller.get_outputs());
                let remote_binding_params = if new_resource_entry.remote_access {
                    external_binding
                        .map(serde_json::to_value)
                        .transpose()
                        .into_alien_error()
                        .context(ErrorData::ResourceStateSerializationFailed {
                            resource_id: new_resource_id.clone(),
                            message: "Failed to serialize external binding parameters".to_string(),
                        })?
                } else {
                    None
                };

                // Serialize controller state
                let internal_state = if mock_status == ResourceStatus::Pending {
                    None
                } else {
                    Some(
                        crate::core::serialize_controller(&*mock_controller)
                            .expect("controller serialization"),
                    )
                };

                // Add to StackState
                let stack_resource_state = StackResourceState::builder()
                    .resource_type(new_resource_entry.config.resource_type().to_string())
                    .status(mock_status)
                    .config(new_resource_entry.config.clone())
                    .maybe_internal_state(internal_state)
                    .maybe_outputs(mock_outputs)
                    .maybe_remote_binding_params(remote_binding_params)
                    .lifecycle(new_resource_entry.lifecycle)
                    .dependencies(new_resource_entry.dependencies.clone())
                    .build();

                stack_state
                    .resources
                    .insert(new_resource_id.clone(), stack_resource_state);
            }
        }

        Ok(SingleControllerExecutor {
            controller,
            resource_id,
            platform,
            client_config,
            stack_settings: self.stack_settings,
            release_statements: self.release_statements,
            signed_config: self.signed_config,
            input_values: self.input_values,
            setup_run: self.setup_run,
            setup_run_id,
            management_config,
            management_external_id: self.management_external_id,
            gcp_federation_scope: self.gcp_federation_scope,
            compute_backend: self.compute_backend,
            environment_variables: self.environment_variables,
            external_bindings: self.external_bindings,
            monitoring: self.monitoring,
            domain_metadata: self.domain_metadata,
            volume_restores: self.volume_restores,
            deletion_policy: self.deletion_policy,
            public_endpoints: self.public_endpoints,
            runtime_identity_audience: self.runtime_identity_audience,
            deployment_token: self.deployment_token,
            desired_stack: stack,
            stack_state,
            registry: Arc::new(ResourceRegistry::with_built_ins()),
            service_provider: self
                .service_provider
                .unwrap_or_else(|| Arc::new(DefaultPlatformServiceProvider::default())),
            resource_prefix: self.resource_prefix,
            last_heartbeats: Vec::new(),
            initial_setup_authority: self.initial_setup_authority,
            delay_mode: self.delay_mode,
            suggested_delays: Vec::new(),
            manager_url: self.manager_url,
            native_image_host: self.native_image_host,
        })
    }
}

/// Creates the first standard test storage dependency
pub fn test_storage_1() -> Storage {
    Storage::new("test-storage-1".to_string()).build()
}

/// Creates the second standard test storage dependency
pub fn test_storage_2() -> Storage {
    Storage::new("test-storage-2".to_string()).build()
}

/// Creates the first standard test function dependency
pub fn test_function_1() -> Worker {
    Worker::new("test-function-1".to_string())
        .code(WorkerCode::Image {
            image: "test-image-1:latest".to_string(),
        })
        .permissions("default-profile".to_string())
        .build()
}

/// Creates the second standard test function dependency
pub fn test_function_2() -> Worker {
    Worker::new("test-function-2".to_string())
        .code(WorkerCode::Image {
            image: "test-image-2:latest".to_string(),
        })
        .permissions("default-profile".to_string())
        .build()
}

// Note: test_role_1() and test_role_2() methods removed - using ServiceAccount and permission profiles instead

/// Creates a standard test Azure Resource Group dependency
pub fn test_azure_resource_group() -> AzureResourceGroup {
    AzureResourceGroup::new("default-resource-group".to_string()).build()
}

/// Creates a standard test Azure Container Apps Environment dependency
pub fn test_azure_container_apps_environment() -> AzureContainerAppsEnvironment {
    AzureContainerAppsEnvironment::new("default-container-env".to_string()).build()
}

/// Creates a standard test Azure Storage Account dependency
pub fn test_azure_storage_account() -> AzureStorageAccount {
    AzureStorageAccount::new("default-storage-account".to_string()).build()
}

/// Creates a standard test Azure Service Bus Namespace dependency
pub fn test_azure_service_bus_namespace() -> AzureServiceBusNamespace {
    AzureServiceBusNamespace::new("default-service-bus-namespace".to_string()).build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::TestWorkerController;

    async fn test_executor() -> SingleControllerExecutor {
        SingleControllerExecutor::builder()
            .resource(test_function_1())
            .controller(TestWorkerController::default())
            .platform(Platform::Test)
            .build()
            .await
            .expect("executor should build")
    }

    #[tokio::test]
    async fn records_suggested_delays_without_sleeping() {
        let mut executor = test_executor().await;
        let started = std::time::Instant::now();

        executor
            .wait_for_next_step(Some(Duration::from_secs(30)))
            .await
            .expect("a 30 s delay is within the limit");
        executor
            .wait_for_next_step(None)
            .await
            .expect("no suggestion is fine");

        assert_eq!(executor.suggested_delays(), &[Duration::from_secs(30)]);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the default mode must not sleep"
        );
    }

    #[tokio::test]
    async fn rejects_a_delay_that_would_stall_a_deployment() {
        let mut executor = test_executor().await;

        let error = executor
            .wait_for_next_step(Some(MAX_SUGGESTED_DELAY + Duration::from_secs(1)))
            .await
            .expect_err("a delay over the limit should fail the run");

        assert!(
            error.to_string().contains("would stall a real deployment"),
            "unexpected error: {error}"
        );
        assert!(executor.suggested_delays().is_empty());
    }
}
