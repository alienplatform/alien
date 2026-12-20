//! Fast, deterministic deployment tests using Platform::Test
//!
//! These tests exercise the full crate::support::step() lifecycle with no cloud I/O.

mod support;

use alien_azure_clients::AzureClientConfigExt;
use alien_bindings::Vault as _;
use alien_core::{
    ClientConfig, ComputeCluster, ComputeClusterOutputs, DeploymentConfig, DeploymentState,
    DeploymentStatus, EnvironmentVariable, EnvironmentVariableType, EnvironmentVariablesSnapshot,
    Platform, ReleaseInfo, ResourceEntry, ResourceLifecycle, RuntimeMetadata, SetupManagement,
    SetupUpdateAuthorization, Stack, StackSettings, StackState, Storage, Vault, Worker, WorkerCode,
};
use alien_infra::{register_registry_extension, LocalComputeClusterController};
use chrono::Utc;
use indexmap::IndexMap;
use std::{collections::HashMap, sync::OnceLock};
use tempfile::TempDir;
use tokio::sync::MutexGuard;

#[path = "test_platform/dependent_rollout.rs"]
mod dependent_rollout;
#[path = "test_platform/failed_first_start_recovery.rs"]
mod failed_first_start_recovery;
#[path = "test_platform/interrupted_update_recovery.rs"]
mod interrupted_update_recovery;
#[path = "test_platform/interruptible_update_takeover.rs"]
mod interruptible_update_takeover;

const MAX_STEPS: usize = 100;

static TEST_VAULT_ENV_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

struct TestVaultEnv {
    _guard: MutexGuard<'static, ()>,
    _temp_dir: TempDir,
}

impl TestVaultEnv {
    /// The customer's side of the test vault: what they write with their
    /// cloud's CLI, outside Alien.
    fn customer_vault(&self) -> alien_bindings::providers::vault::LocalVault {
        alien_bindings::providers::vault::LocalVault::new(
            "deployer-secrets".to_string(),
            self._temp_dir.path().to_path_buf(),
        )
    }
}

impl Drop for TestVaultEnv {
    fn drop(&mut self) {
        std::env::remove_var("TEST_VAULT_DATA_DIR");
    }
}

async fn test_vault_env() -> TestVaultEnv {
    let guard = TEST_VAULT_ENV_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    std::env::set_var("TEST_VAULT_DATA_DIR", temp_dir.path().to_str().unwrap());

    TestVaultEnv {
        _guard: guard,
        _temp_dir: temp_dir,
    }
}

/// Helper to run deployment steps until a terminal status or max steps
async fn run_until_status(
    mut state: DeploymentState,
    config: DeploymentConfig,
    target_statuses: &[DeploymentStatus],
) -> DeploymentState {
    for step in 0..MAX_STEPS {
        // Check if we've reached one of the target statuses
        if target_statuses.contains(&state.status) {
            return state;
        }

        // Execute one step
        let result = crate::support::step(state.clone(), config.clone(), ClientConfig::Test, None)
            .await
            .expect("Step should not fail");

        state = result.state;

        // Progress indicator
        println!(
            "Step {}: status={:?}, suggested_delay={:?}",
            step, state.status, result.suggested_delay_ms
        );
    }

    panic!(
        "Did not reach target status after {} steps. Final status: {:?}",
        MAX_STEPS, state.status
    );
}

/// Helper to run until any of the terminal/synced statuses
async fn run_to_completion(state: DeploymentState, config: DeploymentConfig) -> DeploymentState {
    run_until_status(
        state,
        config,
        &[
            DeploymentStatus::Running,
            DeploymentStatus::InitialSetupFailed,
            DeploymentStatus::ProvisioningFailed,
            DeploymentStatus::UpdateFailed,
            DeploymentStatus::DeleteFailed,
            DeploymentStatus::RefreshFailed,
            DeploymentStatus::Deleted,
        ],
    )
    .await
}

/// The record of a resource as JSON, without the test controller's count of Ready checks. An
/// update reads the resources it leaves alone, and each read is one more check; nothing else
/// about the record may change.
fn without_ready_checks(resource: &alien_core::StackResourceState) -> serde_json::Value {
    let mut record = serde_json::to_value(resource).unwrap();
    record["_internal"]
        .as_object_mut()
        .expect("a controller state")
        .remove("readyChecks");
    record
}

/// Helper to request retry on a failed deployment
fn request_retry(state: &mut DeploymentState) {
    state.retry_requested = true;
}

/// Helper to start an update
fn start_update(state: &mut DeploymentState, new_release: ReleaseInfo) {
    state.status = DeploymentStatus::UpdatePending;
    state.target_release = Some(new_release);
}

/// Helper to start a delete
fn start_delete(state: &mut DeploymentState) {
    state.status = DeploymentStatus::DeletePending;
    // Keep target_release when starting delete - it's needed for preflight/mutation steps
    if state.target_release.is_none() && state.current_release.is_some() {
        state.target_release = state.current_release.clone();
    }
}

/// Create a minimal stack fixture for Platform::Test
fn create_test_stack(stack_id: &str, function_id: &str) -> Stack {
    let function = Worker::new(function_id.to_string())
        .code(WorkerCode::Image {
            image: "test:latest".to_string(),
        })
        .permissions("default".to_string())
        .build();

    let mut resources = IndexMap::new();
    resources.insert(
        function_id.to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(function),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        },
    );

    let mut profiles = IndexMap::new();
    profiles.insert("default".to_string(), alien_core::PermissionProfile::new());

    Stack {
        id: stack_id.to_string(),
        resources,
        permissions: alien_core::PermissionsConfig {
            profiles,
            management: alien_core::ManagementPermissions::Auto,
        },
        supported_platforms: None,
        inputs: Vec::new(),
        dynamic_container_repositories: Vec::new(),
        dynamic_container_image_resources: Vec::new(),
        extensions: Vec::new(),
        operations: None,
        built_architectures: Default::default(),
    }
}

/// Create a stack with one setup-owned Frozen resource and one Alien-owned Live resource.
fn create_test_stack_with_storage(stack_id: &str, storage_id: &str, function_id: &str) -> Stack {
    let storage = Storage::new(storage_id.to_string()).build();
    let function = Worker::new(function_id.to_string())
        .code(WorkerCode::Image {
            image: "test:latest".to_string(),
        })
        .permissions("default".to_string())
        .build();

    let mut resources = IndexMap::new();
    resources.insert(
        storage_id.to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(storage),
            lifecycle: ResourceLifecycle::Frozen,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        },
    );
    resources.insert(
        function_id.to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(function),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        },
    );

    let mut profiles = IndexMap::new();
    profiles.insert("default".to_string(), alien_core::PermissionProfile::new());

    Stack {
        id: stack_id.to_string(),
        resources,
        permissions: alien_core::PermissionsConfig {
            profiles,
            management: alien_core::ManagementPermissions::Auto,
        },
        supported_platforms: None,
        inputs: Vec::new(),
        dynamic_container_repositories: Vec::new(),
        dynamic_container_image_resources: Vec::new(),
        extensions: Vec::new(),
        operations: None,
        built_architectures: Default::default(),
    }
}

/// Create an environment variables snapshot fixture
fn create_env_vars_snapshot(hash: &str, include_secret: bool) -> EnvironmentVariablesSnapshot {
    let mut variables = vec![EnvironmentVariable {
        name: "PLAIN_VAR".to_string(),
        value: "plain_value".to_string(),
        var_type: EnvironmentVariableType::Plain,
        target_resources: None,
    }];

    if include_secret {
        variables.push(EnvironmentVariable {
            name: "SECRET_VAR".to_string(),
            value: "secret_value".to_string(),
            var_type: EnvironmentVariableType::Secret,
            target_resources: None,
        });
    }

    EnvironmentVariablesSnapshot {
        hash: hash.to_string(),
        variables,
        created_at: Utc::now().to_rfc3339(),
    }
}

/// The digest of the secrets last synced to the vault. It is keyed, so tests
/// compare digests with each other rather than with a computed value.
fn synced_digest(state: &DeploymentState) -> Option<String> {
    state
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.last_synced_env_vars_hash.clone())
}

/// Create a deployment config fixture
fn create_test_config(env_vars_hash: &str, include_secret: bool) -> DeploymentConfig {
    DeploymentConfig {
        management_external_id: None,
        image_registry: None,
        image_pull_secrets: Vec::new(),
        runtime_identity_audience: None,
        gcp_federation_scope: None,
        stored_secret_input_ids: None,
        input_values: Default::default(),
        deployment_name: Some("test deployment".to_string()),
        stack_settings: StackSettings::default(),
        management_config: None,
        environment_variables: create_env_vars_snapshot(env_vars_hash, include_secret),
        external_bindings: alien_core::ExternalBindings::default(),
        base_platform: None,
        label_domain: None,
        observe_label_selector: None,
        observe_all_namespaces: false,
        compute_backend: None,
        allow_frozen_changes: false,
        setup_run: false,
        setup_run_id: None,
        deployment_id: None,
        domain_metadata: None,
        public_endpoints: None,
        monitoring: None,
        manager_url: None,
        deployment_token: None,
        native_image_host: None,
        volume_restores: Vec::new(),
        value_slots: Vec::new(),
        deletion_policy: Default::default(),
        release_statements: None,
        signed_config: None,
        installed_setup_marker: None,
    }
}

/// Create an initial deployment state
fn create_initial_state(stack: Stack) -> DeploymentState {
    let release = ReleaseInfo {
        release_id: Some("rel_v1".to_string()),
        version: Some("1.0.0".to_string()),
        description: None,
        stack,
        signed: None,
        signer_lists: Vec::new(),
    };

    DeploymentState {
        status: DeploymentStatus::Pending,
        platform: Platform::Test,
        current_release: None,
        target_release: Some(release),
        stack_state: None,
        error: None,
        environment_info: None,
        runtime_metadata: None,
        retry_requested: false,
        protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
    }
}

/// A) Initial deploy flow tests

#[tokio::test]
async fn test_pending_to_running_happy_path_promotes_release() {
    let _vault = test_vault_env().await;

    let stack = create_test_stack("test-stack", "test-function");
    let config = create_test_config("hash_v1", false);
    let mut state = create_initial_state(stack);

    // Track initial target release
    let initial_target = state.target_release.clone().unwrap();

    // Run to completion
    state = run_to_completion(state, config).await;

    // Assert successful deployment
    assert_eq!(state.status, DeploymentStatus::Running);

    // Assert prepared_stack was set during Pending
    assert!(
        state.runtime_metadata.is_some(),
        "runtime_metadata should be set"
    );
    assert!(
        state
            .runtime_metadata
            .as_ref()
            .unwrap()
            .prepared_stack
            .is_some(),
        "prepared_stack should be set"
    );

    // Assert release promotion
    assert_eq!(
        state.current_release.as_ref().unwrap().release_id,
        initial_target.release_id,
        "current_release should be promoted from target"
    );
    assert!(
        state.target_release.is_none(),
        "target_release should be cleared"
    );
}

#[tokio::test]
async fn test_initial_setup_creates_only_frozen_resources() {
    let _vault = test_vault_env().await;

    let stack = create_test_stack_with_storage("test-stack", "test-storage", "test-function");
    let config = create_test_config("hash_v1", false);
    let mut state = create_initial_state(stack);

    state = run_until_status(state, config.clone(), &[DeploymentStatus::Provisioning]).await;

    let stack_state = state
        .stack_state
        .as_ref()
        .expect("stack_state should exist after InitialSetup");
    let storage = stack_state
        .resources
        .get("test-storage")
        .expect("frozen storage should be created during InitialSetup");
    assert_eq!(storage.status, alien_core::ResourceStatus::Running);
    assert!(
        !stack_state.resources.contains_key("test-function"),
        "live function must not be created during InitialSetup"
    );

    state = run_to_completion(state, config).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    let function = state
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .get("test-function")
        .expect("live function should be created during Provisioning");
    assert_eq!(function.status, alien_core::ResourceStatus::Running);
}

#[tokio::test]
async fn stale_waiting_for_machines_returns_to_provisioning() {
    let stack = create_test_stack("test-stack", "test-function");
    let config = create_test_config("hash_v1", false);
    let state = run_until_status(
        create_initial_state(stack),
        config.clone(),
        &[DeploymentStatus::Provisioning],
    )
    .await;
    assert!(state.current_release.is_none());
    assert!(state
        .runtime_metadata
        .as_ref()
        .unwrap()
        .pending_prepared_stack
        .is_none());
    let target = state.target_release.clone();
    let stale_state = DeploymentState {
        status: DeploymentStatus::WaitingForMachines,
        ..state
    };

    let result = crate::support::step(stale_state, config.clone(), ClientConfig::Test, None)
        .await
        .expect("provisioning step should succeed");

    assert_eq!(result.state.status, DeploymentStatus::Provisioning);
    let completed = run_to_completion(result.state, config).await;
    assert_eq!(completed.status, DeploymentStatus::Running);
    assert_eq!(completed.current_release, target);
    assert!(completed.target_release.is_none());
    assert_eq!(
        completed.stack_state.as_ref().unwrap().resources["test-function"].status,
        alien_core::ResourceStatus::Running
    );
}

#[tokio::test]
async fn initial_update_resumes_prepared_target_after_waiting_for_machines() {
    let config = create_test_config("target-env", false);
    let old_stack = create_test_stack_with_storage("test-stack", "archive", "old-worker");
    let mut state = run_until_status(
        create_initial_state(old_stack),
        config.clone(),
        &[DeploymentStatus::Provisioning],
    )
    .await;
    assert!(state.current_release.is_none());
    let frozen = state.stack_state.as_ref().unwrap().resources["archive"].clone();
    let baseline = state
        .runtime_metadata
        .as_ref()
        .unwrap()
        .prepared_stack
        .clone();
    state
        .runtime_metadata
        .as_mut()
        .unwrap()
        .direct_setup_revision = Some("setup-revision".into());

    let mut target = create_test_stack_with_storage("test-stack", "archive", "new-worker");
    target.resources.get_mut("new-worker").unwrap().config = alien_core::Resource::new(
        Worker::new("new-worker".into())
            .code(WorkerCode::Image {
                image: "demo:target".into(),
            })
            .permissions("default".into())
            .build(),
    );
    let target_release = ReleaseInfo {
        release_id: Some("rel_target".into()),
        version: Some("2.0.0".into()),
        description: None,
        stack: target,
        signed: None,
        signer_lists: Vec::new(),
    };
    start_update(&mut state, target_release.clone());
    state = run_until_status(state, config.clone(), &[DeploymentStatus::Updating]).await;
    let pending = state
        .runtime_metadata
        .as_ref()
        .unwrap()
        .pending_prepared_stack
        .clone();
    assert!(pending
        .as_ref()
        .unwrap()
        .resources
        .contains_key("new-worker"));
    assert_eq!(
        state.runtime_metadata.as_ref().unwrap().prepared_stack,
        baseline
    );

    // The setup-owned cluster is already Running; only its persisted inventory changes.
    // Test controllers reconcile the workloads, and no cluster controller action is needed.
    register_registry_extension(Box::new(|registry| {
        registry
            .register::<ComputeCluster>(ComputeCluster::RESOURCE_TYPE)
            .with_controller::<LocalComputeClusterController>(Platform::Test);
    }));
    let cluster = ResourceEntry {
        config: alien_core::Resource::new(ComputeCluster::new("machines".into()).build()),
        lifecycle: ResourceLifecycle::Frozen,
        dependencies: Vec::new(),
        display_name: None,
        description: None,
        remote_access: false,
        enabled_when: None,
    };
    let metadata = state.runtime_metadata.as_mut().unwrap();
    metadata
        .prepared_stack
        .as_mut()
        .unwrap()
        .resources
        .insert("machines".into(), cluster.clone());
    metadata
        .pending_prepared_stack
        .as_mut()
        .unwrap()
        .resources
        .insert("machines".into(), cluster);
    let pending = metadata.pending_prepared_stack.clone();
    state.platform = Platform::Machines;
    let mut inventory = alien_core::StackResourceState::new_pending(
        ComputeCluster::RESOURCE_TYPE.to_string(),
        alien_core::Resource::new(ComputeCluster::new("machines".into()).build()),
        Some(ResourceLifecycle::Frozen),
        Vec::new(),
    );
    inventory.status = alien_core::ResourceStatus::Running;
    let outputs = ComputeClusterOutputs {
        cluster_id: "demo-cluster".into(),
        horizon_ready: true,
        capacity_group_statuses: vec![],
        total_machines: 0,
    };
    inventory.outputs = Some(alien_core::ResourceOutputs::new(outputs.clone()));
    state
        .stack_state
        .as_mut()
        .unwrap()
        .resources
        .insert("machines".into(), inventory);
    let result = crate::support::step(state, config.clone(), ClientConfig::Test, None)
        .await
        .expect("updating should wait for inventory");
    state = result.state;
    assert_eq!(state.status, DeploymentStatus::WaitingForMachines);
    assert_eq!(result.suggested_delay_ms, Some(30_000));
    assert!(state.current_release.is_none());
    assert_eq!(
        state
            .runtime_metadata
            .as_ref()
            .unwrap()
            .pending_prepared_stack,
        pending
    );

    // Round-trip the checkpoint just as a later loop invocation reloads persisted state.
    state = serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
    state
        .stack_state
        .as_mut()
        .unwrap()
        .resources
        .get_mut("machines")
        .unwrap()
        .outputs = Some(alien_core::ResourceOutputs::new(ComputeClusterOutputs {
        total_machines: 1,
        ..outputs
    }));
    state = run_to_completion(state, config).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert_eq!(state.current_release, Some(target_release));
    assert!(state.target_release.is_none());
    let metadata = state.runtime_metadata.as_ref().unwrap();
    assert_eq!(metadata.prepared_stack, pending);
    assert!(metadata.pending_prepared_stack.is_none());
    assert_eq!(
        metadata.direct_setup_revision.as_deref(),
        Some("setup-revision")
    );
    let resources = &state.stack_state.as_ref().unwrap().resources;
    assert_eq!(
        without_ready_checks(&resources["archive"]),
        without_ready_checks(&frozen)
    );
    assert!(!resources.contains_key("old-worker"));
    assert_eq!(
        resources["new-worker"].status,
        alien_core::ResourceStatus::Running
    );
    let worker = resources["new-worker"]
        .config
        .downcast_ref::<Worker>()
        .unwrap();
    assert_eq!(
        worker.code,
        WorkerCode::Image {
            image: "demo:target".into()
        }
    );
    assert_eq!(
        worker.environment.get("PLAIN_VAR").map(String::as_str),
        Some("plain_value")
    );
}

/// B) Secrets sync behavior tests

#[tokio::test]
async fn test_provisioning_syncs_secrets_before_live_compute() {
    // Verify that secrets are synced before live compute resources are stepped.
    // With Frozen-only InitialSetup, the vault may become Running on the same
    // step that transitions to Provisioning, so Provisioning is the first
    // guaranteed sync point.
    let _vault_env = test_vault_env().await;

    let stack = create_test_stack("test-stack", "test-function");
    let config = create_test_config("hash_v1", true);
    let mut state = create_initial_state(stack);

    // Run until we reach Provisioning (InitialSetup must complete first)
    state = run_until_status(
        state.clone(),
        config.clone(),
        &[DeploymentStatus::Provisioning],
    )
    .await;

    // Execute one provisioning step. It must sync secrets before stepping
    // the live function.
    let result = crate::support::step(state.clone(), config.clone(), ClientConfig::Test, None)
        .await
        .expect("Step should succeed");
    state = result.state;

    assert!(
        synced_digest(&state).is_some(),
        "Secrets should be synced before live compute is stepped"
    );
}

#[tokio::test]
async fn test_deploy_with_secrets_reaches_running() {
    // End-to-end: a deployment with secret env vars should reach Running.
    // Before the fix, InitialSetup skipped secrets → functions crashed on
    // missing ALIEN_COMMANDS_TOKEN → deployment stuck in InitialSetupFailed.
    let _vault_env = test_vault_env().await;

    let stack = create_test_stack("test-stack", "test-function");
    let config = create_test_config("hash_v1", true);
    let state = create_initial_state(stack);

    let final_state = run_to_completion(state, config).await;

    assert_eq!(
        final_state.status,
        DeploymentStatus::Running,
        "Deployment with secrets should reach Running (not stuck in InitialSetupFailed)"
    );

    // Secrets should have been synced (hash recorded)
    assert!(synced_digest(&final_state).is_some());
}

#[tokio::test]
async fn test_provisioning_syncs_secrets_once_per_hash() {
    let _vault_env = test_vault_env().await;

    let stack = create_test_stack("test-stack", "test-function");
    let config = create_test_config("hash_v1", true);
    let mut state = create_initial_state(stack);

    // Run until we reach Provisioning
    state = run_until_status(
        state.clone(),
        config.clone(),
        &[DeploymentStatus::Provisioning],
    )
    .await;

    // Execute one provisioning step to trigger secret sync
    let result = crate::support::step(state.clone(), config.clone(), ClientConfig::Test, None)
        .await
        .expect("Step should succeed");
    state = result.state;

    // Assert hash was recorded after first sync
    let first = synced_digest(&state).expect("digest recorded after the first sync");

    // Run another step with same config (should skip sync)
    let result2 = crate::support::step(state.clone(), config.clone(), ClientConfig::Test, None)
        .await
        .expect("Step should succeed");
    state = result2.state;

    // The digest is unchanged: the same secrets were not synced again
    assert_eq!(synced_digest(&state), Some(first));

    // Should continue progressing (no error from skipped sync)
    assert!(
        state.status == DeploymentStatus::Provisioning || state.status == DeploymentStatus::Running
    );
}

#[tokio::test]
async fn test_provisioning_resyncs_when_hash_changes() {
    let _vault_env = test_vault_env().await;

    let stack = create_test_stack("test-stack", "test-function");
    let config1 = create_test_config("hash_v1", true);
    let mut state = create_initial_state(stack.clone());

    // Run until Provisioning and sync with hash_v1
    state = run_until_status(
        state.clone(),
        config1.clone(),
        &[DeploymentStatus::Provisioning],
    )
    .await;
    let result = crate::support::step(state.clone(), config1.clone(), ClientConfig::Test, None)
        .await
        .expect("Step should succeed");
    state = result.state;

    let first = synced_digest(&state).expect("digest recorded after the first sync");

    // Now change the desired secret value. Snapshot-only changes intentionally
    // do not trigger vault writes when the desired vault contents are unchanged.
    let mut config2 = create_test_config("hash_v2", true);
    config2.environment_variables.variables[1].value = "secret_value_v2".to_string();

    // If provisioning already completed (transitioned to Running), set state
    // back to Provisioning to test the resync behavior.
    if state.status != DeploymentStatus::Provisioning {
        state.status = DeploymentStatus::Provisioning;
    }

    // Run another step with new config
    let result2 = crate::support::step(state.clone(), config2.clone(), ClientConfig::Test, None)
        .await
        .expect("Step should succeed");
    state = result2.state;

    // A new digest shows the changed secret was synced
    let second = synced_digest(&state).expect("digest recorded after the resync");
    assert_ne!(second, first);
}

/// C) Running health checks + heartbeat tests

#[tokio::test]
async fn test_running_updates_heartbeat_when_healthy() {
    let _vault = test_vault_env().await;

    let stack = create_test_stack("test-stack", "test-function");
    let config = create_test_config("hash_v1", false);
    let mut state = create_initial_state(stack);

    // Get to Running state
    state = run_to_completion(state, config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);

    // Preserve target_release for the step call (deployment expects it even in Running)
    if state.target_release.is_none() && state.current_release.is_some() {
        state.target_release = state.current_release.clone();
    }

    // Call step() on Running status
    let result = crate::support::step(state.clone(), config, ClientConfig::Test, None)
        .await
        .expect("Step should succeed");

    // Assert status remains Running
    assert_eq!(result.state.status, DeploymentStatus::Running);

    // Assert heartbeat flag is set
    assert!(
        result.update_heartbeat,
        "update_heartbeat should be true for healthy Running"
    );
}

#[tokio::test]
async fn health_failure_recovers_through_observation_without_retry_or_reprovisioning() {
    let mut stack = create_test_stack("health-stack", "health-worker");
    let worker = Worker::new("health-worker".to_string())
        .code(WorkerCode::Image {
            image: "test:latest".to_string(),
        })
        .permissions("default".to_string())
        .environment(HashMap::from([
            (
                "SIMULATE_OBSERVED_URL_REFRESH".to_string(),
                "true".to_string(),
            ),
            (
                "SIMULATE_OBSERVED_REFRESH_FAIL_ONCE".to_string(),
                "true".to_string(),
            ),
        ]))
        .build();
    stack.resources.get_mut("health-worker").unwrap().config = alien_core::Resource::new(worker);
    let config = create_test_config("health", false);
    let state = run_to_completion(create_initial_state(stack), config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    let release = state.current_release.clone();
    let failed = crate::support::step(state, config.clone(), ClientConfig::Test, None)
        .await
        .unwrap();
    assert_eq!(failed.state.status, DeploymentStatus::RefreshFailed);
    assert!(!failed.state.retry_requested);
    let recovered = crate::support::step(failed.state, config, ClientConfig::Test, None)
        .await
        .unwrap();
    assert_eq!(recovered.state.status, DeploymentStatus::Running);
    assert!(recovered.update_heartbeat);
    assert!(!recovered.state.retry_requested);
    assert_eq!(recovered.state.current_release, release);
    let worker = &recovered.state.stack_state.as_ref().unwrap().resources["health-worker"];
    let outputs = worker
        .outputs
        .as_ref()
        .unwrap()
        .downcast_ref::<alien_core::WorkerOutputs>()
        .unwrap();
    // The second observation proves the existing controller survived; recreating
    // it would reset the observation counter and repeat the first failure.
    assert_eq!(
        outputs.public_endpoints["default"].url,
        "https://observed-2.test"
    );
}

#[tokio::test]
async fn explicit_retry_after_health_failure_preserves_the_running_resource() {
    let mut stack = create_test_stack("retry-health-stack", "health-worker");
    let worker = Worker::new("health-worker".to_string())
        .code(WorkerCode::Image {
            image: "test:latest".to_string(),
        })
        .permissions("default".to_string())
        .environment(HashMap::from([
            (
                "SIMULATE_OBSERVED_URL_REFRESH".to_string(),
                "true".to_string(),
            ),
            (
                "SIMULATE_OBSERVED_REFRESH_FAIL_ONCE".to_string(),
                "true".to_string(),
            ),
        ]))
        .build();
    stack.resources.get_mut("health-worker").unwrap().config = alien_core::Resource::new(worker);
    let config = create_test_config("retry-health", false);
    let state = run_to_completion(create_initial_state(stack), config.clone()).await;
    let failed = crate::support::step(state, config.clone(), ClientConfig::Test, None)
        .await
        .unwrap();
    assert_eq!(failed.state.status, DeploymentStatus::RefreshFailed);

    let mut retry_state = failed.state;
    request_retry(&mut retry_state);
    let retried = crate::support::step(retry_state, config.clone(), ClientConfig::Test, None)
        .await
        .unwrap();
    assert_eq!(retried.state.status, DeploymentStatus::Running);
    assert!(!retried.state.retry_requested);
    let retried_worker = &retried.state.stack_state.as_ref().unwrap().resources["health-worker"];
    assert_eq!(
        retried_worker.status,
        alien_core::ResourceStatus::RefreshFailed
    );
    let retried_outputs = retried_worker
        .outputs
        .as_ref()
        .unwrap()
        .downcast_ref::<alien_core::WorkerOutputs>()
        .unwrap();
    assert_eq!(
        retried_outputs.identifier.as_deref(),
        Some("test:worker:health-worker")
    );

    let observed = crate::support::step(retried.state, config, ClientConfig::Test, None)
        .await
        .unwrap();
    assert_eq!(observed.state.status, DeploymentStatus::Running);
    let observed_worker = &observed.state.stack_state.as_ref().unwrap().resources["health-worker"];
    let observed_outputs = observed_worker
        .outputs
        .as_ref()
        .unwrap()
        .downcast_ref::<alien_core::WorkerOutputs>()
        .unwrap();
    assert_eq!(
        observed_outputs.public_endpoints["default"].url,
        "https://observed-2.test"
    );
}

#[tokio::test]
async fn persistent_worker_failure_surfaces_during_provisioning() {
    let _vault = test_vault_env().await;

    // Create a function configured to fail persistently
    let function = Worker::new("test-function".to_string())
        .code(WorkerCode::Image {
            image: "test:latest".to_string(),
        })
        .permissions("default".to_string())
        .environment({
            let mut env = HashMap::new();
            env.insert(
                "SIMULATE_PERSISTENT_FAILURE".to_string(),
                "true".to_string(),
            );
            env
        })
        .build();

    let mut resources = IndexMap::new();
    resources.insert(
        "test-function".to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(function),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        },
    );

    let mut profiles = IndexMap::new();
    profiles.insert("default".to_string(), alien_core::PermissionProfile::new());

    let stack = Stack {
        id: "test-stack".to_string(),
        resources,
        permissions: alien_core::PermissionsConfig {
            profiles,
            management: alien_core::ManagementPermissions::Auto,
        },
        supported_platforms: None,
        inputs: Vec::new(),
        dynamic_container_repositories: Vec::new(),
        dynamic_container_image_resources: Vec::new(),
        extensions: Vec::new(),
        operations: None,
        built_architectures: Default::default(),
    };

    let config = create_test_config("hash_v1", false);
    let mut state = create_initial_state(stack);

    // This should fail during Provisioning because functions are Live resources.
    state = run_until_status(
        state,
        config.clone(),
        &[
            DeploymentStatus::Running,
            DeploymentStatus::ProvisioningFailed,
        ],
    )
    .await;

    assert_eq!(state.status, DeploymentStatus::ProvisioningFailed);
}

/// D) Update flow tests

#[tokio::test]
async fn test_update_flow_happy_path_promotes_release() {
    let _vault = test_vault_env().await;

    let stack_v1 = create_test_stack("test-stack", "test-function");
    let config = create_test_config("hash_v1", false);
    let mut state = create_initial_state(stack_v1);

    // Get to Running with release v1
    state = run_to_completion(state, config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    let v1_release = state.current_release.clone().unwrap();

    // Start an actual config update to v2.
    let mut stack_v2 = create_test_stack("test-stack", "test-function");
    let worker_v2 = Worker::new("test-function".to_string())
        .code(WorkerCode::Image {
            image: "test:v2".to_string(),
        })
        .permissions("default".to_string())
        .build();
    stack_v2.resources.get_mut("test-function").unwrap().config =
        alien_core::Resource::new(worker_v2);
    let release_v2 = ReleaseInfo {
        release_id: Some("rel_v2".to_string()),
        version: Some("2.0.0".to_string()),
        description: None,
        stack: stack_v2,
        signed: None,
        signer_lists: Vec::new(),
    };
    start_update(&mut state, release_v2.clone());

    // Run update to completion
    state = run_to_completion(state, config).await;

    // Assert successful update
    assert_eq!(state.status, DeploymentStatus::Running);

    // Assert release promotion
    assert_eq!(
        state.current_release.as_ref().unwrap().release_id,
        release_v2.release_id,
        "current_release should be promoted to v2"
    );
    assert!(
        state.target_release.is_none(),
        "target_release should be cleared"
    );
    assert_ne!(
        state.current_release.as_ref().unwrap().release_id,
        v1_release.release_id,
        "should have updated from v1"
    );
}

#[tokio::test]
async fn metadata_only_release_refreshes_frozen_service_account_labels() {
    let _vault = test_vault_env().await;
    let mut stack = create_test_stack("metadata-stack", "worker");
    stack.resources.insert(
        "identity".to_string(),
        ResourceEntry::new(
            alien_core::ServiceAccount::new("identity".to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .display_name("Original identity")
        .description("Original purpose"),
    );
    let config = create_test_config("hash_v1", false);
    let mut state = run_to_completion(create_initial_state(stack.clone()), config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    let installed = state.stack_state.as_ref().unwrap().resources["identity"].clone();

    for (release_id, name, description) in [
        (
            "rel_v2",
            Some("Application identity"),
            Some("Updated purpose"),
        ),
        ("rel_v3", None, None),
    ] {
        let entry = stack.resources.get_mut("identity").unwrap();
        entry.display_name = name.map(str::to_string);
        entry.description = description.map(str::to_string);
        start_update(&mut state, release_of(release_id, stack.clone()));
        state = run_to_completion(state, config.clone()).await;
        assert_eq!(state.status, DeploymentStatus::Running);
        let observed = &state.stack_state.as_ref().unwrap().resources["identity"];
        assert_eq!(observed.display_name.as_deref(), name);
        assert_eq!(observed.description.as_deref(), description);
        assert_eq!(observed.config, installed.config);
        assert_eq!(observed.outputs, installed.outputs);
        let prepared = state
            .runtime_metadata
            .as_ref()
            .unwrap()
            .prepared_stack
            .as_ref()
            .unwrap();
        assert_eq!(prepared.resources["identity"].display_name.as_deref(), name);
        assert_eq!(
            prepared.resources["identity"].description.as_deref(),
            description
        );
    }
}

fn worker_image_release(image: &str, release_id: &str) -> ReleaseInfo {
    let mut stack = create_test_stack("test-stack", "test-function");
    stack.resources.get_mut("test-function").unwrap().config = alien_core::Resource::new(
        Worker::new("test-function".to_string())
            .code(WorkerCode::Image {
                image: image.to_string(),
            })
            .permissions("default".to_string())
            .build(),
    );
    release_of(release_id, stack)
}

fn deployed_worker_image(state: &DeploymentState, worker_id: &str) -> String {
    match &state.stack_state.as_ref().unwrap().resources[worker_id]
        .config
        .downcast_ref::<Worker>()
        .unwrap()
        .code
    {
        WorkerCode::Image { image } => image.clone(),
        other => panic!("expected an image worker, got {other:?}"),
    }
}

/// A newer release can become the target while an update is still applying the
/// stack prepared for an older one. When that older stack converges, the newer
/// release has not been applied and must not be recorded as deployed.
#[tokio::test]
async fn a_release_that_supersedes_an_in_flight_update_is_applied_before_it_is_recorded() {
    let _vault = test_vault_env().await;
    let config = create_test_config("hash_v1", false);
    let mut state = run_to_completion(
        create_initial_state(create_test_stack("test-stack", "test-function")),
        config.clone(),
    )
    .await;
    assert_eq!(state.status, DeploymentStatus::Running);

    start_update(&mut state, worker_image_release("test:v2", "rel_v2"));
    state = run_until_status(state, config.clone(), &[DeploymentStatus::Updating]).await;
    assert_eq!(
        deployed_worker_image(&state, "test-function"),
        "test:latest",
        "the v2 stack is prepared but not applied yet"
    );

    // The manager rebuilds the target from the deployment record on every
    // pass, so a superseding release replaces it mid-update.
    let release_v3 = worker_image_release("test:v3", "rel_v3");
    state.target_release = Some(release_v3.clone());

    // v2 converges first. It is installed and must be reported as current
    // while v3 is prepared, in case v3 never succeeds.
    state = run_until_status(state, config.clone(), &[DeploymentStatus::UpdatePending]).await;
    assert_eq!(deployed_worker_image(&state, "test-function"), "test:v2");
    assert_eq!(
        state
            .current_release
            .as_ref()
            .unwrap()
            .release_id
            .as_deref(),
        Some("rel_v2")
    );
    assert_eq!(
        state.target_release.as_ref().unwrap().release_id,
        release_v3.release_id
    );

    state = run_to_completion(state, config).await;

    assert_eq!(state.status, DeploymentStatus::Running);
    assert_eq!(
        state.current_release.as_ref().unwrap().release_id,
        release_v3.release_id
    );
    assert_eq!(deployed_worker_image(&state, "test-function"), "test:v3");
    assert_eq!(
        state
            .runtime_metadata
            .as_ref()
            .unwrap()
            .prepared_stack
            .as_ref()
            .unwrap()
            .resources["test-function"]
            .config
            .downcast_ref::<Worker>()
            .unwrap()
            .code,
        WorkerCode::Image {
            image: "test:v3".to_string()
        },
        "the installed baseline must be the v3 stack"
    );
}

/// A release whose only resource is the image worker `worker_id`. A failing release's
/// worker update never succeeds, as a rollout whose new version is never healthy.
fn superseding_worker_release(
    worker_id: &str,
    image: &str,
    release_id: &str,
    failing: bool,
) -> ReleaseInfo {
    let mut worker = Worker::new(worker_id.to_string())
        .code(WorkerCode::Image {
            image: image.to_string(),
        })
        .permissions("default".to_string())
        .build();
    if failing {
        worker
            .environment
            .insert("SIMULATE_UPDATE_FAILURE".to_string(), "true".to_string());
    }
    let mut stack = create_test_stack("test-stack", worker_id);
    stack.resources.get_mut(worker_id).unwrap().config = alien_core::Resource::new(worker);
    release_of(release_id, stack)
}

fn release_id(release: Option<&ReleaseInfo>) -> Option<&str> {
    release.and_then(|release| release.release_id.as_deref())
}

/// The images the worker actually received, in order, without repeats of the same send.
fn images_sent(worker_id: &str) -> Vec<String> {
    let mut images: Vec<String> =
        alien_infra::test_worker_configs_deployed(&format!("test:worker:{worker_id}"))
            .into_iter()
            .map(|config| match config.code {
                WorkerCode::Image { image } => image,
                other => panic!("expected an image worker, got {other:?}"),
            })
            .collect();
    images.dedup();
    images
}

/// Runs a deployment to Running on v1, then starts an update to a v2 that never
/// succeeds and returns it while v2 is still applying.
async fn updating_to_a_failing_release(
    config: &DeploymentConfig,
    worker_id: &str,
) -> DeploymentState {
    let mut state = run_to_completion(
        create_initial_state(create_test_stack("test-stack", worker_id)),
        config.clone(),
    )
    .await;
    assert_eq!(state.status, DeploymentStatus::Running);
    start_update(
        &mut state,
        superseding_worker_release(worker_id, "test:v2", "rel_v2", true),
    );
    run_until_status(state, config.clone(), &[DeploymentStatus::Updating]).await
}

/// A newer release can supersede an update that never succeeds. When that update fails,
/// the newer release is prepared and applied without a retry, and the failure is
/// reported as the superseded release's, not the newer one's.
#[tokio::test]
async fn a_release_that_supersedes_a_failing_update_is_applied_without_a_retry() {
    let _vault = test_vault_env().await;
    let worker_id = "superseded-failing-update-fn";
    let config = create_test_config("hash_v1", false);
    let mut state = updating_to_a_failing_release(&config, worker_id).await;
    let installed_release = state.current_release.clone();
    state.target_release = Some(superseding_worker_release(
        worker_id, "test:v3", "rel_v3", false,
    ));

    state = run_until_status(
        state,
        config.clone(),
        &[
            DeploymentStatus::UpdatePending,
            DeploymentStatus::UpdateFailed,
            DeploymentStatus::Running,
        ],
    )
    .await;

    assert_eq!(
        state.status,
        DeploymentStatus::UpdatePending,
        "the failed v2 update must move on to v3, error: {:?}",
        state.error
    );
    let error = state.error.as_ref().expect("the v2 failure is reported");
    assert_eq!(error.code, "SUPERSEDED_UPDATE_FAILED");
    let context = error.context.as_ref().unwrap();
    assert_eq!(context["failed_release_id"], "rel_v2");
    assert_eq!(context["next_release_id"], "rel_v3");
    assert_eq!(
        error.message,
        "Release rel_v2 failed to roll out after release rel_v3 superseded it; applying rel_v3 next"
    );
    let cause = error
        .source
        .as_ref()
        .expect("the resource failures stay attached");
    assert_eq!(cause.code, "DEPLOYMENT_FAILED");
    assert!(
        serde_json::to_string(&cause.context)
            .unwrap()
            .contains(worker_id),
        "{cause:?}"
    );
    assert_eq!(
        release_id(state.current_release.as_ref()),
        release_id(installed_release.as_ref()),
        "the failed v2 was never installed"
    );
    let metadata = state.runtime_metadata.as_ref().unwrap();
    assert_eq!(metadata.pending_prepared_release_id, None);
    assert!(
        metadata.pending_prepared_stack.is_none(),
        "the superseded v2 stack must not stay pending"
    );

    state = run_to_completion(state, config).await;

    assert_eq!(state.status, DeploymentStatus::Running, "{:?}", state.error);
    assert!(state.error.is_none(), "{:?}", state.error);
    assert_eq!(release_id(state.current_release.as_ref()), Some("rel_v3"));
    assert_eq!(state.target_release, None);
    assert_eq!(deployed_worker_image(&state, worker_id), "test:v3");
    assert_eq!(
        images_sent(worker_id),
        vec!["test:latest", "test:v2", "test:v3"],
        "the worker must receive v3, not only record it"
    );
}

/// The engine applies only the target it is given. The manager never moves the target
/// of a pinned deployment past its pin, so a failed update of the pinned release stays
/// failed and waits for a retry, as before.
#[tokio::test]
async fn a_failed_update_of_the_current_target_waits_for_a_retry() {
    let _vault = test_vault_env().await;
    let worker_id = "failed-current-target-fn";
    let config = create_test_config("hash_v1", false);
    let state = updating_to_a_failing_release(&config, worker_id).await;

    let state = run_to_completion(state, config).await;

    assert_eq!(state.status, DeploymentStatus::UpdateFailed);
    assert_eq!(release_id(state.target_release.as_ref()), Some("rel_v2"));
    assert!(
        state
            .error
            .as_ref()
            .is_none_or(|error| error.code != "SUPERSEDED_UPDATE_FAILED"),
        "{:?}",
        state.error
    );
    assert_eq!(images_sent(worker_id), vec!["test:latest", "test:v2"]);
}

/// A release that supersedes the newer target while that target is still being prepared
/// is the one applied, and the deployment does not loop through the releases in between.
#[tokio::test]
async fn a_release_that_supersedes_the_next_target_while_it_prepares_is_applied() {
    let _vault = test_vault_env().await;
    let worker_id = "superseded-while-preparing-fn";
    let config = create_test_config("hash_v1", false);
    let mut state = updating_to_a_failing_release(&config, worker_id).await;
    state.target_release = Some(superseding_worker_release(
        worker_id, "test:v3", "rel_v3", false,
    ));
    state = run_until_status(state, config.clone(), &[DeploymentStatus::UpdatePending]).await;
    assert_eq!(
        state.error.as_ref().map(|error| error.code.as_str()),
        Some("SUPERSEDED_UPDATE_FAILED")
    );

    state.target_release = Some(superseding_worker_release(
        worker_id, "test:v4", "rel_v4", false,
    ));
    state = run_to_completion(state, config).await;

    assert_eq!(state.status, DeploymentStatus::Running, "{:?}", state.error);
    assert_eq!(release_id(state.current_release.as_ref()), Some("rel_v4"));
    assert_eq!(deployed_worker_image(&state, worker_id), "test:v4");
    assert_eq!(
        images_sent(worker_id),
        vec!["test:latest", "test:v2", "test:v4"],
        "v3 was superseded before it was applied"
    );
}

/// When the newer release fails too, its failure is its own: the deployment stops at
/// UpdateFailed instead of going around again.
#[tokio::test]
async fn a_superseding_release_that_also_fails_stops_at_update_failed() {
    let _vault = test_vault_env().await;
    let worker_id = "superseding-release-also-fails-fn";
    let config = create_test_config("hash_v1", false);
    let mut state = updating_to_a_failing_release(&config, worker_id).await;
    let installed_release = state.current_release.clone();
    state.target_release = Some(superseding_worker_release(
        worker_id, "test:v3", "rel_v3", true,
    ));

    let state = run_to_completion(state, config).await;

    assert_eq!(state.status, DeploymentStatus::UpdateFailed);
    assert_eq!(release_id(state.target_release.as_ref()), Some("rel_v3"));
    assert_eq!(
        state
            .runtime_metadata
            .as_ref()
            .unwrap()
            .pending_prepared_release_id
            .as_deref(),
        Some("rel_v3"),
        "v3 was prepared and applied before it failed"
    );
    assert_eq!(
        release_id(state.current_release.as_ref()),
        release_id(installed_release.as_ref())
    );
    assert!(
        state
            .error
            .as_ref()
            .is_none_or(|error| error.code != "SUPERSEDED_UPDATE_FAILED"),
        "{:?}",
        state.error
    );
    assert_eq!(
        images_sent(worker_id),
        vec!["test:latest", "test:v2", "test:v3"]
    );
}

#[tokio::test]
async fn setup_authorized_update_clears_authority_only_on_success() {
    let config = create_test_config("hash_v1", false);
    let mut state = run_to_completion(
        create_initial_state(create_test_stack("test-stack", "test-function")),
        config.clone(),
    )
    .await;

    let release_v2 = ReleaseInfo {
        release_id: Some("rel_v2".to_string()),
        version: Some("2.0.0".to_string()),
        description: None,
        stack: create_test_stack("test-stack", "test-function"),
        signed: None,
        signer_lists: Vec::new(),
    };
    state.target_release = Some(release_v2.clone());
    state.status = DeploymentStatus::UpdatePending;
    let frozen_digest = state
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.prepared_stack.as_ref())
        .unwrap()
        .setup_update_digest();
    state
        .runtime_metadata
        .as_mut()
        .unwrap()
        .setup_update_authorization = Some(SetupUpdateAuthorization {
        nonce: "successful-setup-revision".to_string(),
        baseline_frozen_digest: frozen_digest.clone(),
        target_frozen_digest: frozen_digest,
        release_id: "rel_v2".to_string(),
        setup_target: "target".to_string(),
        setup_fingerprint: "fingerprint".to_string(),
        setup_fingerprint_version: 1,
    });

    let first_update_step = crate::support::step(state, config.clone(), ClientConfig::Test, None)
        .await
        .expect("setup-authorized update should accept the desired release");
    assert_eq!(first_update_step.state.status, DeploymentStatus::Updating);

    let completed = run_to_completion(first_update_step.state, config).await;
    assert_eq!(completed.status, DeploymentStatus::Running);
    assert!(
        completed
            .runtime_metadata
            .as_ref()
            .unwrap()
            .setup_update_authorization
            .is_none(),
        "setup authorization must clear in the successful Running transition"
    );
    assert_eq!(
        completed.current_release.as_ref().unwrap().release_id,
        release_v2.release_id
    );
}

/// The setup update authority binds to the setup it was prepared for, not to one release: when
/// the release it was recorded for fails, a newer release needing the same setup still uses it,
/// and one needing other setup still waits for setup.
#[tokio::test]
async fn a_setup_authorization_carries_to_a_newer_release_with_the_same_setup() {
    let config = create_test_config("hash_v1", false);
    let running = run_to_completion(
        create_initial_state(create_test_stack("test-stack", "test-function")),
        config.clone(),
    )
    .await;
    assert_eq!(running.status, DeploymentStatus::Running);
    let baseline = running
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.prepared_stack.as_ref())
        .expect("running deployment has prepared stack")
        .setup_update_digest();
    // The setup the re-import prepared adds one setup-owned resource; its digest is the one a
    // deployment of that stack prepares.
    let with_storage =
        || create_test_stack_with_storage("test-stack", "setup-storage", "test-function");
    let target = run_to_completion(create_initial_state(with_storage()), config.clone())
        .await
        .runtime_metadata
        .and_then(|metadata| metadata.prepared_stack)
        .expect("a deployment of the target stack has a prepared stack")
        .setup_update_digest();
    assert_ne!(baseline, target, "the target needs setup");

    let update_to = |release_id: &str, stack: Stack| {
        let mut state = running.clone();
        start_update(
            &mut state,
            ReleaseInfo {
                release_id: Some(release_id.to_string()),
                version: None,
                description: None,
                stack,
                signed: None,
                signer_lists: Vec::new(),
            },
        );
        // Recorded for release 2, whose apply failed before it could use it.
        state
            .runtime_metadata
            .as_mut()
            .unwrap()
            .setup_update_authorization = Some(SetupUpdateAuthorization {
            nonce: "setup-revision".to_string(),
            baseline_frozen_digest: baseline.clone(),
            target_frozen_digest: target.clone(),
            release_id: "rel_v2".to_string(),
            setup_target: "target".to_string(),
            setup_fingerprint: "fingerprint".to_string(),
            setup_fingerprint_version: 1,
        });
        state
    };

    let accepted = alien_deployment::step(
        update_to("rel_v3", with_storage()),
        config.clone(),
        ClientConfig::Test,
        None,
    )
    .await
    .expect("release 3 needs the setup release 2's authorization was prepared for");
    assert_eq!(accepted.state.status, DeploymentStatus::Updating);

    let other_setup =
        create_test_stack_with_storage("test-stack", "other-storage", "test-function");
    let error = alien_deployment::step(
        update_to("rel_v3", other_setup),
        config,
        ClientConfig::Test,
        None,
    )
    .await
    .expect_err("release 3 needs other setup");
    let mut codes = vec![error.code.clone()];
    let mut source = error.source.as_deref();
    while let Some(inner) = source {
        codes.push(inner.code.clone());
        source = inner.source.as_deref();
    }
    assert!(
        codes.iter().any(|code| code == "DEPLOYMENT_SETUP_REQUIRED"),
        "{codes:?}"
    );
}

/// An Operator holds a `Running` deployment when the target release arrives. The authorization
/// the manager issued for that release must survive the move to `UpdatePending`, so the update
/// passes the setup check; one issued for another release is dropped there.
async fn running_deployment_with_setup_target(
    authorized_release: &str,
) -> (DeploymentState, DeploymentConfig) {
    let config = create_test_config("hash_v1", false);
    let running = run_to_completion(
        create_initial_state(create_test_stack("test-stack", "test-function")),
        config.clone(),
    )
    .await;
    assert_eq!(running.status, DeploymentStatus::Running);
    let baseline = running
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.prepared_stack.as_ref())
        .expect("running deployment has prepared stack")
        .setup_update_digest();
    let with_storage = create_test_stack_with_storage("test-stack", "setup-storage", "test-function");
    let target = run_to_completion(create_initial_state(with_storage.clone()), config.clone())
        .await
        .runtime_metadata
        .and_then(|metadata| metadata.prepared_stack)
        .expect("a deployment of the target stack has a prepared stack")
        .setup_update_digest();
    let mut state = running;
    // Unlike `start_update`, the status stays `Running`: the step itself notices the target.
    state.target_release = Some(ReleaseInfo {
        release_id: Some("rel_v3".to_string()),
        version: None,
        description: None,
        stack: with_storage,
        signed: None,
        signer_lists: Vec::new(),
    });
    state
        .runtime_metadata
        .as_mut()
        .unwrap()
        .setup_update_authorization = Some(SetupUpdateAuthorization {
        nonce: "setup-revision".to_string(),
        baseline_frozen_digest: baseline,
        target_frozen_digest: target,
        release_id: authorized_release.to_string(),
        setup_target: "target".to_string(),
        setup_fingerprint: "fingerprint".to_string(),
        setup_fingerprint_version: 1,
    });
    (state, config)
}

#[tokio::test]
async fn a_running_deployment_keeps_the_authorization_issued_for_its_target_release() {
    let (state, config) = running_deployment_with_setup_target("rel_v3").await;
    let step = alien_deployment::step(state, config, ClientConfig::Test, None)
        .await
        .expect("the authorized setup update passes the setup check");
    assert_eq!(step.state.status, DeploymentStatus::Updating);
}

#[tokio::test]
async fn a_running_deployment_drops_an_authorization_issued_for_another_release() {
    let (state, config) = running_deployment_with_setup_target("rel_v2").await;
    let error = alien_deployment::step(state, config, ClientConfig::Test, None)
        .await
        .expect_err("an authorization for another release does not cover this one");
    let mut source = error.source.as_deref();
    let mut codes = vec![error.code.clone()];
    while let Some(inner) = source {
        codes.push(inner.code.clone());
        source = inner.source.as_deref();
    }
    assert!(codes.iter().any(|c| c == "DEPLOYMENT_SETUP_REQUIRED"), "{codes:?}");
}

#[tokio::test]
/// A release that omits a setup-owned resource needs setup, exactly like one that adds one: the
/// update stops for setup before changing anything, instead of completing with the resource and
/// its grants left behind.
async fn an_update_omitting_a_frozen_resource_waits_for_setup() {
    let config = create_test_config("hash_v1", false);
    let mut state = run_to_completion(
        create_initial_state(create_test_stack("test-stack", "test-function")),
        config.clone(),
    )
    .await;
    assert_eq!(state.status, DeploymentStatus::Running);

    // Model setup-owned infrastructure imported alongside a release that does
    // not declare it. This is the ownership shape the runtime must preserve.
    let frozen = Storage::new("setup-storage".to_string()).build();
    state
        .runtime_metadata
        .as_mut()
        .and_then(|metadata| metadata.prepared_stack.as_mut())
        .expect("running deployment has prepared stack")
        .resources
        .insert(
            "setup-storage".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(frozen.clone()),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
    let mut frozen_state = alien_core::StackResourceState::new_pending(
        "storage".to_string(),
        alien_core::Resource::new(frozen),
        Some(ResourceLifecycle::Frozen),
        Vec::new(),
    );
    frozen_state.status = alien_core::ResourceStatus::Running;
    frozen_state.internal_state = Some(serde_json::json!({
        "type": "TestStorageController",
        "_controllerStateVersion": 1,
        "state": "ready",
        "bucketName": "test-setup-storage",
    }));
    state
        .stack_state
        .as_mut()
        .expect("running deployment has stack state")
        .resources
        .insert("setup-storage".to_string(), frozen_state);

    let mut target = create_test_stack("test-stack", "test-function");
    target.permissions = state
        .current_release
        .as_ref()
        .expect("running deployment has current release")
        .stack
        .permissions
        .clone();
    start_update(
        &mut state,
        ReleaseInfo {
            release_id: Some("rel_v2".to_string()),
            version: Some("2.0.0".to_string()),
            description: None,
            // The release omits the setup-owned frozen resource.
            stack: target,
            signed: None,
            signer_lists: Vec::new(),
        },
    );
    // The update step refuses before changing anything; the runner records this as
    // UpdateFailed and the control plane shows the update as blocked for setup.
    let error = crate::support::step(state.clone(), config, ClientConfig::Test, None)
        .await
        .expect_err("the update needs setup");
    let mut codes = vec![error.code.clone()];
    let mut source = error.source.as_deref();
    while let Some(inner) = source {
        codes.push(inner.code.clone());
        source = inner.source.as_deref();
    }
    assert!(
        codes.iter().any(|code| code == "DEPLOYMENT_SETUP_REQUIRED"),
        "{codes:?}"
    );
    assert!(
        format!("{error:?}").contains("'setup-storage' was removed"),
        "{error:?}"
    );
}

/// Once setup has deleted an omitted setup-owned resource (an imported setup re-imports state
/// without it), the update that follows must not bring it back from the installed baseline.
#[tokio::test]
async fn an_update_after_setup_removed_a_frozen_resource_does_not_recreate_it() {
    let config = create_test_config("hash_v1", false);
    let mut state = run_to_completion(
        create_initial_state(create_test_stack("test-stack", "test-function")),
        config.clone(),
    )
    .await;
    assert_eq!(state.status, DeploymentStatus::Running);

    let metadata = state
        .runtime_metadata
        .as_mut()
        .expect("running deployment has runtime metadata");
    let desired = metadata
        .prepared_stack
        .clone()
        .expect("running deployment has prepared stack");
    // The installed baseline still lists the resource; setup already deleted it, so the
    // re-imported state no longer holds it.
    metadata
        .prepared_stack
        .as_mut()
        .expect("prepared stack")
        .resources
        .insert(
            "setup-storage".to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(
                    Storage::new("setup-storage".to_string()).build(),
                ),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
    metadata.pending_prepared_stack = Some(desired.clone());
    metadata.pending_prepared_release_id = Some("rel_v2".to_string());
    state.target_release = Some(ReleaseInfo {
        release_id: Some("rel_v2".to_string()),
        version: Some("2.0.0".to_string()),
        description: None,
        stack: create_test_stack("test-stack", "test-function"),
        signed: None,
        signer_lists: Vec::new(),
    });
    state.status = DeploymentStatus::Updating;

    let state = run_to_completion(state, config).await;

    assert_eq!(state.status, DeploymentStatus::Running);
    assert!(
        !state
            .stack_state
            .as_ref()
            .expect("stack state")
            .resources
            .contains_key("setup-storage"),
        "the update recreated a resource setup deleted"
    );
    assert!(
        !state
            .runtime_metadata
            .as_ref()
            .and_then(|metadata| metadata.prepared_stack.as_ref())
            .expect("prepared stack")
            .resources
            .contains_key("setup-storage"),
        "the new baseline still lists a resource setup deleted"
    );
}

#[tokio::test]
async fn update_completes_after_removed_resource_is_deleted() {
    let _vault_env = test_vault_env().await;
    let config = create_test_config("hash_v1", false);
    let mut stack_v1 = create_test_stack("test-stack", "function-a");
    let function_b = Worker::new("function-b".to_string())
        .code(WorkerCode::Image {
            image: "test:latest".to_string(),
        })
        .permissions("default".to_string())
        .build();
    stack_v1.resources.insert(
        "function-b".to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(function_b),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        },
    );

    let mut state = run_to_completion(create_initial_state(stack_v1), config.clone()).await;
    let stack_v2 = create_test_stack("test-stack", "function-a");
    start_update(
        &mut state,
        ReleaseInfo {
            release_id: Some("rel_v2".to_string()),
            version: Some("2.0.0".to_string()),
            description: None,
            stack: stack_v2,
            signed: None,
            signer_lists: Vec::new(),
        },
    );

    let completed = run_to_completion(state, config).await;

    assert_eq!(completed.status, DeploymentStatus::Running);
    assert_eq!(
        completed
            .stack_state
            .as_ref()
            .unwrap()
            .resources
            .get("function-b")
            .unwrap()
            .status,
        alien_core::ResourceStatus::Deleted,
        "the executor's deletion tombstone should be preserved"
    );
    assert_eq!(
        completed.current_release.as_ref().unwrap().release_id,
        Some("rel_v2".to_string())
    );
    assert!(completed.target_release.is_none());
}

#[tokio::test]
async fn stale_waiting_for_machines_returns_to_updating() {
    let stack_v1 = create_test_stack("test-stack", "test-function");
    let config = create_test_config("hash_v1", false);
    let mut state = run_to_completion(create_initial_state(stack_v1), config.clone()).await;
    let release_v2 = ReleaseInfo {
        release_id: Some("rel_v2".to_string()),
        version: Some("2.0.0".to_string()),
        description: None,
        stack: create_test_stack("test-stack", "test-function-v2"),
        signed: None,
        signer_lists: Vec::new(),
    };
    start_update(&mut state, release_v2.clone());
    state = run_until_status(state, config.clone(), &[DeploymentStatus::Updating]).await;
    state.status = DeploymentStatus::WaitingForMachines;

    let result = crate::support::step(state, config.clone(), ClientConfig::Test, None)
        .await
        .expect("updating step should succeed");

    assert_eq!(result.state.status, DeploymentStatus::Updating);
    let completed = run_to_completion(result.state, config).await;
    assert_eq!(completed.status, DeploymentStatus::Running);
    assert_eq!(completed.current_release, Some(release_v2));
    assert!(completed.target_release.is_none());
    assert!(completed
        .runtime_metadata
        .as_ref()
        .unwrap()
        .pending_prepared_stack
        .is_none());
    assert_eq!(
        completed.stack_state.as_ref().unwrap().resources["test-function-v2"].status,
        alien_core::ResourceStatus::Running
    );
}

#[tokio::test]
async fn test_update_failed_retry_gate_returns_to_update_pending() {
    let _vault = test_vault_env().await;

    let stack_v1 = create_test_stack("test-stack", "test-function");
    let config = create_test_config("hash_v1", false);
    let mut state = create_initial_state(stack_v1);

    // Get to Running
    state = run_to_completion(state, config.clone()).await;

    // Start update with a function that will fail
    let function_v2 = Worker::new("test-function-v2".to_string())
        .code(WorkerCode::Image {
            image: "test:latest".to_string(),
        })
        .permissions("default".to_string())
        .environment({
            let mut env = HashMap::new();
            env.insert(
                "SIMULATE_PERSISTENT_FAILURE".to_string(),
                "true".to_string(),
            );
            env
        })
        .build();

    let mut resources = IndexMap::new();
    resources.insert(
        "test-function-v2".to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(function_v2),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        },
    );

    let mut profiles = IndexMap::new();
    profiles.insert("default".to_string(), alien_core::PermissionProfile::new());

    let stack_v2 = Stack {
        id: "test-stack".to_string(),
        resources,
        permissions: alien_core::PermissionsConfig {
            profiles,
            management: alien_core::ManagementPermissions::Auto,
        },
        supported_platforms: None,
        inputs: Vec::new(),
        dynamic_container_repositories: Vec::new(),
        dynamic_container_image_resources: Vec::new(),
        extensions: Vec::new(),
        operations: None,
        built_architectures: Default::default(),
    };

    let release_v2 = ReleaseInfo {
        release_id: Some("rel_v2".to_string()),
        version: Some("2.0.0".to_string()),
        description: None,
        stack: stack_v2,
        signed: None,
        signer_lists: Vec::new(),
    };
    start_update(&mut state, release_v2);
    // Setup registration transitions the deployment directly to UpdatePending;
    // it is not an ordinary newer-release reconciliation.
    state.status = DeploymentStatus::UpdatePending;
    let frozen_digest = state
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.prepared_stack.as_ref())
        .expect("running deployment should retain its prepared stack")
        .setup_update_digest();
    state
        .runtime_metadata
        .as_mut()
        .unwrap()
        .setup_update_authorization = Some(SetupUpdateAuthorization {
        nonce: "setup-revision".to_string(),
        baseline_frozen_digest: frozen_digest.clone(),
        target_frozen_digest: frozen_digest,
        release_id: "rel_v2".to_string(),
        setup_target: "target".to_string(),
        setup_fingerprint: "fingerprint".to_string(),
        setup_fingerprint_version: 1,
    });

    // Run until UpdateFailed
    state = run_until_status(state, config.clone(), &[DeploymentStatus::UpdateFailed]).await;
    assert!(
        state
            .runtime_metadata
            .as_ref()
            .unwrap()
            .setup_update_authorization
            .is_none(),
        "a failed update that consumed the setup import spends its authorization: the import's \
         setup is the installed baseline, so a retry needs none"
    );

    // Persist and restore the failed deployment, matching a manager restart.
    state = serde_json::from_str(
        &serde_json::to_string(&state).expect("failed deployment should serialize"),
    )
    .expect("failed deployment should deserialize");

    let failed_resource = state
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .values()
        .find(|resource| {
            matches!(
                resource.status,
                alien_core::ResourceStatus::ProvisionFailed
                    | alien_core::ResourceStatus::UpdateFailed
                    | alien_core::ResourceStatus::DeleteFailed
                    | alien_core::ResourceStatus::RefreshFailed
            )
        })
        .expect("update should contain a failed resource");
    assert!(failed_resource.retry_attempt > 0);
    assert!(failed_resource.last_failed_state.is_some());
    let exhausted_retry_attempt = failed_resource.retry_attempt;
    assert!(
        state
            .runtime_metadata
            .as_ref()
            .unwrap()
            .setup_update_authorization
            .is_none(),
        "the spent authorization stays spent across a restart"
    );

    // Without retry_requested, should stay in failed state
    let result = crate::support::step(state.clone(), config.clone(), ClientConfig::Test, None)
        .await
        .expect("Step should succeed");
    assert_eq!(result.state.status, DeploymentStatus::UpdateFailed);

    // Keep the persisted failed state to reproduce a corrective release being
    // selected directly by the release controller.
    let mut corrective_state = state.clone();

    // With retry_requested, should transition to UpdatePending (not Updating)
    request_retry(&mut state);
    let result = crate::support::step(state, config.clone(), ClientConfig::Test, None)
        .await
        .expect("Step should succeed");
    assert_eq!(
        result.state.status,
        DeploymentStatus::UpdatePending,
        "UpdateFailed retry should go to UpdatePending"
    );
    assert!(
        !result.state.retry_requested,
        "retry flag should be cleared"
    );

    let retried_resource = result
        .state
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .values()
        .find(|resource| resource.config.id() == "test-function-v2")
        .expect("retried resource should remain in stack state");
    assert!(
        matches!(
            retried_resource.status,
            alien_core::ResourceStatus::ProvisionFailed
                | alien_core::ResourceStatus::UpdateFailed
                | alien_core::ResourceStatus::RefreshFailed
        ),
        "UpdatePending must retain the failed checkpoint until the final desired stack is prepared"
    );
    assert!(retried_resource.last_failed_state.is_some());
    assert!(
        result
            .state
            .runtime_metadata
            .as_ref()
            .unwrap()
            .setup_update_authorization
            .is_none(),
        "the retry needs no setup authorization"
    );

    // Preflight first prepares the exact desired stack. Only the following
    // Updating step may decide that the failed resource is unchanged and
    // resume its saved controller with a fresh retry budget.
    let result = crate::support::step(result.state, config.clone(), ClientConfig::Test, None)
        .await
        .expect("retry preflight should succeed");
    assert_eq!(result.state.status, DeploymentStatus::Updating);

    let result = crate::support::step(result.state, config.clone(), ClientConfig::Test, None)
        .await
        .expect("unchanged failed resource should resume");
    let resumed_resource = result
        .state
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .values()
        .find(|resource| resource.config.id() == "test-function-v2")
        .expect("resumed resource should remain in stack state");
    assert!(
        resumed_resource.retry_attempt < exhausted_retry_attempt,
        "resuming the unchanged failure should grant it a fresh retry budget"
    );

    // A newly selected corrective release enters UpdatePending directly rather
    // than passing through the manual UpdateFailed retry handler. The executor
    // must compare the fully prepared desired config with the failed config and
    // restart planning instead of resuming the superseded polling checkpoint.
    corrective_state.status = DeploymentStatus::UpdatePending;
    corrective_state.retry_requested = false;
    corrective_state.target_release = Some(ReleaseInfo {
        release_id: Some("rel_v3".to_string()),
        version: Some("3.0.0".to_string()),
        description: None,
        stack: create_test_stack("test-stack", "test-function-v2"),
        signed: None,
        signer_lists: Vec::new(),
    });
    corrective_state
        .runtime_metadata
        .as_mut()
        .unwrap()
        .setup_update_authorization = None;

    let corrected = run_to_completion(corrective_state, config).await;
    assert_eq!(corrected.status, DeploymentStatus::Running);
    assert_eq!(
        corrected
            .current_release
            .as_ref()
            .and_then(|release| release.release_id.as_deref()),
        Some("rel_v3")
    );
    let corrected_resource = corrected
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .get("test-function-v2")
        .expect("corrected resource should remain in stack state");
    assert_eq!(
        corrected_resource.status,
        alien_core::ResourceStatus::Running
    );
    assert_eq!(corrected_resource.retry_attempt, 0);
    assert!(corrected_resource.error.is_none());
    assert!(corrected_resource.last_failed_state.is_none());
}

async fn assert_failed_retry_transition(
    failed_status: DeploymentStatus,
    retried_status: DeploymentStatus,
) {
    let stack = create_test_stack("test-stack", "test-function");
    let config = create_test_config("hash_v1", false);
    let mut state = create_initial_state(stack);
    state.status = failed_status;
    state.stack_state = Some(StackState::new(Platform::Test));

    // Setup and delete retries read what setup recorded; a deployment reaches either
    // failure only after Pending wrote runtime metadata.
    if matches!(
        failed_status,
        DeploymentStatus::DeleteFailed | DeploymentStatus::InitialSetupFailed
    ) {
        state.runtime_metadata = Some(RuntimeMetadata::default());
    }

    let result = crate::support::step(state.clone(), config.clone(), ClientConfig::Test, None)
        .await
        .expect("failed status without retry should remain terminal");
    assert_eq!(result.state.status, failed_status);
    assert!(
        !result.state.retry_requested,
        "retry flag should remain false when no retry was requested"
    );

    request_retry(&mut state);
    let result = crate::support::step(state, config, ClientConfig::Test, None)
        .await
        .expect("failed status with retry should transition");
    assert_eq!(result.state.status, retried_status);
    assert!(
        !result.state.retry_requested,
        "retry flag should be cleared after retry transition"
    );
}

#[tokio::test]
async fn test_initial_setup_failed_retry_gate_returns_to_initial_setup() {
    assert_failed_retry_transition(
        DeploymentStatus::InitialSetupFailed,
        DeploymentStatus::InitialSetup,
    )
    .await;
}

#[tokio::test]
async fn test_provisioning_failed_retry_gate_returns_to_provisioning() {
    assert_failed_retry_transition(
        DeploymentStatus::ProvisioningFailed,
        DeploymentStatus::Provisioning,
    )
    .await;
}

#[tokio::test]
async fn test_delete_failed_retry_gate_returns_to_deleting() {
    assert_failed_retry_transition(DeploymentStatus::DeleteFailed, DeploymentStatus::Deleting)
        .await;
}

/// E) Delete flow tests

#[tokio::test]
async fn default_delete_halts_software_and_hands_off_retained_data() {
    let _vault = test_vault_env().await;
    let stack = create_test_stack("test-stack", "test-function");
    let config = create_test_config("hash_v1", false);
    let mut state = run_to_completion(create_initial_state(stack), config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    let vault =
        serde_json::to_value(&state.stack_state.as_ref().unwrap().resources["secrets"]).unwrap();
    start_delete(&mut state);
    let state = run_until_status(state, config, &[DeploymentStatus::RetentionRequired]).await;
    assert_eq!(state.status, DeploymentStatus::RetentionRequired);
    let resources = &state.stack_state.unwrap().resources;
    assert_eq!(
        resources["test-function"].status,
        alien_core::ResourceStatus::Deleted
    );
    assert_eq!(serde_json::to_value(&resources["secrets"]).unwrap(), vault);
}

/// A running automatic-setup deployment with Frozen storage the runtime created and a Live
/// vault the package owns.
async fn running_automatic_setup_with_package_vault() -> (DeploymentState, DeploymentConfig) {
    let mut stack = create_test_stack_with_storage("automatic", "data", "api");
    stack.resources.insert(
        "app-secrets".to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(Vault::new("app-secrets".to_string()).build()),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        },
    );
    let mut config = create_test_config("hash_v1", false);
    config.stack_settings.setup_management = SetupManagement::Automatic;
    let mut state = create_initial_state(stack);

    state = run_to_completion(state, config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running, "{:?}", state.error);
    (state, config)
}

async fn delete_until_setup_teardown(
    mut state: DeploymentState,
    config: DeploymentConfig,
) -> DeploymentState {
    state
        .runtime_metadata
        .get_or_insert_default()
        .deletion_policy = alien_core::DeletionPolicy::Erase;
    start_delete(&mut state);
    let state = run_until_status(
        state,
        config,
        &[
            DeploymentStatus::TeardownRequired,
            DeploymentStatus::Deleted,
        ],
    )
    .await;
    assert_eq!(state.status, DeploymentStatus::TeardownRequired);
    state
}

/// An automatic setup package creates only its scaffolding types, vaults among them. The
/// runtime created the Frozen storage, and the package's teardown cannot see it, so runtime
/// explicit erase must delete it before handing off. A vault belongs to the package even when Live, so
/// it stays for that teardown: deleting it here makes the package's destroy fail on a missing
/// resource.
#[tokio::test]
async fn automatic_setup_runtime_cleanup_removes_only_what_the_runtime_created() {
    let _vault = test_vault_env().await;
    let (state, config) = running_automatic_setup_with_package_vault().await;
    let vault = serde_json::to_value(&state.stack_state.as_ref().unwrap().resources["app-secrets"])
        .unwrap();
    let state = delete_until_setup_teardown(state, config).await;

    let resources = &state.stack_state.expect("stack state").resources;
    for runtime_created in ["data", "api", "default-sa"] {
        assert_eq!(
            resources[runtime_created].status,
            alien_core::ResourceStatus::Deleted,
            "runtime cleanup must delete '{runtime_created}'"
        );
    }
    assert_eq!(
        resources["app-secrets"].status,
        alien_core::ResourceStatus::Running,
        "the package's vault stays for setup teardown"
    );
    assert_eq!(
        serde_json::to_value(&resources["app-secrets"]).unwrap(),
        vault
    );
}

/// Controllers see the persisted deletion policy, so an erase can also remove what they
/// keep after a retained delete.
#[tokio::test]
async fn runtime_erase_runs_controller_deletes_under_the_persisted_policy() {
    let _vault = test_vault_env().await;
    let store_id = "erase-policy-store";
    let mut config = create_test_config("hash_v1", false);
    config.stack_settings.setup_management = SetupManagement::Automatic;
    let state = run_to_completion(
        create_initial_state(create_test_stack_with_storage("erase", store_id, "api")),
        config.clone(),
    )
    .await;
    assert_eq!(state.status, DeploymentStatus::Running, "{:?}", state.error);

    delete_until_setup_teardown(state, config).await;

    assert_eq!(
        alien_infra::test_storage_delete_policies(store_id),
        vec![alien_core::DeletionPolicy::Erase]
    );
}

/// A failed runtime-created account must also be removed before setup teardown. The
/// package vault's grant-only dependency does not require retaining the account.
#[tokio::test]
async fn automatic_setup_runtime_cleanup_deletes_a_failed_account_before_handoff() {
    let _vault = test_vault_env().await;
    let (mut state, config) = running_automatic_setup_with_package_vault().await;
    let vault = serde_json::to_value(&state.stack_state.as_ref().unwrap().resources["app-secrets"])
        .unwrap();
    let account = state
        .stack_state
        .as_mut()
        .expect("stack state")
        .resources
        .get_mut("default-sa")
        .expect("default service account");
    let mut checkpoint = account.internal_state.clone().expect("account controller");
    checkpoint["state"] = serde_json::json!("updateConfig");
    account.status = alien_core::ResourceStatus::UpdateFailed;
    account.internal_state = Some(checkpoint.clone());
    account.last_failed_state = Some(checkpoint);
    state.status = DeploymentStatus::UpdateFailed;

    let state = delete_until_setup_teardown(state, config).await;

    let resources = &state.stack_state.expect("stack state").resources;
    assert_eq!(
        resources["app-secrets"].status,
        alien_core::ResourceStatus::Running
    );
    assert_eq!(
        resources["default-sa"].status,
        alien_core::ResourceStatus::Deleted,
        "runtime cleanup must finish account deletion before setup teardown"
    );
    assert_eq!(
        serde_json::to_value(&resources["app-secrets"]).unwrap(),
        vault
    );
}

/// A denied delete must not finish the deployment's teardown. The resource stays recorded as
/// DeleteFailed with its controller state, the deployment ends DeleteFailed, and the headline
/// error names the resource that is left.
#[tokio::test]
async fn denied_delete_leaves_the_deployment_delete_failed_with_the_resource_named() {
    let _vault = test_vault_env().await;

    let mut stack = create_test_stack("test-stack", "denied-fn");
    let mut worker = stack.resources["denied-fn"]
        .config
        .downcast_ref::<Worker>()
        .expect("a worker")
        .clone();
    worker.environment.insert(
        "SIMULATE_DELETE_ACCESS_DENIED".to_string(),
        "true".to_string(),
    );
    stack
        .resources
        .get_mut("denied-fn")
        .expect("the worker entry")
        .config = alien_core::Resource::new(worker);
    let config = create_test_config("hash_v1", false);
    let mut state = run_to_completion(create_initial_state(stack), config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);

    start_delete(&mut state);
    let state = run_until_status(
        state,
        config,
        &[
            DeploymentStatus::TeardownRequired,
            DeploymentStatus::DeleteFailed,
            DeploymentStatus::Deleted,
        ],
    )
    .await;

    assert_eq!(state.status, DeploymentStatus::DeleteFailed);
    let resource = &state
        .stack_state
        .as_ref()
        .expect("stack state is kept")
        .resources["denied-fn"];
    assert_eq!(resource.status, alien_core::ResourceStatus::DeleteFailed);
    assert!(
        resource.internal_state.is_some(),
        "the controller state naming the remote worker is kept"
    );
    let headline = alien_deployment::deployment_headline_error_from_state(&state)
        .expect("a DeleteFailed deployment has a headline error");
    assert_eq!(headline.code, "DELETE_ACCESS_LOST", "{headline:?}");
    assert!(!headline.retryable);
    for expected in [
        "the management role was denied deleting 'denied-fn'",
        "these resources may be left in the cloud account: 'denied-fn' (worker)",
        "`alien deployments delete <deployment-id> --force <deployment-name>`",
    ] {
        assert!(
            headline.message.contains(expected),
            "{expected:?} missing from {:?}",
            headline.message
        );
    }
    let summary = headline
        .source
        .as_deref()
        .expect("the resource errors stay under the explanation");
    assert_eq!(summary.code, "DEPLOYMENT_FAILED");
    assert!(
        format!("{summary:?}").contains("REMOTE_ACCESS_DENIED"),
        "the denial stays in the chain: {summary:?}"
    );
}

/// A delete where any resource fails for a reason other than a denial keeps the resource error
/// summary: only when every failure is a denial has the management role lost access.
#[tokio::test]
async fn a_delete_that_fails_without_a_denial_keeps_the_resource_errors() {
    let _vault = test_vault_env().await;

    let mut stack = create_test_stack("test-stack", "denied-fn");
    let denied = stack.resources["denied-fn"].clone();
    for (id, simulation, value) in [
        ("denied-fn", "SIMULATE_DELETE_ACCESS_DENIED", "true"),
        ("failing-fn", "SIMULATE_DELETE_POLL_FAILURE_COUNT", "1000"),
    ] {
        let mut worker = denied
            .config
            .downcast_ref::<Worker>()
            .expect("a worker")
            .clone();
        worker.id = id.to_string();
        worker
            .environment
            .insert(simulation.to_string(), value.to_string());
        let mut entry = denied.clone();
        entry.config = alien_core::Resource::new(worker);
        stack.resources.insert(id.to_string(), entry);
    }
    let config = create_test_config("hash_v1", false);
    let mut state = run_to_completion(create_initial_state(stack), config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);

    start_delete(&mut state);
    let state = run_until_status(
        state,
        config,
        &[
            DeploymentStatus::TeardownRequired,
            DeploymentStatus::DeleteFailed,
            DeploymentStatus::Deleted,
        ],
    )
    .await;

    assert_eq!(state.status, DeploymentStatus::DeleteFailed);
    // Both fail at the same delete step, so both deletes have failed when the deployment has.
    let resources = &state
        .stack_state
        .as_ref()
        .expect("stack state is kept")
        .resources;
    for id in ["denied-fn", "failing-fn"] {
        assert_eq!(
            resources[id].status,
            alien_core::ResourceStatus::DeleteFailed,
            "{id}"
        );
    }
    let headline = alien_deployment::deployment_headline_error_from_state(&state)
        .expect("a DeleteFailed deployment has a headline error");
    assert_eq!(headline.code, "DEPLOYMENT_FAILED", "{headline:?}");
    let described = format!("{headline:?}");
    for id in ["denied-fn", "failing-fn"] {
        assert!(described.contains(id), "{id} missing from {headline:?}");
    }
}

/// F) Interrupt-on-failure behavior

/// Build a two-resource stack where `failing-fn` will exhaust its retries and fail while
/// `sibling-fn` is independent (no dependency). `sibling-fn` starts provisioning first because
/// the executor processes resources in parallel; its provisioning will still be in progress when
/// `failing-fn` transitions to ProvisionFailed.
fn create_two_function_stack_one_fails(stack_id: &str) -> Stack {
    let failing_fn = Worker::new("failing-fn".to_string())
        .code(WorkerCode::Image {
            image: "test:latest".to_string(),
        })
        .permissions("default".to_string())
        .environment({
            let mut env = HashMap::new();
            env.insert(
                "SIMULATE_PERSISTENT_FAILURE".to_string(),
                "true".to_string(),
            );
            env
        })
        .build();

    let sibling_fn = Worker::new("sibling-fn".to_string())
        .code(WorkerCode::Image {
            image: "test:latest".to_string(),
        })
        .permissions("default".to_string())
        .build();

    let mut resources = IndexMap::new();
    resources.insert(
        "failing-fn".to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(failing_fn),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        },
    );
    resources.insert(
        "sibling-fn".to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(sibling_fn),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        },
    );

    let mut profiles = IndexMap::new();
    profiles.insert("default".to_string(), alien_core::PermissionProfile::new());

    Stack {
        id: stack_id.to_string(),
        resources,
        permissions: alien_core::PermissionsConfig {
            profiles,
            management: alien_core::ManagementPermissions::Auto,
        },
        supported_platforms: None,
        inputs: Vec::new(),
        dynamic_container_repositories: Vec::new(),
        dynamic_container_image_resources: Vec::new(),
        extensions: Vec::new(),
        operations: None,
        built_architectures: Default::default(),
    }
}

/// Build a two-resource stack where `sibling-fn` depends on `failing-fn`.
/// `sibling-fn` will be in Pending when `failing-fn` fails.
fn create_two_function_stack_dependent_one_fails(stack_id: &str) -> Stack {
    let failing_fn = Worker::new("failing-fn".to_string())
        .code(WorkerCode::Image {
            image: "test:latest".to_string(),
        })
        .permissions("default".to_string())
        .environment({
            let mut env = HashMap::new();
            env.insert(
                "SIMULATE_PERSISTENT_FAILURE".to_string(),
                "true".to_string(),
            );
            env
        })
        .build();

    let sibling_fn = Worker::new("sibling-fn".to_string())
        .code(WorkerCode::Image {
            image: "test:latest".to_string(),
        })
        .permissions("default".to_string())
        .build();

    let mut resources = IndexMap::new();
    resources.insert(
        "failing-fn".to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(failing_fn),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        },
    );
    resources.insert(
        "sibling-fn".to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(sibling_fn),
            lifecycle: ResourceLifecycle::Live,
            dependencies: vec![alien_core::ResourceRef::new(
                alien_core::Worker::RESOURCE_TYPE,
                "failing-fn".to_string(),
            )],
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        },
    );

    let mut profiles = IndexMap::new();
    profiles.insert("default".to_string(), alien_core::PermissionProfile::new());

    Stack {
        id: stack_id.to_string(),
        resources,
        permissions: alien_core::PermissionsConfig {
            profiles,
            management: alien_core::ManagementPermissions::Auto,
        },
        supported_platforms: None,
        inputs: Vec::new(),
        dynamic_container_repositories: Vec::new(),
        dynamic_container_image_resources: Vec::new(),
        extensions: Vec::new(),
        operations: None,
        built_architectures: Default::default(),
    }
}

/// When one resource in a multi-resource deployment fails, all in-progress resources should
/// be transitioned to a *Failed status with a DEPLOYMENT_INTERRUPTED error so the UI shows
/// accurate statuses instead of stale "Provisioning" or "Pending" indicators.
#[tokio::test]
async fn test_partial_failure_interrupts_in_progress_resources() {
    let _vault = test_vault_env().await;

    let stack = create_two_function_stack_one_fails("test-stack");
    let config = create_test_config("hash_v1", false);
    let state = create_initial_state(stack);

    // Run until provisioning fails
    let final_state = run_to_completion(state, config).await;

    assert_eq!(final_state.status, DeploymentStatus::ProvisioningFailed);

    let stack_state = final_state
        .stack_state
        .as_ref()
        .expect("stack_state should be set");

    // The resource that actually failed must have ProvisionFailed
    let failing = stack_state
        .resources
        .get("failing-fn")
        .expect("failing-fn should exist");
    assert_eq!(failing.status, alien_core::ResourceStatus::ProvisionFailed);
    // The real failure is NOT DeploymentInterrupted
    if let Some(err) = &failing.error {
        assert_ne!(
            err.code.as_str(),
            "DEPLOYMENT_INTERRUPTED",
            "failing-fn should have its real error, not DEPLOYMENT_INTERRUPTED"
        );
    }

    // The sibling resource must NOT be left in Provisioning or Pending
    let sibling = stack_state
        .resources
        .get("sibling-fn")
        .expect("sibling-fn should exist");
    assert!(
        matches!(
            sibling.status,
            alien_core::ResourceStatus::ProvisionFailed
                | alien_core::ResourceStatus::UpdateFailed
                | alien_core::ResourceStatus::Running
        ),
        "sibling-fn should be in a terminal status, got {:?}",
        sibling.status,
    );

    // If the sibling was interrupted (not already Running), it must have the DEPLOYMENT_INTERRUPTED error
    if sibling.status != alien_core::ResourceStatus::Running {
        let err = sibling
            .error
            .as_ref()
            .expect("interrupted resource should have an error");
        assert_eq!(
            err.code.as_str(),
            "DEPLOYMENT_INTERRUPTED",
            "interrupted resource should carry DEPLOYMENT_INTERRUPTED error code"
        );
    }
}

/// A resource that was in Pending (never started) when a sibling failed should:
/// - End up in ProvisionFailed with DEPLOYMENT_INTERRUPTED
/// - Have last_failed_state = None (it never had a controller)
/// - On retry, reset cleanly to Pending so it starts fresh
#[tokio::test]
async fn test_partial_failure_pending_resource_retries_from_pending() {
    let _vault = test_vault_env().await;

    // sibling-fn depends on failing-fn — it will be stuck in Pending when failing-fn fails
    let stack = create_two_function_stack_dependent_one_fails("test-stack");
    let config = create_test_config("hash_v1", false);
    let state = create_initial_state(stack.clone());

    // Run until live provisioning fails.
    let mut final_state = run_to_completion(state, config.clone()).await;
    assert_eq!(final_state.status, DeploymentStatus::ProvisioningFailed);

    let stack_state = final_state
        .stack_state
        .as_ref()
        .expect("stack_state should be set");

    // sibling-fn was never started — it must be interrupted
    let sibling = stack_state
        .resources
        .get("sibling-fn")
        .expect("sibling-fn should exist");
    assert_eq!(sibling.status, alien_core::ResourceStatus::ProvisionFailed);
    let err = sibling
        .error
        .as_ref()
        .expect("sibling-fn should have an error");
    assert_eq!(
        err.code.as_str(),
        "DEPLOYMENT_INTERRUPTED",
        "sibling-fn should carry DEPLOYMENT_INTERRUPTED"
    );
    // last_failed_state should be None since no controller was ever initialized
    assert!(
        sibling.last_failed_state.is_none(),
        "Pending resource should have no last_failed_state"
    );

    // Request retry — failing-fn should get a new chance too, but since it still has
    // SIMULATE_PERSISTENT_FAILURE it will fail again.  More importantly, sibling-fn
    // must correctly reset to Pending so it can start provisioning.
    request_retry(&mut final_state);
    let after_retry =
        run_until_status(final_state, config, &[DeploymentStatus::ProvisioningFailed]).await;

    assert_eq!(after_retry.status, DeploymentStatus::ProvisioningFailed);

    // sibling-fn should again be ProvisionFailed (either re-interrupted or actually tried),
    // not stuck in a corrupted state
    let stack_state_after = after_retry
        .stack_state
        .as_ref()
        .expect("stack_state should be set");
    let sibling_after = stack_state_after
        .resources
        .get("sibling-fn")
        .expect("sibling-fn should still exist");
    assert!(
        matches!(
            sibling_after.status,
            alien_core::ResourceStatus::ProvisionFailed | alien_core::ResourceStatus::Running
        ),
        "sibling-fn should be in a terminal status after retry, got {:?}",
        sibling_after.status,
    );
}

fn add_live_worker(stack: &mut Stack, worker: Worker) {
    stack.resources.insert(
        worker.id.clone(),
        ResourceEntry {
            config: alien_core::Resource::new(worker),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        },
    );
}

fn image_worker(id: &str, image: &str, memory_mb: u32) -> Worker {
    Worker::new(id.to_string())
        .code(WorkerCode::Image {
            image: image.to_string(),
        })
        .memory_mb(memory_mb)
        .permissions("default".to_string())
        .build()
}

/// A sibling interrupted mid-create keeps the IDs its create recorded. When the corrective
/// release also changes that sibling, the update deletes what the interrupted create made,
/// against the config it was created with, before creating it again.
#[tokio::test]
async fn interrupted_sibling_with_changed_config_is_deleted_before_it_is_recreated() {
    let _vault = test_vault_env().await;
    let config = create_test_config("hash_v1", false);
    let mut state = run_to_completion(
        create_initial_state(create_test_stack("test-stack", "base-fn")),
        config.clone(),
    )
    .await;
    assert_eq!(state.status, DeploymentStatus::Running);

    // Release 2 adds a worker that fails at once (the test controller rejects more than
    // 4096 MB, without retries) and a sibling whose create is still in flight then.
    let mut stack_v2 = create_test_stack("test-stack", "base-fn");
    add_live_worker(&mut stack_v2, image_worker("rejected-fn", "test:v2", 5120));
    add_live_worker(
        &mut stack_v2,
        image_worker("interrupted-sibling-fn", "test:v2", 1024),
    );
    start_update(&mut state, release_of("rel_v2", stack_v2));
    let mut state = run_to_completion(state, config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::UpdateFailed);

    let sibling = &state.stack_state.as_ref().unwrap().resources["interrupted-sibling-fn"];
    assert_eq!(sibling.status, alien_core::ResourceStatus::ProvisionFailed);
    assert_eq!(
        sibling.error.as_ref().map(|error| error.code.as_str()),
        Some("DEPLOYMENT_INTERRUPTED")
    );
    assert!(
        sibling.internal_state.is_some() && sibling.last_failed_state.is_some(),
        "the interrupted create keeps its controller state"
    );
    let sibling_identifier = "test:worker:interrupted-sibling-fn";
    assert!(alien_infra::test_worker_deletes_issued(sibling_identifier).is_empty());

    // Release 3 fixes the failing worker and changes the interrupted sibling.
    let mut stack_v3 = create_test_stack("test-stack", "base-fn");
    add_live_worker(&mut stack_v3, image_worker("rejected-fn", "test:v3", 1024));
    add_live_worker(
        &mut stack_v3,
        image_worker("interrupted-sibling-fn", "test:v3", 1024),
    );
    start_update(&mut state, release_of("rel_v3", stack_v3));
    let state = run_to_completion(state, config).await;
    assert_eq!(state.status, DeploymentStatus::Running);

    let deletes = alien_infra::test_worker_deletes_issued(sibling_identifier);
    assert_eq!(deletes.len(), 1, "the interrupted create is deleted once");
    assert_eq!(
        deletes[0].code,
        WorkerCode::Image {
            image: "test:v2".to_string()
        },
        "the delete runs against the config the sibling was created with"
    );
    assert_eq!(
        deployed_worker_image(&state, "interrupted-sibling-fn"),
        "test:v3"
    );
    assert_eq!(deployed_worker_image(&state, "rejected-fn"), "test:v3");
    // The rejected worker failed before its create recorded anything, so it had nothing to
    // delete remotely.
    assert!(alien_infra::test_worker_deletes_issued("test:worker:rejected-fn").is_empty());
}

/// An injected environment variable changes after the worker's create deployed its code.
/// Provisioning does not report the deployment Running on the old config: the create finishes,
/// the worker is updated to the new config, and only then is the release promoted.
#[tokio::test]
async fn config_change_during_provisioning_is_applied_before_the_deployment_is_running() {
    let _vault = test_vault_env().await;
    let worker_id = "mid-provisioning-change-fn";
    let worker_identifier = "test:worker:mid-provisioning-change-fn";
    let mut stack = create_test_stack("test-stack", "base-fn");
    add_live_worker(&mut stack, image_worker(worker_id, "test:v1", 1024));

    let with_variable = |value: &str, hash: &str| {
        let mut config = create_test_config(hash, false);
        config
            .environment_variables
            .variables
            .push(EnvironmentVariable {
                name: "MID_PROVISIONING_VALUE".to_string(),
                value: value.to_string(),
                var_type: EnvironmentVariableType::Plain,
                target_resources: Some(vec![worker_id.to_string()]),
            });
        config
    };
    let deployed_values = || {
        alien_infra::test_worker_configs_deployed(worker_identifier)
            .iter()
            .map(|config| config.environment.get("MID_PROVISIONING_VALUE").cloned())
            .collect::<Vec<_>>()
    };

    // Step with the first value until the worker's create has deployed it.
    let first = with_variable("first", "hash_first");
    let mut state = create_initial_state(stack);
    for _ in 0..MAX_STEPS {
        if !deployed_values().is_empty() {
            break;
        }
        state = crate::support::step(state, first.clone(), ClientConfig::Test, None)
            .await
            .expect("step should succeed")
            .state;
    }
    assert_eq!(deployed_values(), vec![Some("first".to_string())]);
    assert_eq!(state.status, DeploymentStatus::Provisioning);
    assert_eq!(
        state.stack_state.as_ref().unwrap().resources[worker_id].status,
        alien_core::ResourceStatus::Provisioning
    );

    let second = with_variable("second", "hash_second");
    let state = run_to_completion(state, second).await;

    assert_eq!(state.status, DeploymentStatus::Running);
    assert_eq!(
        deployed_values(),
        vec![Some("first".to_string()), Some("second".to_string())],
        "the worker is updated to the value that arrived mid-create"
    );
    let worker = &state.stack_state.as_ref().unwrap().resources[worker_id];
    assert_eq!(worker.status, alien_core::ResourceStatus::Running);
    assert_eq!(
        worker
            .config
            .downcast_ref::<Worker>()
            .expect("worker config")
            .environment
            .get("MID_PROVISIONING_VALUE")
            .map(String::as_str),
        Some("second")
    );
    assert_eq!(
        state
            .current_release
            .as_ref()
            .unwrap()
            .release_id
            .as_deref(),
        Some("rel_v1")
    );
}

/// A runtime retry does not resume a failed create whose config changed since it failed: that
/// would finish the create with a mix of both configs and never delete what the failed one
/// made. The retry leaves it failed, and the executor deletes it against the config it was
/// created with before creating it with the new one.
#[tokio::test]
async fn provisioning_retry_replaces_a_failed_create_whose_config_changed() {
    let _vault = test_vault_env().await;
    let worker_id = "retry-changed-fn";
    let worker_identifier = "test:worker:retry-changed-fn";
    let mut stack = create_test_stack("test-stack", "base-fn");
    add_live_worker(&mut stack, image_worker(worker_id, "test:v1", 1024));

    // The first attempt injects a variable that makes the worker's create fail right after
    // it recorded the worker.
    let mut failing_config = create_test_config("hash_v1", false);
    failing_config
        .environment_variables
        .variables
        .push(EnvironmentVariable {
            name: "SIMULATE_CREATE_WORKER_FAILURE".to_string(),
            value: "true".to_string(),
            var_type: EnvironmentVariableType::Plain,
            target_resources: Some(vec![worker_id.to_string()]),
        });
    let mut state = run_to_completion(create_initial_state(stack), failing_config).await;
    assert_eq!(state.status, DeploymentStatus::ProvisioningFailed);
    let failed = &state.stack_state.as_ref().unwrap().resources[worker_id];
    assert_eq!(failed.status, alien_core::ResourceStatus::ProvisionFailed);
    assert!(failed.internal_state.is_some() && failed.last_failed_state.is_some());
    assert!(alien_infra::test_worker_deletes_issued(worker_identifier).is_empty());

    // The retry runs with the variable gone.
    let fixed_config = create_test_config("hash_v2", false);
    request_retry(&mut state);
    let state = crate::support::step(state, fixed_config.clone(), ClientConfig::Test, None)
        .await
        .expect("the retry step should succeed")
        .state;
    assert_eq!(state.status, DeploymentStatus::Provisioning);
    assert_eq!(
        state.stack_state.as_ref().unwrap().resources[worker_id].status,
        alien_core::ResourceStatus::ProvisionFailed,
        "the retry leaves the changed create to the planner"
    );
    let state = run_to_completion(state, fixed_config).await;
    assert_eq!(state.status, DeploymentStatus::Running);

    let deletes = alien_infra::test_worker_deletes_issued(worker_identifier);
    assert_eq!(deletes.len(), 1, "the failed create is deleted once");
    assert_eq!(
        deletes[0]
            .environment
            .get("SIMULATE_CREATE_WORKER_FAILURE")
            .map(String::as_str),
        Some("true"),
        "the delete runs against the config the worker was created with"
    );
    let worker = &state.stack_state.as_ref().unwrap().resources[worker_id];
    assert_eq!(worker.status, alien_core::ResourceStatus::Running);
    let deployed = worker
        .config
        .downcast_ref::<Worker>()
        .expect("worker config");
    assert!(!deployed
        .environment
        .contains_key("SIMULATE_CREATE_WORKER_FAILURE"));
}

/// A Running deployment with this Frozen store failed mid-update at `updateConfig`, its
/// config unchanged, and the deployment in RefreshFailed.
async fn store_failed_mid_update(store_id: &str) -> (DeploymentState, DeploymentConfig) {
    let config = create_test_config("hash_v1", false);
    let mut state = run_to_completion(
        create_initial_state(create_test_stack_with_storage(
            "retry-stack",
            store_id,
            "retry-fn",
        )),
        config.clone(),
    )
    .await;
    assert_eq!(state.status, DeploymentStatus::Running);
    let store = state
        .stack_state
        .as_mut()
        .unwrap()
        .resources
        .get_mut(store_id)
        .unwrap();
    let mut checkpoint = store.internal_state.clone().expect("store controller");
    checkpoint["state"] = serde_json::json!("updateConfig");
    store.status = alien_core::ResourceStatus::UpdateFailed;
    store.internal_state = Some(checkpoint.clone());
    store.last_failed_state = Some(checkpoint);
    state.status = DeploymentStatus::RefreshFailed;
    (state, config)
}

/// A retry resumes a failed setup-owned resource whose config is unchanged at the exact step
/// it failed in, with runtime credentials, as the retry always did. Recovering resources
/// stuck mid-update depends on resuming that step, not restarting the update.
#[tokio::test]
async fn running_retry_resumes_an_unchanged_setup_owned_failure_at_its_saved_step() {
    let _vault = test_vault_env().await;
    let store_id = "retry-frozen-store";
    let (mut state, config) = store_failed_mid_update(store_id).await;

    request_retry(&mut state);
    let retried = crate::support::step(state, config.clone(), ClientConfig::Test, None)
        .await
        .expect("the retry step should succeed")
        .state;
    assert_eq!(retried.status, DeploymentStatus::Running);
    assert!(retried.error.is_none());
    let store = &retried.stack_state.as_ref().unwrap().resources[store_id];
    assert_eq!(store.status, alien_core::ResourceStatus::Updating);
    assert_eq!(
        store.internal_state.as_ref().unwrap()["state"],
        "updateConfig",
        "the retry resumes the saved step, not UpdateStart"
    );
    assert!(store.last_failed_state.is_none());
}

/// A running deployment only refreshes, so a failure the retry cannot resume would stay failed
/// without a word. The retry is refused instead, naming each resource and what it needs, and
/// nothing is resumed.
#[tokio::test]
async fn running_retry_refuses_failures_whose_config_changed_and_names_them() {
    let _vault = test_vault_env().await;
    let store_id = "retry-changed-store";
    let (mut state, config) = store_failed_mid_update(store_id).await;
    let resources = &mut state.stack_state.as_mut().unwrap().resources;
    resources.get_mut(store_id).unwrap().config =
        alien_core::Resource::new(Storage::new(store_id.to_string()).versioning(true).build());
    let worker = resources.get_mut("retry-fn").unwrap();
    let mut old = worker.config.downcast_ref::<Worker>().unwrap().clone();
    old.code = WorkerCode::Image {
        image: "test:older".to_string(),
    };
    worker.config = alien_core::Resource::new(old);
    let mut checkpoint = worker.internal_state.clone().unwrap();
    checkpoint["state"] = serde_json::json!("updateCodePolling");
    worker.status = alien_core::ResourceStatus::UpdateFailed;
    worker.internal_state = Some(checkpoint.clone());
    worker.last_failed_state = Some(checkpoint);
    let before = state.stack_state.clone();

    request_retry(&mut state);
    let refused = crate::support::step(state, config, ClientConfig::Test, None)
        .await
        .expect("the retry step should succeed")
        .state;
    assert_eq!(refused.status, DeploymentStatus::RefreshFailed);
    assert!(!refused.retry_requested);
    let error = refused.error.expect("the refusal is reported");
    assert_eq!(error.code, "RETRY_CANNOT_RESUME");
    assert!(
        error.message.contains(&format!("'{store_id}'")) && error.message.contains("rerun setup"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("'retry-fn'") && error.message.contains("deploy an update"),
        "{}",
        error.message
    );
    assert_eq!(
        serde_json::to_value(&refused.stack_state).unwrap(),
        serde_json::to_value(&before).unwrap(),
        "nothing is resumed"
    );
}

/// An update whose replace delete is denied fails with the denial named and nothing deleted
/// or created. Once the permission is granted, the user's retry completes the replace.
#[tokio::test]
async fn update_retry_completes_a_replace_once_its_delete_is_allowed() {
    let _vault = test_vault_env().await;
    let config = create_test_config("hash_v1", false);
    let worker_id = "denied-replace-fn";
    let identifier = "test:worker:denied-replace-fn";
    let mut state = run_to_completion(
        create_initial_state(create_test_stack("test-stack", "base-fn")),
        config.clone(),
    )
    .await;
    assert_eq!(state.status, DeploymentStatus::Running);

    // Release 2 adds a worker whose create fails after it recorded the worker.
    let mut stack_v2 = create_test_stack("test-stack", "base-fn");
    let mut failing = image_worker(worker_id, "test:v2", 1024);
    failing.environment.insert(
        "SIMULATE_CREATE_WORKER_FAILURE".to_string(),
        "true".to_string(),
    );
    add_live_worker(&mut stack_v2, failing);
    start_update(&mut state, release_of("rel_v2", stack_v2));
    let mut state = run_to_completion(state, config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::UpdateFailed);

    // Release 3 fixes it, but this role may not delete the half-created worker.
    alien_infra::deny_test_worker_deletes(identifier);
    let mut stack_v3 = create_test_stack("test-stack", "base-fn");
    add_live_worker(&mut stack_v3, image_worker(worker_id, "test:v3", 1024));
    start_update(&mut state, release_of("rel_v3", stack_v3));
    let mut state = run_to_completion(state, config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::UpdateFailed);
    let worker = &state.stack_state.as_ref().unwrap().resources[worker_id];
    assert_eq!(worker.status, alien_core::ResourceStatus::ProvisionFailed);
    assert_eq!(
        worker.error.as_ref().map(|error| error.code.as_str()),
        Some("REPLACE_DELETE_DENIED")
    );
    assert!(alien_infra::test_worker_deletes_issued(identifier).is_empty());
    assert_eq!(alien_infra::test_worker_deletes_denied(identifier), 1);

    assert_eq!(alien_infra::allow_test_worker_deletes(identifier), 1);
    request_retry(&mut state);
    let state = crate::support::step(state, config.clone(), ClientConfig::Test, None)
        .await
        .expect("the retry step should succeed")
        .state;
    assert_eq!(state.status, DeploymentStatus::UpdatePending);
    let state = run_to_completion(state, config).await;
    assert_eq!(
        state.status,
        DeploymentStatus::Running,
        "{:?}",
        state.stack_state.as_ref().unwrap().resources[worker_id]
    );
    let deletes = alien_infra::test_worker_deletes_issued(identifier);
    assert_eq!(deletes.len(), 1, "the half-created worker is deleted once");
    assert_eq!(deployed_worker_image(&state, worker_id), "test:v3");
}

/// A setup rerun with a corrected release does not resume the old create checkpoint of a
/// setup-owned store whose create failed after recording its bucket. A store holds data, so
/// it is not deleted to be replaced either: setup creates it again in place with the new
/// config.
#[tokio::test]
async fn setup_retry_creates_a_failed_setup_owned_store_again_with_the_new_config() {
    let _vault = test_vault_env().await;
    let config = create_test_config("hash_v1", false);
    let store_id = "setup-replaced-store";
    let stack_with_store = |storage: Storage| {
        let mut stack = create_test_stack("test-stack", "base-fn");
        stack.resources.insert(
            store_id.to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(storage),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
        stack
    };

    let failing_store = Storage::new(store_id.to_string())
        .cors_allowed_origins(vec![
            alien_infra::SIMULATE_STORAGE_CREATE_FAILURE_ORIGIN.to_string()
        ])
        .build();
    let state = create_initial_state(stack_with_store(failing_store));
    let mut state = run_until_status(
        state,
        config.clone(),
        &[DeploymentStatus::InitialSetupFailed],
    )
    .await;
    let failed = &state.stack_state.as_ref().unwrap().resources[store_id];
    assert_eq!(failed.status, alien_core::ResourceStatus::ProvisionFailed);
    assert!(failed.internal_state.is_some() && failed.last_failed_state.is_some());
    assert!(alien_infra::test_storage_deletes_issued(store_id).is_empty());

    // Rerun setup with the corrected release: prepare it as the setup CLIs do, then retry.
    let fixed_store = Storage::new(store_id.to_string()).versioning(true).build();
    let stack_v2 = stack_with_store(fixed_store.clone());
    state.runtime_metadata = Some(
        alien_deployment::prepare_direct_setup_update(
            stack_v2.clone(),
            state.stack_state.as_ref().unwrap(),
            &config,
            &ClientConfig::Test,
            state.runtime_metadata.as_ref().unwrap(),
        )
        .await
        .expect("setup update should prepare"),
    );
    state.target_release = Some(release_of("rel_v2", stack_v2));
    request_retry(&mut state);
    let state = crate::support::step(state, config.clone(), ClientConfig::Test, None)
        .await
        .expect("the retry step should succeed")
        .state;
    assert_eq!(state.status, DeploymentStatus::InitialSetup);
    let store = &state.stack_state.as_ref().unwrap().resources[store_id];
    assert_eq!(
        store.status,
        alien_core::ResourceStatus::ProvisionFailed,
        "the retry leaves the changed create to the setup executor"
    );
    let state = run_to_completion(state, config).await;
    assert_eq!(
        state.status,
        DeploymentStatus::Running,
        "{:?}",
        state.stack_state.as_ref().unwrap().resources[store_id]
    );

    assert!(
        alien_infra::test_storage_deletes_issued(store_id).is_empty(),
        "a data-holding store is never deleted to be replaced"
    );
    let store = &state.stack_state.as_ref().unwrap().resources[store_id];
    assert_eq!(store.status, alien_core::ResourceStatus::Running);
    assert_eq!(store.config, alien_core::Resource::new(fixed_store));
}

/// Dispatcher terminal sanity

#[tokio::test]
async fn test_deleted_is_noop() {
    let _vault = test_vault_env().await;

    let stack = create_test_stack("test-stack", "test-function");
    let config = create_test_config("hash_v1", false);
    let mut state = create_initial_state(stack.clone());

    // Construct Deleted directly. The normal step loop intentionally parks at
    // TeardownRequired so a setup-authority caller can delete setup-owned
    // resources separately.
    state = run_to_completion(state, config.clone()).await;
    state.status = DeploymentStatus::Deleted;
    assert_eq!(state.status, DeploymentStatus::Deleted);

    // Set target_release for the step call (required even for Deleted state)
    state.target_release = Some(ReleaseInfo {
        release_id: Some("rel_v1".to_string()),
        version: Some("1.0.0".to_string()),
        description: None,
        stack,
        signed: None,
        signer_lists: Vec::new(),
    });

    // Call step on Deleted
    let result = crate::support::step(state.clone(), config, ClientConfig::Test, None)
        .await
        .expect("Step should succeed");

    // Assert state unchanged
    assert_eq!(result.state.status, DeploymentStatus::Deleted);
    assert!(!result.update_heartbeat, "should not heartbeat on Deleted");
}

/// F) Live gating flow tests

/// A deployer-provided boolean gate input with a declared default of true.
fn boolean_gate_input(
    id: &str,
    label: &str,
    description: &str,
) -> alien_core::StackInputDefinition {
    alien_core::StackInputDefinition::deployer_boolean(id, label, description, Some(true))
}

/// A stack whose live storage is gated on a deployer boolean with a declared
/// default of true.
fn create_live_gated_stack(stack_id: &str, store_id: &str, function_id: &str) -> Stack {
    let mut stack = create_test_stack(stack_id, function_id);
    stack.resources.insert(
        store_id.to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(Storage::new(store_id.to_string()).build()),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: Some("storeEnabled".to_string()),
        },
    );
    stack.inputs = vec![boolean_gate_input(
        "storeEnabled",
        "Enable the store",
        "Whether to run the store.",
    )];
    stack
}

fn config_with_store_enabled(enabled: bool) -> DeploymentConfig {
    let mut config = create_test_config("hash_v1", false);
    config.input_values = HashMap::from([("storeEnabled".to_string(), serde_json::json!(enabled))]);
    config
}

fn release_of(release_id: &str, stack: Stack) -> ReleaseInfo {
    ReleaseInfo {
        release_id: Some(release_id.to_string()),
        version: Some("1.0.0".to_string()),
        description: None,
        stack,
        signed: None,
        signer_lists: Vec::new(),
    }
}

/// The full live-gate cycle through the real state machine: default creates
/// the store, a false answer on an update deprovisions it AND lets the
/// deployment converge back to Running (the Deleted entry is pruned), and a
/// true answer on a later update recreates it.
#[tokio::test]
async fn live_gate_flip_deprovisions_and_reprovisions_across_updates() {
    let _vault = test_vault_env().await;

    let stack = create_live_gated_stack("gated-stack", "cache", "test-function");
    let config = create_test_config("hash_v1", false);
    let mut state = create_initial_state(stack.clone());

    // No answer given: the declared default (true) creates the store.
    state = run_to_completion(state, config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert!(state
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .contains_key("cache"));

    // The deployer answers false on an update: the store is deprovisioned
    // and its Deleted entry leaves the state, so the stack computes Running.
    start_update(&mut state, release_of("rel_v2", stack.clone()));
    state = run_to_completion(state, config_with_store_enabled(false)).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert!(!state
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .contains_key("cache"));

    // Back to true on the next update: the store is recreated.
    start_update(&mut state, release_of("rel_v3", stack));
    state = run_to_completion(state, config_with_store_enabled(true)).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    let store = state
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .get("cache")
        .expect("an accepted gate must recreate the store");
    assert_eq!(store.status, alien_core::ResourceStatus::Running);
}

/// The same live-gate flip, but an ungated worker links the gated store — the shape the
/// link scrub allows. The consumer's recorded dependency makes the executor defer the
/// store's deletion for a step, so the update must stay open until the store is actually
/// gone rather than finishing on the step that scrubs the link.
#[tokio::test]
async fn declining_a_linked_gate_deprovisions_the_store_before_the_update_completes() {
    let _vault = test_vault_env().await;

    let stack = create_live_gated_stack_with_linking_worker("linked-gate-stack", "cache", "api");
    let config = create_test_config("hash_v1", false);
    let mut state = create_initial_state(stack.clone());

    // The declared default is true, so both the store and its consumer come up.
    state = run_to_completion(state, config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert!(state
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .contains_key("cache"));

    // Declining takes the store away and scrubs the link. The worker survives.
    start_update(&mut state, release_of("rel_v2", stack));
    state = run_to_completion(state, config_with_store_enabled(false)).await;

    assert_eq!(state.status, DeploymentStatus::Running);
    let resources = &state.stack_state.as_ref().unwrap().resources;
    assert!(
        !resources.contains_key("cache"),
        "the declined store must be deprovisioned, got {:?}",
        resources
            .iter()
            .map(|(id, r)| format!("{id}={:?}", r.status))
            .collect::<Vec<_>>()
    );
    let worker = resources
        .get("api")
        .expect("the ungated worker must outlive the store it linked");
    assert_eq!(worker.status, alien_core::ResourceStatus::Running);
    let links = alien_core::links_of(&worker.config);
    assert!(
        !links.iter().any(|link| link.id == "cache"),
        "the link must leave with the resource, got {links:?}"
    );
}

/// A live gated store with an ungated worker linking it.
fn create_live_gated_stack_with_linking_worker(
    stack_id: &str,
    store_id: &str,
    function_id: &str,
) -> Stack {
    let store = Storage::new(store_id.to_string()).build();
    let function = Worker::new(function_id.to_string())
        .code(WorkerCode::Image {
            image: "test:latest".to_string(),
        })
        .permissions("default".to_string())
        .link(&store)
        .build();

    let mut stack = create_test_stack(stack_id, function_id);
    stack.resources.insert(
        function_id.to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(function),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        },
    );
    stack.resources.insert(
        store_id.to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(store),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: Some("storeEnabled".to_string()),
        },
    );
    stack.inputs = vec![boolean_gate_input(
        "storeEnabled",
        "Enable the store",
        "Whether to run the store.",
    )];
    stack
}

/// A frozen gate is answered once: the answer recorded at creation refuses
/// every later conflicting input value.
#[tokio::test]
async fn a_frozen_gate_answer_is_fixed_for_the_deployment_lifetime() {
    let _vault = test_vault_env().await;

    // A frozen store gated with a declared default of true.
    let mut stack = create_test_stack("fixed-stack", "test-function");
    stack.resources.insert(
        "archive".to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(Storage::new("archive".to_string()).build()),
            lifecycle: ResourceLifecycle::Frozen,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: Some("archiveEnabled".to_string()),
        },
    );
    stack.inputs = vec![boolean_gate_input(
        "archiveEnabled",
        "Enable the archive",
        "Whether to create the archive store.",
    )];

    fn config_with_archive_enabled(enabled: bool) -> DeploymentConfig {
        let mut config = create_test_config("hash_v1", false);
        config.input_values =
            HashMap::from([("archiveEnabled".to_string(), serde_json::json!(enabled))]);
        config
    }

    let mut state = create_initial_state(stack.clone());
    state = run_to_completion(state, config_with_archive_enabled(true)).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert_eq!(
        state
            .runtime_metadata
            .as_ref()
            .and_then(|metadata| metadata.persisted_gate_answers.get("archiveEnabled")),
        Some(&true),
        "the answer is recorded at creation"
    );

    // A conflicting answer on an update is refused, not applied.
    start_update(&mut state, release_of("rel_v2", stack.clone()));
    let error = crate::support::step(
        state.clone(),
        config_with_archive_enabled(false),
        ClientConfig::Test,
        None,
    )
    .await
    .expect_err("a flipped frozen answer must refuse the update");
    assert_eq!(error.code, "FROZEN_GATE_ANSWER_CHANGED");

    // The same answer passes and the update completes.
    let mut state_matching = state.clone();
    state_matching = run_to_completion(state_matching, config_with_archive_enabled(true)).await;
    assert_eq!(state_matching.status, DeploymentStatus::Running);
}

/// The split-strip ordering guarantee on compute: declining a live worker on
/// an update removes the workload but keeps its derived baseline — the
/// profile-derived service account stays in the prepared stack, so the
/// frozen-compatibility check never fires and a later acceptance recreates
/// the worker.
#[tokio::test]
async fn a_declined_live_worker_keeps_its_derived_baseline_across_updates() {
    let _vault = test_vault_env().await;

    let mut stack = create_test_stack("gated-stack", "proxy");
    stack
        .resources
        .get_mut("proxy")
        .expect("worker entry")
        .enabled_when = Some("proxyEnabled".to_string());
    stack.inputs = vec![boolean_gate_input(
        "proxyEnabled",
        "Enable the proxy",
        "Whether to run the proxy worker.",
    )];

    fn config_with_proxy_enabled(enabled: bool) -> DeploymentConfig {
        let mut config = create_test_config("hash_v1", false);
        config.input_values =
            HashMap::from([("proxyEnabled".to_string(), serde_json::json!(enabled))]);
        config
    }

    fn prepared_stack_of(state: &DeploymentState) -> &Stack {
        state
            .runtime_metadata
            .as_ref()
            .and_then(|metadata| metadata.prepared_stack.as_ref())
            .expect("a completed deployment stores its prepared stack")
    }

    let mut state = create_initial_state(stack.clone());

    // Accepted (default true): the worker runs and the mutations derived its
    // service account into the prepared stack.
    state = run_to_completion(state, config_with_proxy_enabled(true)).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert!(state
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .contains_key("proxy"));
    assert!(
        prepared_stack_of(&state)
            .resources
            .contains_key("default-sa"),
        "the profile-derived service account belongs to the prepared stack: {:?}",
        prepared_stack_of(&state)
            .resources
            .keys()
            .collect::<Vec<_>>()
    );

    // Declined on an update: the worker is deprovisioned, the deployment
    // converges, and the derived service account is still in the prepared
    // stack — the mutations saw the declined worker, only the executor's
    // desired set lost it.
    start_update(&mut state, release_of("rel_v2", stack.clone()));
    state = run_to_completion(state, config_with_proxy_enabled(false)).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert!(!state
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .contains_key("proxy"));
    assert!(
        prepared_stack_of(&state)
            .resources
            .contains_key("default-sa"),
        "declining the worker must not strip its derived baseline: {:?}",
        prepared_stack_of(&state)
            .resources
            .keys()
            .collect::<Vec<_>>()
    );
    assert!(
        !prepared_stack_of(&state).resources.contains_key("proxy"),
        "the declined worker itself leaves the prepared stack"
    );

    // Accepted again: the worker comes back without any compatibility
    // refusal, because nothing derived ever changed.
    start_update(&mut state, release_of("rel_v3", stack));
    state = run_to_completion(state, config_with_proxy_enabled(true)).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    let proxy = state
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .get("proxy")
        .expect("an accepted gate must recreate the worker");
    assert_eq!(proxy.status, alien_core::ResourceStatus::Running);
}

/// A setup import that omitted a gated frozen resource: the runner must not
/// create the resource the deployer declined, while the delivered sibling
/// and the live function still deploy.
#[tokio::test]
async fn a_declined_gated_import_is_not_created_by_the_runner() {
    let _vault = test_vault_env().await;

    let mut stack = create_test_stack_with_storage("test-stack", "assets", "test-function");
    stack.resources.insert(
        "analytics".to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(Storage::new("analytics".to_string()).build()),
            lifecycle: ResourceLifecycle::Frozen,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: Some("analyticsEnabled".to_string()),
        },
    );
    stack.inputs = vec![boolean_gate_input(
        "analyticsEnabled",
        "Enable analytics",
        "Whether to create the analytics store.",
    )];

    // The import delivered only the ungated frozen storage; the gated one is
    // absent, which IS the deployer's answer.
    let mut imported_assets = alien_core::StackResourceState::new_pending(
        "storage".to_string(),
        alien_core::Resource::new(Storage::new("assets".to_string()).build()),
        Some(ResourceLifecycle::Frozen),
        Vec::new(),
    );
    imported_assets.status = alien_core::ResourceStatus::Running;
    // Importers always serialize the controller into the state. Running without one
    // means adopted from a binding, which this resource is not.
    imported_assets.internal_state = Some(serde_json::json!({
        "type": "TestStorageController",
        "_controllerStateVersion": 1,
        "state": "ready",
        "bucketName": "test-assets",
    }));
    let mut imported_state = StackState::new(Platform::Test);
    imported_state
        .resources
        .insert("assets".to_string(), imported_assets);

    let config = create_test_config("hash_v1", false);
    let mut state = create_initial_state(stack);
    state.stack_state = Some(imported_state);

    state = run_to_completion(state, config).await;
    assert_eq!(state.status, DeploymentStatus::Running);

    let resources = &state.stack_state.as_ref().unwrap().resources;
    assert!(
        !resources.contains_key("analytics"),
        "the runner must not create the gated resource the import omitted"
    );
    assert!(resources.contains_key("assets"));
    assert!(resources.contains_key("test-function"));
}

/// A release that introduces a gated frozen resource must fail the update
/// loudly, not drop the resource and report success.
///
/// Frozen resources are setup-owned: only a setup run creates them. The gate
/// has therefore never been answered, and the decline strip must leave the
/// resource alone so the frozen-compatibility check can say what the operator
/// needs to hear — rerun setup. Silently stripping it would converge a
/// deployment that is missing the release's new resource, with nothing said.
#[tokio::test]
async fn an_update_introducing_a_gated_frozen_resource_refuses_instead_of_dropping_it() {
    // The settled release has no gated resource at all, so nothing was ever
    // asked and nothing was recorded.
    let settled_stack = create_test_stack("gate-refusal-stack", "test-function");

    let mut target_stack = create_test_stack("gate-refusal-stack", "test-function");
    target_stack.inputs = vec![alien_core::StackInputDefinition::deployer_boolean(
        "archiveEnabled",
        "Enable the archive",
        "Whether to create the archive store.",
        Some(true),
    )];
    target_stack.resources.insert(
        "archive".to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(Storage::new("archive".to_string()).build()),
            lifecycle: ResourceLifecycle::Frozen,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: Some("archiveEnabled".to_string()),
        },
    );

    let state = DeploymentState {
        status: DeploymentStatus::UpdatePending,
        platform: Platform::Test,
        current_release: Some(ReleaseInfo {
            release_id: Some("rel_v1".to_string()),
            version: Some("1.0.0".to_string()),
            description: None,
            stack: settled_stack.clone(),
            signed: None,
            signer_lists: Vec::new(),
        }),
        target_release: Some(ReleaseInfo {
            release_id: Some("rel_v2".to_string()),
            version: Some("2.0.0".to_string()),
            description: None,
            stack: target_stack,
            signed: None,
            signer_lists: Vec::new(),
        }),
        stack_state: Some(StackState::new(Platform::Test)),
        error: None,
        environment_info: None,
        runtime_metadata: Some(RuntimeMetadata {
            prepared_stack: Some(settled_stack),
            ..Default::default()
        }),
        retry_requested: false,
        protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
    };

    let error = crate::support::step(
        state,
        create_test_config("hash_v1", false),
        ClientConfig::Test,
        None,
    )
    .await
    .expect_err("adding a frozen resource must refuse until setup runs again");
    let rendered = format!("{error:?}");
    assert!(
        rendered.contains("archive"),
        "the refusal should name the resource that needs setup: {rendered}"
    );
}

fn database_password_input() -> alien_core::StackInputDefinition {
    alien_core::StackInputDefinition {
        id: "databasePassword".to_string(),
        kind: alien_core::StackInputKind::Secret,
        when: None,
        provided_by: vec![alien_core::StackInputProvider::Deployer],
        required: true,
        label: "Database password".to_string(),
        description: "Password of the customer's database".to_string(),
        placeholder: None,
        default: None,
        platforms: None,
        validation: None,
        generate: None,
        env: vec![alien_core::StackInputEnvironmentMapping {
            name: "DATABASE_PASSWORD".to_string(),
            target_resources: None,
            var_type: None,
        }],
    }
}

fn worker_environment(state: &DeploymentState, worker_id: &str) -> HashMap<String, String> {
    state.stack_state.as_ref().unwrap().resources[worker_id]
        .config
        .downcast_ref::<Worker>()
        .unwrap()
        .environment
        .clone()
}

fn deployer_reports(state: &DeploymentState) -> Vec<alien_core::DeployerSecretReport> {
    state
        .runtime_metadata
        .as_ref()
        .unwrap()
        .deployer_secrets
        .clone()
}

#[tokio::test]
async fn imported_initial_deployment_resumes_after_waiting_for_secrets() {
    let vault_env = test_vault_env().await;
    let mut stack = create_test_stack_with_storage("test-stack", "archive", "worker");
    stack.inputs = vec![database_password_input()];
    let config = create_test_config("initial-env", false);
    let mut blocked = run_until_status(
        create_initial_state(stack),
        config.clone(),
        &[DeploymentStatus::WaitingForSecrets],
    )
    .await;
    // Automatic setup registration records the imported release before its
    // workloads settle. This is initial provisioning, with no prepared update.
    let release = blocked.target_release.clone().unwrap();
    blocked.current_release = Some(release.clone());
    let metadata = blocked.runtime_metadata.as_mut().unwrap();
    metadata.automatic_setup = true;
    metadata.initial_setup_authority = alien_core::InitialSetupAuthority::DirectSetup;
    assert!(metadata.pending_prepared_stack.is_none());
    let frozen = blocked.stack_state.as_ref().unwrap().resources["archive"].clone();
    assert_eq!(
        deployer_reports(&blocked)[0].status,
        alien_core::DeployerSecretStatus::Missing
    );

    vault_env
        .customer_vault()
        .set_secret("database-password", "customer-only-value")
        .await
        .unwrap();
    age_secret_check(&mut blocked);
    let checkpoint = serde_json::from_value(serde_json::to_value(&blocked).unwrap()).unwrap();
    let running = run_to_completion(checkpoint, config).await;
    assert_eq!(running.status, DeploymentStatus::Running);
    assert_eq!(running.current_release, Some(release));
    assert!(running.target_release.is_none());
    assert!(running
        .runtime_metadata
        .as_ref()
        .unwrap()
        .pending_prepared_stack
        .is_none());
    assert_eq!(
        running.stack_state.as_ref().unwrap().resources["worker"].status,
        alien_core::ResourceStatus::Running
    );
    assert_eq!(
        serde_json::to_value(&running.stack_state.as_ref().unwrap().resources["archive"]).unwrap(),
        serde_json::to_value(frozen).unwrap()
    );
    assert_eq!(
        deployer_reports(&running)[0].status,
        alien_core::DeployerSecretStatus::Present
    );
    assert!(!serde_json::to_string(&running)
        .unwrap()
        .contains("customer-only-value"));
}

#[tokio::test]
async fn initial_update_resumes_prepared_target_after_waiting_for_secrets() {
    let vault_env = test_vault_env().await;
    let config = create_test_config("target-env", false);
    let mut old_stack = create_test_stack_with_storage("test-stack", "archive", "old-worker");
    old_stack.inputs = vec![database_password_input()];
    let mut state = run_until_status(
        create_initial_state(old_stack),
        config.clone(),
        &[DeploymentStatus::Provisioning],
    )
    .await;
    assert!(state.current_release.is_none());
    let frozen = state.stack_state.as_ref().unwrap().resources["archive"].clone();
    let baseline = state
        .runtime_metadata
        .as_ref()
        .unwrap()
        .prepared_stack
        .clone();
    let mut target = create_test_stack_with_storage("test-stack", "archive", "new-worker");
    target.inputs = vec![database_password_input()];
    let target_release = ReleaseInfo {
        release_id: Some("rel_target".into()),
        version: Some("2.0.0".into()),
        description: None,
        stack: target,
        signed: None,
        signer_lists: Vec::new(),
    };
    start_update(&mut state, target_release.clone());
    let blocked = run_until_status(
        state,
        config.clone(),
        &[
            DeploymentStatus::WaitingForSecrets,
            DeploymentStatus::Running,
        ],
    )
    .await;
    assert_eq!(blocked.status, DeploymentStatus::WaitingForSecrets);
    assert!(blocked.current_release.is_none());
    assert_eq!(
        blocked.runtime_metadata.as_ref().unwrap().prepared_stack,
        baseline
    );
    assert!(blocked
        .runtime_metadata
        .as_ref()
        .unwrap()
        .pending_prepared_stack
        .as_ref()
        .unwrap()
        .resources
        .contains_key("new-worker"));
    assert_eq!(
        deployer_reports(&blocked)[0].status,
        alien_core::DeployerSecretStatus::Missing
    );

    vault_env
        .customer_vault()
        .set_secret("database-password", "demo-secret")
        .await
        .unwrap();
    let checkpoint = serde_json::from_value(serde_json::to_value(&blocked).unwrap()).unwrap();
    let (running, updating_steps) = run_to_running_after_secrets_written(checkpoint, config).await;
    assert!(updating_steps > 0, "the update resumes through Updating");
    assert_eq!(running.status, DeploymentStatus::Running);
    assert!(running.error.is_none());
    assert_eq!(running.current_release, Some(target_release));
    assert!(running.target_release.is_none());
    let metadata = running.runtime_metadata.as_ref().unwrap();
    assert!(metadata.pending_prepared_stack.is_none());
    assert!(metadata
        .prepared_stack
        .as_ref()
        .unwrap()
        .resources
        .contains_key("new-worker"));
    let resources = &running.stack_state.as_ref().unwrap().resources;
    assert!(!resources.contains_key("old-worker"));
    assert_eq!(
        resources["new-worker"].status,
        alien_core::ResourceStatus::Running
    );
    assert_eq!(
        without_ready_checks(&resources["archive"]),
        without_ready_checks(&frozen)
    );
    assert_eq!(
        deployer_reports(&running)[0].status,
        alien_core::DeployerSecretStatus::Present
    );
    assert!(!serde_json::to_string(&running)
        .unwrap()
        .contains("demo-secret"));
}

#[tokio::test]
async fn test_missing_deployer_secret_blocks_workloads_until_written() {
    use alien_bindings::Vault as _;

    let vault_env = test_vault_env().await;
    let mut stack = create_test_stack("test-stack", "test-function");
    stack.inputs = vec![database_password_input()];
    let config = create_test_config("hash_v1", false);
    let state = create_initial_state(stack);

    let blocked = run_until_status(
        state,
        config.clone(),
        &[
            DeploymentStatus::WaitingForSecrets,
            DeploymentStatus::Running,
            DeploymentStatus::ProvisioningFailed,
        ],
    )
    .await;

    assert_eq!(blocked.status, DeploymentStatus::WaitingForSecrets);
    let error = blocked
        .error
        .as_ref()
        .expect("the wait names what is missing");
    assert!(
        error.message.contains("missing: Database password"),
        "{}",
        error.message
    );
    let reports = deployer_reports(&blocked);
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].status, alien_core::DeployerSecretStatus::Missing);
    assert_eq!(reports[0].location.name, "database-password");
    let worker = blocked
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .get("test-function");
    assert!(
        worker.is_none_or(|worker| worker.status != alien_core::ResourceStatus::Running),
        "no workload starts while a required deployer secret is missing"
    );

    vault_env
        .customer_vault()
        .set_secret("database-password", "customer-only-value")
        .await
        .unwrap();

    let (running, provisioning_steps) = run_to_running_after_secrets_written(blocked, config).await;

    assert!(
        provisioning_steps > 0,
        "provisioning resumes once the secret is written"
    );
    assert_eq!(running.status, DeploymentStatus::Running);
    assert!(running.error.is_none());
    assert_eq!(
        deployer_reports(&running)[0].status,
        alien_core::DeployerSecretStatus::Present
    );
    let alien_secrets: serde_json::Value = serde_json::from_str(
        &worker_environment(&running, "test-function")[alien_core::ENV_ALIEN_SECRETS],
    )
    .unwrap();
    assert_eq!(
        alien_secrets["deployerSecrets"],
        serde_json::json!([{
            "name": "DATABASE_PASSWORD",
            "vaultKey": "database-password",
            "secretName": "database-password",
            "label": "Database password",
            "required": true,
            "version": deployer_reports(&running)[0].version,
        }])
    );
    assert!(deployer_reports(&running)[0].version.is_some());
    assert!(
        !serde_json::to_string(&running)
            .unwrap()
            .contains("customer-only-value"),
        "the deployment state never carries the deployer's secret"
    );
}

/// Makes the last secret check old enough that the next step asks the store again.
fn age_secret_check(state: &mut DeploymentState) {
    if let Some(metadata) = state.runtime_metadata.as_mut() {
        metadata.deployer_secrets_checked_at = None;
    }
}

/// Steps until the deployment waits for secrets and `settled` holds, so resources that are
/// not held have finished installing.
async fn run_until_waiting_and(
    mut state: DeploymentState,
    config: DeploymentConfig,
    settled: impl Fn(&DeploymentState) -> bool,
) -> DeploymentState {
    for _ in 0..MAX_STEPS {
        if state.status == DeploymentStatus::WaitingForSecrets && settled(&state) {
            return state;
        }
        assert!(
            !matches!(
                state.status,
                DeploymentStatus::Running
                    | DeploymentStatus::ProvisioningFailed
                    | DeploymentStatus::UpdateFailed
            ),
            "reached {:?} instead of waiting for secrets",
            state.status
        );
        state = crate::support::step(state, config.clone(), ClientConfig::Test, None)
            .await
            .expect("Step should not fail")
            .state;
    }
    panic!("never settled while waiting; status {:?}", state.status);
}

fn resource_status(state: &DeploymentState, id: &str) -> Option<alien_core::ResourceStatus> {
    state
        .stack_state
        .as_ref()
        .and_then(|stack_state| stack_state.resources.get(id))
        .map(|resource| resource.status)
}

fn waiting_for_secrets(state: &DeploymentState) -> Vec<String> {
    state
        .runtime_metadata
        .as_ref()
        .unwrap()
        .resources_waiting_for_secrets
        .clone()
}

fn worker_entry(id: &str, depends_on: &[&str]) -> ResourceEntry {
    let worker = Worker::new(id.to_string())
        .code(WorkerCode::Image {
            image: "test:latest".to_string(),
        })
        .permissions("default".to_string())
        .build();
    ResourceEntry {
        config: alien_core::Resource::new(worker),
        lifecycle: ResourceLifecycle::Live,
        dependencies: depends_on
            .iter()
            .map(|id| alien_core::ResourceRef::new(Worker::RESOURCE_TYPE, id.to_string()))
            .collect(),
        display_name: None,
        description: None,
        remote_access: false,
        enabled_when: None,
    }
}

/// A Live storage, Worker `api` that reads the secret, Worker `web` that does not, and Worker
/// `jobs` that depends on `api` without reading it.
fn secret_reader_stack(target_resources: Option<Vec<String>>) -> Stack {
    let mut stack = create_test_stack("test-stack", "web");
    let storage = Storage::new("data".to_string()).build();
    stack.resources.insert(
        "data".to_string(),
        ResourceEntry {
            config: alien_core::Resource::new(storage),
            lifecycle: ResourceLifecycle::Live,
            dependencies: Vec::new(),
            display_name: None,
            description: None,
            remote_access: false,
            enabled_when: None,
        },
    );
    stack
        .resources
        .insert("api".to_string(), worker_entry("api", &[]));
    stack
        .resources
        .insert("jobs".to_string(), worker_entry("jobs", &["api"]));
    let mut input = database_password_input();
    input.env[0].target_resources = target_resources;
    stack.inputs = vec![input];
    stack
}

#[tokio::test]
async fn missing_secret_holds_only_its_readers() {
    let vault_env = test_vault_env().await;
    let config = create_test_config("hash_v1", false);
    let stack = secret_reader_stack(Some(vec!["api".to_string()]));

    let waiting = run_until_waiting_and(create_initial_state(stack), config.clone(), |state| {
        resource_status(state, "web") == Some(alien_core::ResourceStatus::Running)
            && resource_status(state, "data") == Some(alien_core::ResourceStatus::Running)
    })
    .await;

    assert_eq!(waiting_for_secrets(&waiting), vec!["api", "jobs"]);
    assert_eq!(resource_status(&waiting, "api"), None);
    assert_eq!(resource_status(&waiting, "jobs"), None);
    let error = waiting
        .error
        .as_ref()
        .expect("the wait names what is missing");
    assert!(
        error.message.contains("missing: Database password"),
        "{}",
        error.message
    );
    let web_before = without_ready_checks(&waiting.stack_state.as_ref().unwrap().resources["web"]);

    vault_env
        .customer_vault()
        .set_secret("database-password", "customer-only-value")
        .await
        .unwrap();
    let (running, _) = run_to_running_after_secrets_written(waiting, config).await;

    assert_eq!(running.status, DeploymentStatus::Running);
    assert!(waiting_for_secrets(&running).is_empty());
    for id in ["api", "jobs"] {
        assert_eq!(
            resource_status(&running, id),
            Some(alien_core::ResourceStatus::Running)
        );
    }
    assert_eq!(
        without_ready_checks(&running.stack_state.as_ref().unwrap().resources["web"]),
        web_before,
        "web did not restart when the secret was written"
    );
}

#[tokio::test]
async fn untargeted_secret_holds_every_workload_but_not_infrastructure() {
    let _vault_env = test_vault_env().await;
    let config = create_test_config("hash_v1", false);
    let stack = secret_reader_stack(None);

    let waiting = run_until_waiting_and(create_initial_state(stack), config, |state| {
        resource_status(state, "data") == Some(alien_core::ResourceStatus::Running)
    })
    .await;

    let mut held = waiting_for_secrets(&waiting);
    held.sort();
    assert_eq!(held, vec!["api", "jobs", "web"]);
    for id in held {
        assert_eq!(resource_status(&waiting, &id), None, "{id} is not created");
    }
}

#[tokio::test]
async fn unrelated_failure_during_the_wait_is_not_hidden_behind_it() {
    let _vault_env = test_vault_env().await;
    let config = create_test_config("hash_v1", false);
    let mut stack = secret_reader_stack(Some(vec!["api".to_string()]));
    // The test platform fails a worker that simulates a persistent failure.
    let mut failing = Worker::new("web".to_string())
        .code(WorkerCode::Image {
            image: "test:latest".to_string(),
        })
        .permissions("default".to_string())
        .build();
    failing.environment.insert(
        "SIMULATE_PERSISTENT_FAILURE".to_string(),
        "true".to_string(),
    );
    stack.resources["web"].config = alien_core::Resource::new(failing);

    let failed = run_until_status(
        create_initial_state(stack),
        config,
        &[
            DeploymentStatus::ProvisioningFailed,
            DeploymentStatus::Running,
        ],
    )
    .await;
    assert_eq!(failed.status, DeploymentStatus::ProvisioningFailed);
}

/// Runs a deployment whose deployer secrets were just written to Running.
/// Every step that is still provisioning or updating must carry no error:
/// the wait for secrets is over, so its error no longer describes the
/// deployment. Returns the final state and how many such steps ran.
async fn run_to_running_after_secrets_written(
    mut state: DeploymentState,
    config: DeploymentConfig,
) -> (DeploymentState, usize) {
    let mut in_progress_steps = 0;
    // The customer wrote the secret some time ago: the engine asks the store again.
    age_secret_check(&mut state);
    for _ in 0..MAX_STEPS {
        if state.status == DeploymentStatus::Running {
            return (state, in_progress_steps);
        }
        state = crate::support::step(state, config.clone(), ClientConfig::Test, None)
            .await
            .expect("Step should not fail")
            .state;
        if matches!(
            state.status,
            DeploymentStatus::Provisioning | DeploymentStatus::Updating
        ) {
            in_progress_steps += 1;
            assert!(
                state.error.is_none(),
                "{:?} still reports {:?}",
                state.status,
                state.error.as_ref().map(|error| &error.code)
            );
        }
    }
    panic!(
        "Deployment did not reach Running after {MAX_STEPS} steps. Final status: {:?}",
        state.status
    );
}

/// Runs an update to Running and returns the final state together with
/// whether the worker went through an update on the way.
async fn run_update_and_watch_worker(
    mut state: DeploymentState,
    config: DeploymentConfig,
    worker_id: &str,
) -> (DeploymentState, bool) {
    let mut worker_updated = false;
    for _ in 0..MAX_STEPS {
        if state.status == DeploymentStatus::Running {
            return (state, worker_updated);
        }
        state = crate::support::step(state, config.clone(), ClientConfig::Test, None)
            .await
            .expect("Step should not fail")
            .state;
        worker_updated |= state
            .stack_state
            .as_ref()
            .and_then(|stack_state| stack_state.resources.get(worker_id))
            .is_some_and(|worker| worker.status == alien_core::ResourceStatus::Updating);
    }
    panic!(
        "Update did not reach Running after {MAX_STEPS} steps. Final status: {:?}",
        state.status
    );
}

fn deployer_secret_version(state: &DeploymentState, worker_id: &str) -> serde_json::Value {
    let alien_secrets: serde_json::Value =
        serde_json::from_str(&worker_environment(state, worker_id)[alien_core::ENV_ALIEN_SECRETS])
            .unwrap();
    alien_secrets["deployerSecrets"][0]["version"].clone()
}

#[tokio::test]
async fn test_redeploy_after_deployer_secret_overwrite_restarts_workloads() {
    use alien_bindings::Vault as _;

    let vault_env = test_vault_env().await;
    let mut stack = create_test_stack("test-stack", "test-function");
    stack.inputs = vec![database_password_input()];
    let config = create_test_config("hash_v1", false);
    vault_env
        .customer_vault()
        .set_secret("database-password", "customer-value-v1")
        .await
        .unwrap();

    let running = run_until_status(
        create_initial_state(stack),
        config.clone(),
        &[DeploymentStatus::Running],
    )
    .await;
    let v1 = deployer_secret_version(&running, "test-function");
    assert!(
        v1.is_string(),
        "the worker records the version it started with"
    );
    assert_eq!(
        deployer_reports(&running)[0].version.as_ref(),
        v1.as_str().map(str::to_string).as_ref()
    );

    // The deployer overwrites the secret with their cloud's CLI, then
    // redeploys the same release with the same config.
    vault_env
        .customer_vault()
        .set_secret("database-password", "customer-value-v2")
        .await
        .unwrap();
    let mut redeploy = running;
    let release = redeploy.current_release.clone().unwrap();
    start_update(&mut redeploy, release.clone());
    let (rotated, worker_updated) =
        run_update_and_watch_worker(redeploy, config.clone(), "test-function").await;

    let v2 = deployer_secret_version(&rotated, "test-function");
    assert!(v2.is_string());
    assert_ne!(v1, v2, "the overwrite reaches the worker's config");
    assert!(
        worker_updated,
        "the worker is updated so it restarts and reads the new value"
    );
    assert!(
        !serde_json::to_string(&rotated)
            .unwrap()
            .contains("customer-value-v2"),
        "the deployment state never carries the deployer's secret"
    );

    // Redeploying again without a new write changes nothing.
    let mut again = rotated.clone();
    start_update(&mut again, release);
    let (unchanged, worker_updated) =
        run_update_and_watch_worker(again, config, "test-function").await;

    assert_eq!(
        worker_environment(&unchanged, "test-function"),
        worker_environment(&rotated, "test-function")
    );
    assert!(!worker_updated, "no new version, no restart");
}

#[tokio::test]
async fn test_stored_dual_secret_presence_starts_without_vault_slots() {
    let mut stack = create_test_stack("demo-stack", "demo-worker");
    let mut input = database_password_input();
    input
        .provided_by
        .push(alien_core::StackInputProvider::Developer);
    stack.inputs = vec![input];
    let mut config = create_test_config("hash_v1", false);
    config.stored_secret_input_ids = Some(vec!["databasePassword".to_string()]);
    assert!(config.input_values.is_empty());
    let running = run_until_status(
        create_initial_state(stack),
        config,
        &[
            DeploymentStatus::Running,
            DeploymentStatus::WaitingForSecrets,
            DeploymentStatus::ProvisioningFailed,
        ],
    )
    .await;
    assert_eq!(running.status, DeploymentStatus::Running);
    assert!(deployer_reports(&running).is_empty());
    let environment = worker_environment(&running, "demo-worker");
    assert!(!environment.contains_key("DATABASE_PASSWORD"));
    assert!(!environment.contains_key(alien_core::ENV_ALIEN_DEPLOYER_SECRETS));
    assert!(!environment.contains_key(alien_core::ENV_ALIEN_SECRETS));
}

#[tokio::test]
async fn existing_running_deployment_without_deployer_vault_reports_setup_required() {
    let _vault = test_vault_env().await;
    let config = create_test_config("unchanged", false);
    let mut stack = create_test_stack("test-stack", "test-function");
    // The prepared release predates the dedicated vault. A health check must
    // report the new setup requirement without stopping existing workloads.
    let mut running = run_to_completion(create_initial_state(stack.clone()), config.clone()).await;
    stack.inputs = vec![database_password_input()];
    running
        .runtime_metadata
        .as_mut()
        .unwrap()
        .prepared_stack
        .as_mut()
        .unwrap()
        .inputs = stack.inputs;
    let original_worker =
        serde_json::to_value(&running.stack_state.as_ref().unwrap().resources["test-function"])
            .unwrap();
    for _ in 0..2 {
        let result = crate::support::step(running, config.clone(), ClientConfig::Test, None)
            .await
            .unwrap();
        running = result.state;
        assert_eq!(running.status, DeploymentStatus::Running);
        let reports = deployer_reports(&running);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].status, alien_core::DeployerSecretStatus::Missing);
        assert!(reports[0]
            .message
            .as_deref()
            .unwrap()
            .contains("Setup required"));
        assert!(!running
            .stack_state
            .as_ref()
            .unwrap()
            .resources
            .contains_key(alien_core::DEPLOYER_SECRETS_VAULT_ID));
        assert_eq!(
            serde_json::to_value(&running.stack_state.as_ref().unwrap().resources["test-function"])
                .unwrap(),
            original_worker
        );
    }
}

#[tokio::test]
async fn test_stored_deployer_secret_keeps_legacy_delivery_without_a_native_vault() {
    use alien_bindings::Vault as _;

    let vault_env = test_vault_env().await;
    let mut stack = create_test_stack("test-stack", "test-function");
    stack.inputs = vec![database_password_input()];
    let mut config = create_test_config("hash_v1", false);
    config.input_values = HashMap::from([(
        "databasePassword".to_string(),
        serde_json::json!("stored-before-vault-native"),
    )]);
    let state = create_initial_state(stack);

    let running = run_until_status(
        state,
        config.clone(),
        &[
            DeploymentStatus::WaitingForSecrets,
            DeploymentStatus::Running,
        ],
    )
    .await;

    assert_eq!(running.status, DeploymentStatus::Running);
    assert!(deployer_reports(&running).is_empty());
    assert!(!running
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .contains_key(alien_core::DEPLOYER_SECRETS_VAULT_ID));
    assert!(
        !worker_environment(&running, "test-function").contains_key(alien_core::ENV_ALIEN_SECRETS),
        "the stored value keeps today's path until the slot is filled"
    );

    vault_env
        .customer_vault()
        .set_secret("database-password", "customer-only-value")
        .await
        .unwrap();
    let result = crate::support::step(running, config, ClientConfig::Test, None)
        .await
        .unwrap();

    assert_eq!(result.state.status, DeploymentStatus::Running);
    assert!(deployer_reports(&result.state).is_empty(), "stored values keep their existing delivery even if a customer writes an unrelated native slot");
}

/// A config built the way a manager builds one on every step (and after a restart): new
/// snapshot object, new `created_at`, monitoring, a secret env var and a present deployer
/// secret. Nothing in it changes between builds except timestamps.
fn rebuilt_injected_config() -> DeploymentConfig {
    let mut config = create_test_config("hash_drift", true);
    config.deployment_token = Some("deployment-token".to_string());
    config.monitoring = Some(alien_core::OtlpConfig {
        logs_endpoint: "https://manager.example/v1/logs".to_string(),
        logs_auth_header: "authorization=Bearer deployment-token".to_string(),
        metrics_endpoint: Some("https://manager.example/v1/metrics".to_string()),
        metrics_auth_header: None,
        resource_attributes: HashMap::from([(
            "alien.deployment_id".to_string(),
            "dep_drift".to_string(),
        )]),
    });
    config
}

fn worker_status(state: &DeploymentState, worker_id: &str) -> Option<alien_core::ResourceStatus> {
    state
        .stack_state
        .as_ref()
        .and_then(|stack_state| stack_state.resources.get(worker_id))
        .map(|resource| resource.status)
}

/// Steps with a freshly built config every step (what a manager restart changes), recording
/// every status the worker passes through.
async fn step_with_rebuilt_config(
    mut state: DeploymentState,
    worker_id: &str,
    until: &[DeploymentStatus],
    seen: &mut Vec<alien_core::ResourceStatus>,
) -> DeploymentState {
    for _ in 0..MAX_STEPS {
        if until.contains(&state.status) {
            return state;
        }
        state = crate::support::step(state, rebuilt_injected_config(), ClientConfig::Test, None)
            .await
            .expect("step should succeed")
            .state;
        if let Some(status) = worker_status(&state, worker_id) {
            seen.push(status);
        }
    }
    panic!("did not reach {until:?}; final status {:?}", state.status);
}

/// Injected values that are rebuilt on every step (env snapshot with a new timestamp,
/// monitoring, secret env, a present deployer secret) and a restart between every step never
/// make the desired config differ from the recorded one: the worker is deployed once, never
/// updated, the deployment reaches Running, stays quiet while Running, and a redeploy of the
/// same release does not touch it.
#[tokio::test]
async fn rebuilt_injected_config_plans_no_update() {
    let vault_env = test_vault_env().await;
    vault_env
        .customer_vault()
        .set_secret("database-password", "value-v1")
        .await
        .unwrap();
    let worker_id = "drift-rebuilt-fn";
    let identifier = "test:worker:drift-rebuilt-fn";
    let mut stack = create_test_stack("test-stack", "drift-base-fn");
    stack.inputs = vec![database_password_input()];
    add_live_worker(&mut stack, image_worker(worker_id, "test:v1", 1024));

    let mut seen = Vec::new();
    let running = step_with_rebuilt_config(
        create_initial_state(stack),
        worker_id,
        &[
            DeploymentStatus::Running,
            DeploymentStatus::ProvisioningFailed,
            DeploymentStatus::InitialSetupFailed,
            DeploymentStatus::WaitingForSecrets,
        ],
        &mut seen,
    )
    .await;
    assert_eq!(running.status, DeploymentStatus::Running);
    assert!(
        !seen.contains(&alien_core::ResourceStatus::Updating),
        "{seen:?}"
    );
    assert_eq!(
        alien_infra::test_worker_configs_deployed(identifier).len(),
        1
    );
    let env = worker_environment(&running, worker_id);
    assert!(env.contains_key(alien_core::ENV_ALIEN_SECRETS));
    assert!(env.contains_key("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"));

    // A redeploy of the same release with a rebuilt config.
    let mut redeploy = running.clone();
    let release = redeploy.current_release.clone().unwrap();
    start_update(&mut redeploy, release);
    let mut seen = Vec::new();
    let redeployed = step_with_rebuilt_config(
        redeploy,
        worker_id,
        &[DeploymentStatus::Running, DeploymentStatus::UpdateFailed],
        &mut seen,
    )
    .await;
    assert_eq!(redeployed.status, DeploymentStatus::Running);
    assert!(
        !seen.contains(&alien_core::ResourceStatus::Updating),
        "{seen:?}"
    );
    assert_eq!(
        alien_infra::test_worker_configs_deployed(identifier).len(),
        1
    );
}

/// The deployer rewrites their secret while the worker's create is in flight. The create
/// finishes with the version it started with, then exactly one update applies the new
/// version, and the deployment reaches Running with nothing left to plan.
#[tokio::test]
async fn deployer_secret_rewritten_mid_create_converges_after_one_update() {
    let vault_env = test_vault_env().await;
    let vault = vault_env.customer_vault();
    vault
        .set_secret("database-password", "value-v1")
        .await
        .unwrap();
    let worker_id = "drift-rewrite-fn";
    let identifier = "test:worker:drift-rewrite-fn";
    let mut stack = create_test_stack("test-stack", "drift-base-fn");
    stack.inputs = vec![database_password_input()];
    add_live_worker(&mut stack, image_worker(worker_id, "test:v1", 1024));
    let config = create_test_config("hash_v1", false);

    let mut state = create_initial_state(stack);
    for _ in 0..MAX_STEPS {
        if !alien_infra::test_worker_configs_deployed(identifier).is_empty() {
            break;
        }
        state = crate::support::step(state, config.clone(), ClientConfig::Test, None)
            .await
            .unwrap()
            .state;
    }
    assert_eq!(state.status, DeploymentStatus::Provisioning);
    vault
        .set_secret("database-password", "value-v2")
        .await
        .unwrap();

    let mut seen = Vec::new();
    let mut steps = 0;
    while state.status != DeploymentStatus::Running {
        assert!(
            steps < MAX_STEPS,
            "never reached Running: {:?}",
            state.status
        );
        state = crate::support::step(state, config.clone(), ClientConfig::Test, None)
            .await
            .unwrap()
            .state;
        seen.extend(worker_status(&state, worker_id));
        steps += 1;
    }
    let deployed = alien_infra::test_worker_configs_deployed(identifier);
    assert_eq!(deployed.len(), 2, "create with v1, one update with v2");
    assert_ne!(
        deployed[0].environment.get(alien_core::ENV_ALIEN_SECRETS),
        deployed[1].environment.get(alien_core::ENV_ALIEN_SECRETS)
    );
    assert_eq!(
        state
            .current_release
            .as_ref()
            .unwrap()
            .release_id
            .as_deref(),
        Some("rel_v1")
    );

    // Running only refreshes: further steps change nothing.
    for _ in 0..5 {
        state = crate::support::step(state, config.clone(), ClientConfig::Test, None)
            .await
            .unwrap()
            .state;
        assert_eq!(state.status, DeploymentStatus::Running);
    }
    assert_eq!(
        alien_infra::test_worker_configs_deployed(identifier).len(),
        2
    );
}

/// Drives a deployment until the worker's failing create has recorded its config and is in
/// flight, rewrites the deployer secret, and runs until the create fails.
async fn fail_create_after_deployer_secret_rewrite(
    mut state: DeploymentState,
    config: &DeploymentConfig,
    vault: &alien_bindings::providers::vault::LocalVault,
    worker_id: &str,
) -> DeploymentState {
    for _ in 0..MAX_STEPS {
        if worker_status(&state, worker_id) == Some(alien_core::ResourceStatus::Provisioning) {
            break;
        }
        state = crate::support::step(state, config.clone(), ClientConfig::Test, None)
            .await
            .unwrap()
            .state;
    }
    assert_eq!(
        worker_status(&state, worker_id),
        Some(alien_core::ResourceStatus::Provisioning)
    );
    vault
        .set_secret("database-password", "value-v2")
        .await
        .unwrap();
    run_to_completion(state, config.clone()).await
}

fn worker_failing_one_attempt(id: &str) -> Worker {
    let mut worker = image_worker(id, "test:v1", 1024);
    // More failures than one attempt's retries, fewer than two attempts': the create fails,
    // and a retry that resumes the saved controller succeeds, while a fresh create fails again.
    worker.environment.insert(
        "SIMULATE_RETRYABLE_FAILURE_COUNT".to_string(),
        "13".to_string(),
    );
    worker
}

/// Provisioning phase: a create that failed after the deployer rewrote their secret is
/// resumed by the retry (the retry comparison ignores deployer-secret metadata), then
/// updated to the new version.
#[tokio::test]
async fn provisioning_retry_resumes_a_failed_create_with_deployer_only_drift() {
    let vault_env = test_vault_env().await;
    let vault = vault_env.customer_vault();
    vault
        .set_secret("database-password", "value-v1")
        .await
        .unwrap();
    let worker_id = "drift-prov-retry-fn";
    let mut stack = create_test_stack("test-stack", "drift-base-fn");
    stack.inputs = vec![database_password_input()];
    add_live_worker(&mut stack, worker_failing_one_attempt(worker_id));
    let config = create_test_config("hash_v1", false);

    let mut failed = fail_create_after_deployer_secret_rewrite(
        create_initial_state(stack),
        &config,
        &vault,
        worker_id,
    )
    .await;
    assert_eq!(failed.status, DeploymentStatus::ProvisioningFailed);
    request_retry(&mut failed);
    let mut seen = Vec::new();
    let mut state = failed;
    for _ in 0..MAX_STEPS {
        if matches!(
            state.status,
            DeploymentStatus::Running | DeploymentStatus::ProvisioningFailed
        ) && !state.retry_requested
            && !seen.is_empty()
        {
            break;
        }
        state = crate::support::step(state, config.clone(), ClientConfig::Test, None)
            .await
            .unwrap()
            .state;
        seen.extend(worker_status(&state, worker_id));
    }
    assert_eq!(state.status, DeploymentStatus::Running, "{seen:?}");
    assert!(
        !seen.contains(&alien_core::ResourceStatus::Deleting),
        "{seen:?}"
    );
}

/// Update phase: the same failure in a resource the update adds. The update executor's retry
/// uses the same deployer-metadata-insensitive comparison as the provisioning retry, so the
/// failed create is resumed (never deleted and created again), then one update applies the
/// new secret version.
#[tokio::test]
async fn update_retry_resumes_a_failed_create_with_deployer_only_drift() {
    let vault_env = test_vault_env().await;
    let vault = vault_env.customer_vault();
    vault
        .set_secret("database-password", "value-v1")
        .await
        .unwrap();
    let worker_id = "drift-upd-retry-fn";
    let identifier = "test:worker:drift-upd-retry-fn";
    let mut stack = create_test_stack("test-stack", "drift-base-fn");
    stack.inputs = vec![database_password_input()];
    let config = create_test_config("hash_v1", false);
    let mut state = run_until_status(
        create_initial_state(stack.clone()),
        config.clone(),
        &[DeploymentStatus::Running],
    )
    .await;

    add_live_worker(&mut stack, worker_failing_one_attempt(worker_id));
    start_update(&mut state, release_of("rel_v2", stack));
    let mut failed =
        fail_create_after_deployer_secret_rewrite(state, &config, &vault, worker_id).await;
    assert_eq!(failed.status, DeploymentStatus::UpdateFailed);
    assert_eq!(
        worker_status(&failed, worker_id),
        Some(alien_core::ResourceStatus::ProvisionFailed)
    );
    request_retry(&mut failed);
    let mut seen = Vec::new();
    let mut state = failed;
    for _ in 0..MAX_STEPS {
        if matches!(
            state.status,
            DeploymentStatus::Running | DeploymentStatus::UpdateFailed
        ) && !state.retry_requested
            && !seen.is_empty()
        {
            break;
        }
        state = crate::support::step(state, config.clone(), ClientConfig::Test, None)
            .await
            .unwrap()
            .state;
        seen.extend(worker_status(&state, worker_id));
    }
    assert!(
        !seen.contains(&alien_core::ResourceStatus::Deleting)
            && !seen.contains(&alien_core::ResourceStatus::Deleted),
        "the failed create must be resumed, not replaced: {seen:?}"
    );
    assert!(alien_infra::test_worker_deletes_issued(identifier).is_empty());
    assert_eq!(state.status, DeploymentStatus::Running, "{seen:?}");
    let deployed = alien_infra::test_worker_configs_deployed(identifier);
    assert_eq!(
        deployed.len(),
        2,
        "the resumed create deploys the recorded version, one update the new one"
    );
    assert_ne!(
        deployed[0].environment.get(alien_core::ENV_ALIEN_SECRETS),
        deployed[1].environment.get(alien_core::ENV_ALIEN_SECRETS)
    );
}

/// Reruns setup on a failed or installed deployment the way the setup CLIs do: prepare the
/// desired release, retry failed setup-owned resources, and step setup until it hands the
/// deployment back at Provisioning, where the runtime continues.
async fn rerun_setup(mut state: DeploymentState, config: &DeploymentConfig) -> DeploymentState {
    let target = state
        .target_release
        .as_ref()
        .expect("setup applies the desired release")
        .stack
        .clone();
    let metadata = alien_deployment::prepare_direct_setup_update(
        target,
        state.stack_state.as_ref().expect("stack state"),
        config,
        &ClientConfig::Test,
        state.runtime_metadata.as_ref().expect("runtime metadata"),
    )
    .await
    .expect("setup update should prepare");
    alien_deployment::retry_failed_setup_resources(
        state.stack_state.as_mut().expect("stack state"),
        &metadata,
        config,
    )
    .expect("setup-owned failures should be retried");
    state.runtime_metadata = Some(metadata);
    state.status = DeploymentStatus::InitialSetup;
    // The setup CLIs rebuild the state from the manager without its deployment error.
    state.error = None;
    let handed_back = run_until_status(
        state,
        config.clone(),
        &[
            DeploymentStatus::Provisioning,
            DeploymentStatus::InitialSetupFailed,
        ],
    )
    .await;
    assert_eq!(handed_back.status, DeploymentStatus::Provisioning);
    assert!(
        !handed_back.retry_requested,
        "setup does not request a retry"
    );
    handed_back
}

/// A running deployment's update stops at a step its management role is not allowed to run.
/// The deployment says it waits for setup, and stepping it changes nothing. A setup run that
/// does not grant the permission leaves it waiting the same way, as an update failure. One
/// that grants it hands the deployment back and the update finishes from the failed step,
/// with no retry.
#[tokio::test]
async fn an_update_waiting_for_a_setup_grant_finishes_when_setup_reruns() {
    let _vault = test_vault_env().await;
    let worker_id = "setup-grant-update-fn";
    let identifier = "test:worker:setup-grant-update-fn";
    let config = create_test_config("hash_v1", false);
    let mut stack_v1 = create_test_stack_with_storage("setup-grant-stack", "archive", "base-fn");
    add_live_worker(&mut stack_v1, image_worker(worker_id, "test:v1", 1024));
    let mut state = run_to_completion(create_initial_state(stack_v1.clone()), config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);

    let mut stack_v2 = stack_v1;
    add_live_worker(&mut stack_v2, image_worker(worker_id, "test:v2", 1024));
    alien_infra::withhold_test_worker_setup_grant(worker_id, alien_infra::TestSetupGrant::Update);
    start_update(&mut state, release_of("rel_v2", stack_v2));
    let state = run_to_completion(state, config.clone()).await;

    let assert_waiting_for_setup = |state: &DeploymentState| {
        assert_eq!(state.status, DeploymentStatus::UpdateFailed);
        assert_eq!(
            state
                .current_release
                .as_ref()
                .unwrap()
                .release_id
                .as_deref(),
            Some("rel_v1")
        );
        let error = state
            .error
            .as_ref()
            .expect("the deployment says what it waits for");
        assert_eq!(error.code, "DEPLOYMENT_RESOURCE_SETUP_REQUIRED");
        assert_eq!(
            error.context.as_ref().unwrap()["resource_ids"],
            serde_json::json!([worker_id])
        );
        assert!(
            error.message.contains("test:DescribeWorkerModifications"),
            "{}",
            error.message
        );
        let worker = &state.stack_state.as_ref().unwrap().resources[worker_id];
        assert_eq!(worker.status, alien_core::ResourceStatus::UpdateFailed);
        assert_eq!(
            worker.error.as_ref().unwrap().code,
            "MANAGEMENT_PERMISSION_MISSING"
        );
        assert_eq!(
            worker.last_failed_state.as_ref().unwrap()["state"],
            "updateConfigPolling"
        );
    };
    assert_waiting_for_setup(&state);

    // Without setup nothing moves: the runtime does not retry it.
    let idle = crate::support::step(state.clone(), config.clone(), ClientConfig::Test, None)
        .await
        .expect("the idle step should succeed")
        .state;
    assert_eq!(
        serde_json::to_value(&idle).unwrap(),
        serde_json::to_value(&state).unwrap()
    );

    // An older setup that does not grant it: the runtime resumes the step once, which fails
    // the same way. The deployment keeps serving rel_v1 and is not provisioning-failed.
    let state = run_to_completion(rerun_setup(state, &config).await, config.clone()).await;
    assert_waiting_for_setup(&state);

    // Setup grants it. The handed-back deployment finishes the update from the failed step.
    let handed_back = rerun_setup(state, &config).await;
    assert_eq!(
        alien_infra::give_test_worker_setup_grant(worker_id),
        2,
        "refused once by the update and once after the first setup"
    );
    let state = run_to_completion(handed_back, config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert!(state.error.is_none());
    assert_eq!(
        state
            .current_release
            .as_ref()
            .unwrap()
            .release_id
            .as_deref(),
        Some("rel_v2")
    );
    assert!(state.target_release.is_none());
    let worker = &state.stack_state.as_ref().unwrap().resources[worker_id];
    assert_eq!(worker.status, alien_core::ResourceStatus::Running);
    assert!(worker.error.is_none());
    let deployed = alien_infra::test_worker_configs_deployed(identifier)
        .into_iter()
        .map(|worker| worker.code)
        .collect::<Vec<_>>();
    assert_eq!(
        deployed,
        vec![
            WorkerCode::Image {
                image: "test:v1".into()
            },
            WorkerCode::Image {
                image: "test:v2".into()
            },
        ],
        "the update resumed at its failed step instead of starting over"
    );
}

/// The update that waits for setup also removes a worker. Setup hands the deployment back at
/// Provisioning, which finishes the update: the removed worker's deletion tombstone is done,
/// not work in progress, so the deployment reaches Running on the new release.
#[tokio::test]
async fn an_update_that_removes_a_resource_finishes_after_setup_reruns() {
    let _vault = test_vault_env().await;
    let worker_id = "setup-grant-removal-fn";
    let removed_id = "setup-grant-removed-fn";
    let config = create_test_config("hash_v1", false);
    let mut stack_v1 = create_test_stack_with_storage("setup-removal-stack", "archive", "base-fn");
    add_live_worker(&mut stack_v1, image_worker(worker_id, "test:v1", 1024));
    let mut stack_v2 = stack_v1.clone();
    add_live_worker(&mut stack_v1, image_worker(removed_id, "test:v1", 1024));
    let mut state = run_to_completion(create_initial_state(stack_v1), config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);

    add_live_worker(&mut stack_v2, image_worker(worker_id, "test:v2", 1024));
    alien_infra::withhold_test_worker_setup_grant(worker_id, alien_infra::TestSetupGrant::Update);
    start_update(&mut state, release_of("rel_v2", stack_v2));
    let state = run_to_completion(state, config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::UpdateFailed);
    assert_eq!(
        state.error.as_ref().map(|error| error.code.as_str()),
        Some("DEPLOYMENT_RESOURCE_SETUP_REQUIRED")
    );

    let handed_back = rerun_setup(state, &config).await;
    alien_infra::give_test_worker_setup_grant(worker_id);
    let state = run_to_completion(handed_back, config).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert!(state.error.is_none());
    assert_eq!(
        state
            .current_release
            .as_ref()
            .unwrap()
            .release_id
            .as_deref(),
        Some("rel_v2")
    );
    assert!(state.target_release.is_none());
    let resources = &state.stack_state.as_ref().unwrap().resources;
    assert_eq!(
        resources[worker_id].status,
        alien_core::ResourceStatus::Running
    );
    assert_eq!(
        resources[removed_id].status,
        alien_core::ResourceStatus::Deleted,
        "the removed worker is deleted and its tombstone kept"
    );
}

/// A first install stops before creating a workload whose setup-owned configuration does not
/// allow it. Setup rerun with the fix hands it back and the create continues from that step.
#[tokio::test]
async fn a_first_install_waiting_for_setup_continues_when_setup_reruns() {
    let _vault = test_vault_env().await;
    let worker_id = "setup-grant-create-fn";
    let identifier = "test:worker:setup-grant-create-fn";
    let config = create_test_config("hash_v1", false);
    let mut stack = create_test_stack_with_storage("setup-create-stack", "archive", "base-fn");
    add_live_worker(&mut stack, image_worker(worker_id, "test:v1", 1024));
    alien_infra::withhold_test_worker_setup_grant(worker_id, alien_infra::TestSetupGrant::Create);
    let state = run_to_completion(create_initial_state(stack), config.clone()).await;

    assert_eq!(state.status, DeploymentStatus::ProvisioningFailed);
    assert!(state.current_release.is_none());
    let error = state
        .error
        .as_ref()
        .expect("the deployment says what it waits for");
    assert_eq!(error.code, "DEPLOYMENT_RESOURCE_SETUP_REQUIRED");
    let worker = &state.stack_state.as_ref().unwrap().resources[worker_id];
    assert_eq!(worker.status, alien_core::ResourceStatus::ProvisionFailed);
    assert_eq!(worker.error.as_ref().unwrap().code, "SETUP_RERUN_REQUIRED");
    assert_eq!(
        worker.last_failed_state.as_ref().unwrap()["state"],
        "createWorker"
    );
    assert!(alien_infra::test_worker_configs_deployed(identifier).is_empty());

    let handed_back = rerun_setup(state, &config).await;
    assert_eq!(alien_infra::give_test_worker_setup_grant(worker_id), 1);
    let state = run_to_completion(handed_back, config).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert!(state.error.is_none());
    assert_eq!(
        state
            .current_release
            .as_ref()
            .unwrap()
            .release_id
            .as_deref(),
        Some("rel_v1")
    );
    assert_eq!(
        state.stack_state.as_ref().unwrap().resources[worker_id].status,
        alien_core::ResourceStatus::Running
    );
    assert_eq!(
        alien_infra::test_worker_configs_deployed(identifier).len(),
        1
    );
}

#[tokio::test]
async fn automatic_setup_reconciles_frozen_addition_and_removal_without_a_second_setup() {
    let _vault = test_vault_env().await;
    let mut config = create_test_config("automatic", false);
    config.stack_settings.setup_management = alien_core::SetupManagement::Automatic;
    config.setup_run = true;
    let initial = create_initial_state(Stack::new("automatic".into()).build());
    let mut state = run_to_completion(initial, config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert!(state.runtime_metadata.as_ref().unwrap().automatic_setup);
    config.setup_run = false;

    let with_storage = Stack::new("automatic".into())
        .add(
            Storage::new("archive".into()).build(),
            ResourceLifecycle::Frozen,
        )
        .build();
    start_update(&mut state, release_of("with-archive", with_storage));
    state = run_to_completion(state, config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running, "{:?}", state.error);
    assert_eq!(
        state
            .current_release
            .as_ref()
            .unwrap()
            .release_id
            .as_deref(),
        Some("with-archive")
    );
    assert_eq!(
        state.stack_state.as_ref().unwrap().resources["archive"].status,
        alien_core::ResourceStatus::Running
    );

    // Reload the checkpoint between releases, as an actual reconciler does.
    state = serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
    start_update(
        &mut state,
        release_of("without-archive", Stack::new("automatic".into()).build()),
    );
    state = run_to_completion(state, config).await;
    assert_eq!(state.status, DeploymentStatus::Running, "{:?}", state.error);
    assert_eq!(
        state
            .current_release
            .as_ref()
            .unwrap()
            .release_id
            .as_deref(),
        Some("without-archive")
    );
    assert!(state
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .get("archive")
        .is_none_or(|resource| resource.status == alien_core::ResourceStatus::Deleted));
}

#[tokio::test]
async fn changing_settings_does_not_grant_automatic_setup_to_an_existing_installation() {
    let _vault = test_vault_env().await;
    let mut config = create_test_config("manual", false);
    let mut state = run_to_completion(
        create_initial_state(Stack::new("manual".into()).build()),
        config.clone(),
    )
    .await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert!(!state.runtime_metadata.as_ref().unwrap().automatic_setup);
    config.stack_settings.setup_management = alien_core::SetupManagement::Automatic;
    start_update(
        &mut state,
        release_of(
            "with-archive",
            Stack::new("manual".into())
                .add(
                    Storage::new("archive".into()).build(),
                    ResourceLifecycle::Frozen,
                )
                .build(),
        ),
    );
    let error = crate::support::step(state.clone(), config, ClientConfig::Test, None)
        .await
        .expect_err("Changing a setting must not authorize setup");
    assert_eq!(error.code, "PREFLIGHT_CHECKS_FAILED");
    assert_eq!(
        error.source.as_ref().unwrap().code,
        "DEPLOYMENT_SETUP_REQUIRED"
    );
    assert!(!state.runtime_metadata.as_ref().unwrap().automatic_setup);
    assert!(!state
        .stack_state
        .as_ref()
        .unwrap()
        .resources
        .contains_key("archive"));
    assert_eq!(
        state
            .current_release
            .as_ref()
            .unwrap()
            .release_id
            .as_deref(),
        Some("rel_v1")
    );
}

#[tokio::test]
async fn manual_setup_turns_on_a_declined_gate_and_creates_new_optional_resource() {
    let _vault = test_vault_env().await;
    let mut stack = Stack::new("manual-new-gate".into())
        .add(
            Storage::new("baseline".into()).build(),
            ResourceLifecycle::Frozen,
        )
        .add(
            Storage::new("old-archive".into()).build(),
            ResourceLifecycle::Frozen,
        )
        .build();
    stack.resources.get_mut("old-archive").unwrap().enabled_when = Some("oldEnabled".into());
    stack.inputs = vec![boolean_gate_input(
        "oldEnabled",
        "Old archive",
        "Create old archive.",
    )];
    let mut config = create_test_config("manual-new-gate", false);
    config.setup_run = true;
    config
        .input_values
        .insert("oldEnabled".into(), serde_json::json!(false));
    let state = run_to_completion(create_initial_state(stack.clone()), config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    let mut state: DeploymentState =
        serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
    let mut new_resource = Stack::new("manual-new-gate".into())
        .add(
            Storage::new("new-archive".into()).build(),
            ResourceLifecycle::Frozen,
        )
        .build()
        .resources
        .remove("new-archive")
        .unwrap();
    new_resource.enabled_when = Some("newEnabled".into());
    stack.resources.insert("new-archive".into(), new_resource);
    stack.inputs.push(boolean_gate_input(
        "newEnabled",
        "New archive",
        "Create new archive.",
    ));
    config
        .input_values
        .insert("oldEnabled".into(), serde_json::json!(true));
    config
        .input_values
        .insert("newEnabled".into(), serde_json::json!(true));
    start_update(&mut state, release_of("new-optional", stack));
    let state = rerun_setup(state, &config).await;
    let state = run_to_completion(state, config).await;
    assert_eq!(state.status, DeploymentStatus::Running, "{:?}", state.error);
    let resources = &state.stack_state.as_ref().unwrap().resources;
    // The explicit yes for the declined gate turns it on, like the new gate.
    for id in ["old-archive", "new-archive"] {
        assert_eq!(
            resources.get(id).unwrap().status,
            alien_core::ResourceStatus::Running,
            "{id}"
        );
    }
    let answers = &state
        .runtime_metadata
        .as_ref()
        .unwrap()
        .persisted_gate_answers;
    assert_eq!(answers.get("oldEnabled"), Some(&true));
    assert_eq!(answers.get("newEnabled"), Some(&true));
}

#[tokio::test]
async fn automatic_setup_can_decline_and_reenable_a_frozen_gate_after_checkpoint_reload() {
    let _vault = test_vault_env().await;
    let mut stack = Stack::new("automatic-gate".into())
        .add(
            Storage::new("archive".into()).build(),
            ResourceLifecycle::Frozen,
        )
        .build();
    stack.resources.get_mut("archive").unwrap().enabled_when = Some("archiveEnabled".into());
    stack.inputs = vec![boolean_gate_input(
        "archiveEnabled",
        "Archive",
        "Create archive storage.",
    )];
    let mut config = create_test_config("automatic-gate", false);
    config.stack_settings.setup_management = alien_core::SetupManagement::Automatic;
    config.setup_run = true;
    config
        .input_values
        .insert("archiveEnabled".into(), serde_json::json!(true));
    let mut state = run_to_completion(create_initial_state(stack.clone()), config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    config.setup_run = false;

    for (release, enabled) in [("declined", false), ("reenabled", true)] {
        state = serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
        config
            .input_values
            .insert("archiveEnabled".into(), serde_json::json!(enabled));
        start_update(&mut state, release_of(release, stack.clone()));
        state = run_to_completion(state, config.clone()).await;
        assert_eq!(state.status, DeploymentStatus::Running, "{:?}", state.error);
        assert_eq!(
            state
                .current_release
                .as_ref()
                .unwrap()
                .release_id
                .as_deref(),
            Some(release)
        );
        assert_eq!(
            state
                .runtime_metadata
                .as_ref()
                .unwrap()
                .persisted_gate_answers
                .get("archiveEnabled"),
            Some(&enabled)
        );
        let resource = state.stack_state.as_ref().unwrap().resources.get("archive");
        if enabled {
            assert_eq!(
                resource.unwrap().status,
                alien_core::ResourceStatus::Running
            );
        } else {
            assert!(resource
                .is_none_or(|resource| resource.status == alien_core::ResourceStatus::Deleted));
        }
    }
}

#[tokio::test]
async fn automatic_setup_applies_a_superseding_release_before_promoting_it() {
    let _vault = test_vault_env().await;
    for superseded_during in [
        DeploymentStatus::InitialSetup,
        DeploymentStatus::Provisioning,
    ] {
        let mut config = create_test_config("automatic-supersession", false);
        config.stack_settings.setup_management = alien_core::SetupManagement::Automatic;
        config.setup_run = true;
        let empty = Stack::new("automatic-supersession".into()).build();
        let mut state =
            run_to_completion(create_initial_state(empty.clone()), config.clone()).await;
        config.setup_run = false;
        start_update(&mut state, release_of("release-a", empty));
        for _ in 0..20 {
            if state.status == superseded_during {
                break;
            }
            state = crate::support::step(state, config.clone(), ClientConfig::Test, None)
                .await
                .unwrap()
                .state;
        }
        assert_eq!(state.status, superseded_during);
        let newer = Stack::new("automatic-supersession".into())
            .add(
                Storage::new("newer-archive".into()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        state.target_release = Some(release_of("release-b", newer));
        state = serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
        state = run_to_completion(state, config.clone()).await;
        assert_eq!(state.status, DeploymentStatus::Running, "{:?}", state.error);
        assert_eq!(
            state
                .current_release
                .as_ref()
                .unwrap()
                .release_id
                .as_deref(),
            Some("release-b")
        );
        assert_eq!(
            state.stack_state.as_ref().unwrap().resources["newer-archive"].status,
            alien_core::ResourceStatus::Running
        );
        assert!(state.target_release.is_none());
    }
}

#[tokio::test]
async fn automatic_azure_setup_rejects_missing_management_before_cloud_access() {
    let mut state = create_initial_state(Stack::new("automatic-azure".into()).build());
    state.platform = Platform::Azure;
    let mut config = create_test_config("automatic-azure", false);
    config.setup_run = true;
    config.stack_settings.setup_management = alien_core::SetupManagement::Automatic;
    let error = crate::support::step(
        state,
        config,
        ClientConfig::Azure(Box::new(alien_azure_clients::AzureClientConfig::mock())),
        None,
    )
    .await
    .expect_err("automatic setup must reject a missing management identity configuration");
    assert_eq!(error.code, "MISSING_CONFIGURATION");
    assert!(error.to_string().contains("install its runtime identity"));
}

/// The `ALIEN_SECRETS` hash of the deployed worker's saved config.
fn stored_secrets_hash(state: &DeploymentState, worker_id: &str) -> String {
    let worker = state.stack_state.as_ref().unwrap().resources[worker_id]
        .config
        .downcast_ref::<Worker>()
        .unwrap();
    let secrets: serde_json::Value =
        serde_json::from_str(&worker.environment["ALIEN_SECRETS"]).expect("ALIEN_SECRETS is JSON");
    secrets["hash"].as_str().expect("hash").to_string()
}

/// Gives the deployed worker the hash an older manager saved: a plain SHA-256 of the variables.
fn save_with_the_unkeyed_hash(state: &mut DeploymentState, worker_id: &str, unkeyed: &str) {
    let worker = state
        .stack_state
        .as_mut()
        .unwrap()
        .resources
        .get_mut(worker_id)
        .unwrap()
        .config
        .downcast_mut::<Worker>()
        .unwrap();
    let mut secrets: serde_json::Value =
        serde_json::from_str(&worker.environment["ALIEN_SECRETS"]).unwrap();
    secrets["hash"] = serde_json::json!(unkeyed);
    worker
        .environment
        .insert("ALIEN_SECRETS".to_string(), secrets.to_string());
}

fn unkeyed_hash_of(variables: &[EnvironmentVariable]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for variable in variables {
        hasher.update(format!("{}={}\n", variable.name, variable.value));
    }
    format!("env-{:x}", hasher.finalize())
}

fn keyed_config(secret_value: &str) -> DeploymentConfig {
    alien_deployment::set_ephemeral_secrets_digest_key();
    let mut config = create_test_config("replaced below", true);
    config
        .environment_variables
        .variables
        .iter_mut()
        .find(|variable| variable.name == "SECRET_VAR")
        .unwrap()
        .value = secret_value.to_string();
    config.environment_variables.hash =
        alien_deployment::environment_snapshot_hash(&config.environment_variables.variables)
            .unwrap();
    config
}

/// Deploys a worker that carries a secret, then saves it with the hash an older manager wrote.
async fn running_with_the_old_hash(worker_id: &str) -> DeploymentState {
    let config = keyed_config("secret_value");
    let stack = create_test_stack(&format!("{worker_id}-stack"), worker_id);
    let mut state = run_to_completion(create_initial_state(stack), config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert_eq!(
        stored_secrets_hash(&state, worker_id),
        config.environment_variables.hash
    );
    save_with_the_unkeyed_hash(
        &mut state,
        worker_id,
        &unkeyed_hash_of(&config.environment_variables.variables),
    );
    state
}

/// A deployment saved before the hash was keyed, with unchanged values, is not updated by the
/// next release step; its saved hash becomes the keyed one.
#[tokio::test]
async fn an_unchanged_environment_saved_with_the_old_hash_is_not_rolled() {
    let _vault = test_vault_env().await;
    let worker_id = "old-hash-unchanged-worker";
    let mut state = running_with_the_old_hash(worker_id).await;
    let config = keyed_config("secret_value");
    let sent_before =
        alien_infra::test_worker_configs_deployed(&format!("test:worker:{worker_id}"));

    let stack = create_test_stack(&format!("{worker_id}-stack"), worker_id);
    start_update(&mut state, release_of("rel_v2", stack));
    state = run_to_completion(state, config.clone()).await;

    assert_eq!(state.status, DeploymentStatus::Running);
    assert_eq!(
        state
            .current_release
            .as_ref()
            .unwrap()
            .release_id
            .as_deref(),
        Some("rel_v2")
    );
    assert_eq!(
        alien_infra::test_worker_configs_deployed(&format!("test:worker:{worker_id}")).len(),
        sent_before.len(),
        "no update operation reached the worker"
    );
    assert_eq!(
        stored_secrets_hash(&state, worker_id),
        config.environment_variables.hash,
        "the saved hash is now the keyed one"
    );
}

/// The same deployment with a changed secret does roll.
#[tokio::test]
async fn a_changed_value_saved_with_the_old_hash_is_rolled() {
    let _vault = test_vault_env().await;
    let worker_id = "old-hash-changed-worker";
    let mut state = running_with_the_old_hash(worker_id).await;
    let config = keyed_config("rotated_value");
    let sent_before =
        alien_infra::test_worker_configs_deployed(&format!("test:worker:{worker_id}"));

    let stack = create_test_stack(&format!("{worker_id}-stack"), worker_id);
    start_update(&mut state, release_of("rel_v2", stack));
    state = run_to_completion(state, config.clone()).await;

    assert_eq!(state.status, DeploymentStatus::Running);
    assert_eq!(
        alien_infra::test_worker_configs_deployed(&format!("test:worker:{worker_id}")).len(),
        sent_before.len() + 1,
        "one update operation reached the worker"
    );
    assert_eq!(
        stored_secrets_hash(&state, worker_id),
        config.environment_variables.hash
    );
}

fn monitoring_with_header(header: &str) -> alien_core::OtlpConfig {
    alien_core::OtlpConfig {
        logs_endpoint: "https://manager.test/v1/logs".to_string(),
        logs_auth_header: header.to_string(),
        metrics_endpoint: Some("https://manager.test/v1/metrics".to_string()),
        metrics_auth_header: None,
        resource_attributes: Default::default(),
    }
}

fn unkeyed_monitoring_hash(monitoring: &alien_core::OtlpConfig) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(monitoring.logs_auth_header.as_bytes());
    hasher.update(b"\0metrics\0");
    hasher.update(
        monitoring
            .metrics_auth_header
            .as_ref()
            .unwrap_or(&monitoring.logs_auth_header)
            .as_bytes(),
    );
    format!("{:x}", hasher.finalize())
}

fn stored_runtime_secrets_hash(state: &DeploymentState, worker_id: &str) -> String {
    let worker = state.stack_state.as_ref().unwrap().resources[worker_id]
        .config
        .downcast_ref::<Worker>()
        .unwrap();
    let secrets: serde_json::Value =
        serde_json::from_str(&worker.environment["ALIEN_RUNTIME_SECRETS"])
            .expect("ALIEN_RUNTIME_SECRETS is JSON");
    secrets["hash"].as_str().expect("hash").to_string()
}

fn save_with_the_unkeyed_runtime_hash(state: &mut DeploymentState, worker_id: &str, unkeyed: &str) {
    let worker = state
        .stack_state
        .as_mut()
        .unwrap()
        .resources
        .get_mut(worker_id)
        .unwrap()
        .config
        .downcast_mut::<Worker>()
        .unwrap();
    let mut secrets: serde_json::Value =
        serde_json::from_str(&worker.environment["ALIEN_RUNTIME_SECRETS"]).unwrap();
    secrets["hash"] = serde_json::json!(unkeyed);
    worker
        .environment
        .insert("ALIEN_RUNTIME_SECRETS".to_string(), secrets.to_string());
}

/// The monitoring headers' hash is upgraded the same way as the environment hash: unchanged
/// headers saved with the old hash do not roll the worker, a changed header does.
#[tokio::test]
async fn monitoring_headers_saved_with_the_old_hash_roll_only_when_they_change() {
    let _vault = test_vault_env().await;
    let worker_id = "old-monitoring-hash-worker";
    let stack_id = format!("{worker_id}-stack");
    let identifier = format!("test:worker:{worker_id}");
    let mut config = keyed_config("secret_value");
    config.monitoring = Some(monitoring_with_header("authorization=Bearer first"));

    let mut state = run_to_completion(
        create_initial_state(create_test_stack(&stack_id, worker_id)),
        config.clone(),
    )
    .await;
    assert_eq!(state.status, DeploymentStatus::Running);
    let keyed = stored_runtime_secrets_hash(&state, worker_id);
    let unkeyed = unkeyed_monitoring_hash(config.monitoring.as_ref().unwrap());
    assert_ne!(keyed, unkeyed, "the saved hash is keyed");
    save_with_the_unkeyed_runtime_hash(&mut state, worker_id, &unkeyed);
    let sent = alien_infra::test_worker_configs_deployed(&identifier).len();

    start_update(
        &mut state,
        release_of("rel_v2", create_test_stack(&stack_id, worker_id)),
    );
    state = run_to_completion(state, config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert_eq!(
        alien_infra::test_worker_configs_deployed(&identifier).len(),
        sent,
        "unchanged headers: no update operation"
    );
    assert_eq!(stored_runtime_secrets_hash(&state, worker_id), keyed);

    save_with_the_unkeyed_runtime_hash(&mut state, worker_id, &unkeyed);
    config.monitoring = Some(monitoring_with_header("authorization=Bearer second"));
    start_update(
        &mut state,
        release_of("rel_v3", create_test_stack(&stack_id, worker_id)),
    );
    state = run_to_completion(state, config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert_eq!(
        alien_infra::test_worker_configs_deployed(&identifier).len(),
        sent + 1,
        "a changed header: one update operation"
    );
    assert_ne!(stored_runtime_secrets_hash(&state, worker_id), keyed);
}

/// What a deployment reports to a control plane (its stack state and runtime metadata) carries
/// neither a secret nor the plain SHA-256 an observer could use to test guesses at one.
#[tokio::test]
async fn reported_state_holds_no_secret_and_no_unkeyed_hash_of_one() {
    let _vault = test_vault_env().await;
    const SECRET: &str = "canary-secret-6f1d0c2a";
    const HELD_PLAIN: &str = "canary-plain-9b4e7a13";
    const HEADER: &str = "authorization=Bearer canary-header-51c8d2e0";
    let worker_id = "canary-state-worker";

    let mut config = keyed_config(SECRET);
    config
        .environment_variables
        .variables
        .push(EnvironmentVariable {
            name: "HELD_PLAIN".to_string(),
            value: HELD_PLAIN.to_string(),
            var_type: EnvironmentVariableType::Plain,
            target_resources: None,
        });
    config.environment_variables.hash =
        alien_deployment::environment_snapshot_hash(&config.environment_variables.variables)
            .unwrap();
    config.monitoring = Some(monitoring_with_header(HEADER));

    let mut state = run_to_completion(
        create_initial_state(create_test_stack("canary-state-stack", worker_id)),
        config.clone(),
    )
    .await;
    assert_eq!(state.status, DeploymentStatus::Running);
    // The manager replaces the values it holds before it reports state.
    alien_deployment::redact_held_values(
        state.stack_state.as_mut().unwrap(),
        "dep:canary",
        &[("HELD_PLAIN".to_string(), HELD_PLAIN.to_string())],
    )
    .unwrap();

    let reported = serde_json::to_string(&(&state.stack_state, &state.runtime_metadata)).unwrap();
    let unkeyed_env = unkeyed_hash_of(&config.environment_variables.variables);
    let unkeyed_monitoring = unkeyed_monitoring_hash(config.monitoring.as_ref().unwrap());
    for (label, needle) in [
        ("the secret", SECRET.to_string()),
        ("the held plain value", HELD_PLAIN.to_string()),
        ("the monitoring header", HEADER.to_string()),
        ("the unkeyed environment hash", unkeyed_env.clone()),
        (
            "the unkeyed environment hash digits",
            unkeyed_env.trim_start_matches("env-").to_string(),
        ),
        ("the unkeyed monitoring hash", unkeyed_monitoring),
    ] {
        assert!(!reported.contains(&needle), "reported state holds {label}");
    }
    assert!(
        reported.contains("ALIEN_SECRETS") && reported.contains("ALIEN_RUNTIME_SECRETS"),
        "the workload settings that carry the keyed hashes are in the reported state"
    );
}

/// The test stack plus a second worker, `another-worker`, for variables aimed at it.
fn two_worker_stack(stack_id: &str, worker_id: &str) -> Stack {
    let mut stack = create_test_stack(stack_id, worker_id);
    let other = Worker::new("another-worker".to_string())
        .code(WorkerCode::Image {
            image: "test:latest".to_string(),
        })
        .permissions("default".to_string())
        .build();
    let mut entry = stack.resources[worker_id].clone();
    entry.config = alien_core::Resource::new(other);
    stack.resources.insert("another-worker".to_string(), entry);
    stack
}

/// A variable targeted at another resource is in the old snapshot hash but not in this
/// worker's keyed hash. A deployment saved with the old hash and unchanged values must still
/// not roll, and its saved hash becomes the one over the variables that apply to the worker.
#[tokio::test]
async fn an_old_hash_that_covers_a_variable_for_another_resource_is_not_rolled() {
    let _vault = test_vault_env().await;
    let worker_id = "old-hash-elsewhere-worker";
    let mut config = keyed_config("secret_value");
    config
        .environment_variables
        .variables
        .push(EnvironmentVariable {
            name: "ONLY_FOR_ANOTHER_WORKER".to_string(),
            value: "elsewhere".to_string(),
            var_type: EnvironmentVariableType::Plain,
            target_resources: Some(vec!["another-worker".to_string()]),
        });
    config.environment_variables.hash =
        alien_deployment::environment_snapshot_hash(&config.environment_variables.variables)
            .unwrap();
    let applicable: Vec<EnvironmentVariable> = config
        .environment_variables
        .variables
        .iter()
        .filter(|variable| {
            alien_core::environment_variable_applies(&variable.target_resources, worker_id)
        })
        .cloned()
        .collect();
    let keyed_for_worker = alien_deployment::environment_snapshot_hash(&applicable).unwrap();

    let stack = two_worker_stack(&format!("{worker_id}-stack"), worker_id);
    let mut state = run_to_completion(create_initial_state(stack), config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::Running);
    assert_eq!(stored_secrets_hash(&state, worker_id), keyed_for_worker);
    save_with_the_unkeyed_hash(
        &mut state,
        worker_id,
        &unkeyed_hash_of(&config.environment_variables.variables),
    );
    let sent_before =
        alien_infra::test_worker_configs_deployed(&format!("test:worker:{worker_id}"));

    let stack = two_worker_stack(&format!("{worker_id}-stack"), worker_id);
    start_update(&mut state, release_of("rel_v2", stack));
    state = run_to_completion(state, config.clone()).await;

    assert_eq!(state.status, DeploymentStatus::Running);
    assert_eq!(
        alien_infra::test_worker_configs_deployed(&format!("test:worker:{worker_id}")).len(),
        sent_before.len(),
        "no update operation reached the worker"
    );
    assert_eq!(stored_secrets_hash(&state, worker_id), keyed_for_worker);
}

/// `secret_reader_stack` as a release that a deployment is already running.
/// Every release reads `databasePassword` (written before the first one runs); with
/// `with_license` it also asks for a `licenseKey` that api reads. Setup owns the vault, so a
/// release can add a secret only to a vault that already exists.
fn secret_reader_release(release: &str, with_license: bool, web_version: &str) -> ReleaseInfo {
    let mut stack = secret_reader_stack(Some(vec!["api".to_string()]));
    if with_license {
        let mut license = database_password_input();
        license.id = "licenseKey".to_string();
        license.label = "License key".to_string();
        license.env[0].name = "LICENSE_KEY".to_string();
        license.env[0].target_resources = Some(vec!["api".to_string()]);
        stack.inputs.push(license);
    }
    let web = stack.resources["web"]
        .config
        .downcast_ref::<Worker>()
        .unwrap()
        .clone();
    let mut web = web;
    web.environment
        .insert("WEB_VERSION".to_string(), web_version.to_string());
    stack.resources["web"].config = alien_core::Resource::new(web);
    release_of(release, stack)
}

async fn running_secret_reader_v1(
    vault_env: &TestVaultEnv,
    config: &DeploymentConfig,
) -> DeploymentState {
    vault_env
        .customer_vault()
        .set_secret("database-password", "customer-only-value")
        .await
        .unwrap();
    let v1 = secret_reader_release("rel_v1", false, "1");
    let mut state = create_initial_state(v1.stack.clone());
    state.target_release = Some(v1);
    run_until_status(state, config.clone(), &[DeploymentStatus::Running]).await
}

#[tokio::test]
async fn update_moves_unrelated_resources_while_a_new_secret_is_missing() {
    let vault_env = test_vault_env().await;
    let config = create_test_config("hash_v1", false);
    let mut state = running_secret_reader_v1(&vault_env, &config).await;
    let api_v1 = without_ready_checks(&state.stack_state.as_ref().unwrap().resources["api"]);

    let v2 = secret_reader_release("rel_v2", true, "2");
    start_update(&mut state, v2.clone());
    let waiting = run_until_waiting_and(state, config.clone(), |state| {
        worker_environment(state, "web")
            .get("WEB_VERSION")
            .map(String::as_str)
            == Some("2")
            && resource_status(state, "web") == Some(alien_core::ResourceStatus::Running)
    })
    .await;

    assert_eq!(waiting_for_secrets(&waiting), vec!["api", "jobs"]);
    assert_eq!(
        without_ready_checks(&waiting.stack_state.as_ref().unwrap().resources["api"]),
        api_v1,
        "api keeps serving what it started with"
    );
    assert_eq!(
        waiting
            .current_release
            .as_ref()
            .and_then(|r| r.release_id.as_deref()),
        Some("rel_v1")
    );

    vault_env
        .customer_vault()
        .set_secret("license-key", "customer-only-value")
        .await
        .unwrap();
    let (running, _) = run_to_running_after_secrets_written(waiting, config).await;
    assert_eq!(running.current_release, Some(v2));
    assert!(worker_environment(&running, "api").contains_key(alien_core::ENV_ALIEN_SECRETS));
}

#[tokio::test]
async fn unrelated_failure_while_an_update_waits_fails_the_update() {
    let vault_env = test_vault_env().await;
    let config = create_test_config("hash_v1", false);
    let mut state = running_secret_reader_v1(&vault_env, &config).await;

    let mut v2 = secret_reader_release("rel_v2", true, "2");
    let mut web = v2.stack.resources["web"]
        .config
        .downcast_ref::<Worker>()
        .unwrap()
        .clone();
    web.environment
        .insert("SIMULATE_UPDATE_FAILURE".to_string(), "true".to_string());
    v2.stack.resources["web"].config = alien_core::Resource::new(web);
    start_update(&mut state, v2);
    let failed = run_until_status(
        state,
        config,
        &[DeploymentStatus::UpdateFailed, DeploymentStatus::Running],
    )
    .await;
    assert_eq!(failed.status, DeploymentStatus::UpdateFailed);
}

#[tokio::test]
async fn a_newer_release_is_taken_while_waiting_for_a_secret() {
    let vault_env = test_vault_env().await;
    let config = create_test_config("hash_v1", false);
    let mut state = running_secret_reader_v1(&vault_env, &config).await;
    start_update(&mut state, secret_reader_release("rel_v2", true, "2"));
    let mut waiting = run_until_waiting_and(state, config.clone(), |_| true).await;

    // The vendor ships a release that no longer asks for the secret.
    let v3 = secret_reader_release("rel_v3", false, "3");
    waiting.target_release = Some(v3.clone());
    let (running, _) = run_to_running_after_secrets_written(waiting, config).await;
    assert_eq!(running.current_release, Some(v3));
    assert!(waiting_for_secrets(&running).is_empty());
}

#[test]
fn a_wait_that_stepped_an_update_fails_as_an_update() {
    use alien_deployment::runner::failed_status_for_deployment_state;
    let mut state = create_initial_state(secret_reader_stack(None));
    state.status = DeploymentStatus::WaitingForSecrets;
    state.runtime_metadata = Some(alien_core::RuntimeMetadata::default());
    assert_eq!(
        failed_status_for_deployment_state(&state),
        DeploymentStatus::ProvisioningFailed
    );
    state
        .runtime_metadata
        .as_mut()
        .unwrap()
        .pending_prepared_stack = Some(secret_reader_stack(None));
    assert_eq!(
        failed_status_for_deployment_state(&state),
        DeploymentStatus::UpdateFailed
    );
}
