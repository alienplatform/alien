//! Turning an input off and on changes the machines of the pool behind it, through the real
//! preparation and update steps. A plain release doesn't.
mod support;

use alien_core::{
    CapacityGroup, CapacityGroupScalePolicy, ClientConfig, ComputeChoiceRange, ComputeCluster,
    ComputePoolSelection, ComputeSettings, Container, ContainerCode, ContainerOutputs, DeploymentConfig,
    DeploymentState, DeploymentStatus, EnvironmentVariablesSnapshot, InitialSetupAuthority,
    MachineProfile, PermissionProfile, PersistentStorage, Platform, ReleaseInfo, ResourceLifecycle, ResourceOutputs,
    ResourceSpec, ResourceStatus, RuntimeMetadata, SetupUpdateAuthorization, Stack,
    StackInputDefinition, StackResourceState, StackSettings, StackState,
};

fn spec(value: &str) -> ResourceSpec {
    ResourceSpec {
        min: value.into(),
        desired: value.into(),
    }
}

/// One pool that may run no machine, and one persistent container on it behind an input.
fn declared() -> Stack {
    let telemetry = Container::new("telemetry".into())
        .cluster("compute".into())
        .pool("extra".into())
        .code(ContainerCode::Image {
            image: "example.com/telemetry:latest".into(),
        })
        .cpu(spec("1"))
        .memory(spec("1Gi"))
        .replicas(1)
        .stateful(true)
        .persistent_storage(PersistentStorage {
            size: "10Gi".into(),
            mount_path: "/data".into(),
            backups: Default::default(),
            encryption_key: None,
        })
        .permissions("app".into())
        .build();
    Stack::new("idle-pool".into())
        .inputs(vec![StackInputDefinition::deployer_boolean(
            "telemetryEnabled",
            "Telemetry",
            "Keep telemetry in this environment",
            Some(false),
        )])
        .permission("app", PermissionProfile::new())
        .add(
            ComputeCluster::new("compute".into())
                .capacity_group(CapacityGroup {
                    group_id: "extra".into(),
                    instance_type: None,
                    profile: Some(MachineProfile {
                        cpu: "1".into(),
                        memory_bytes: 2 << 30,
                        ephemeral_storage_bytes: 20 << 30,
                        architecture: None,
                        gpu: None,
                        data_disk: None,
                    }),
                    min_size: 0,
                    max_size: 0,
                    scale_policy: Some(CapacityGroupScalePolicy::Fixed {
                        machines: ComputeChoiceRange {
                            min: 0,
                            max: 5,
                            default: 0,
                        },
                    }),
                    nested_virtualization: None,
                    data_disk_gib_range: None,
                })
                .build(),
            ResourceLifecycle::Frozen,
        )
        .add_enabled_when(telemetry, ResourceLifecycle::Live, "telemetryEnabled")
        .build()
}

fn config(enabled: bool) -> DeploymentConfig {
    let mut config = DeploymentConfig::builder()
        .stack_settings(StackSettings {
            compute: Some(ComputeSettings {
                containers: Default::default(),
                pools: [(
                    "extra".to_string(),
                    ComputePoolSelection::Fixed {
                        machines: 1,
                        machine: Some("m7i.large".into()),
                        failure_domains: None,
                        data_disk_gib: None,
                    },
                )]
                .into_iter()
                .collect(),
            }),
            ..Default::default()
        })
        .environment_variables(EnvironmentVariablesSnapshot {
            variables: vec![],
            hash: String::new(),
            created_at: String::new(),
        })
        .compute_backend(alien_core::ComputeBackend::Horizon(
            alien_core::HorizonConfig {
                url: "https://containers.example.invalid".into(),
                horizon_machine_image: None,
                clusters: Default::default(),
            },
        ))
        .external_bindings(Default::default())
        .allow_frozen_changes(false)
        .build();
    config
        .input_values
        .insert("telemetryEnabled".into(), serde_json::json!(enabled));
    config
}

fn client() -> ClientConfig {
    ClientConfig::Local {
        state_directory: "/unused".into(),
    }
}

async fn installed(enabled: bool) -> RuntimeMetadata {
    alien_deployment::prepare_direct_setup_update(
        declared(),
        &StackState::new(Platform::Aws),
        &config(enabled),
        &client(),
        &Default::default(),
    )
    .await
    .expect("setup preparation")
}

/// The pool's counts, and the zones a persistent container pins it to.
fn pool(stack: &Stack) -> (u32, u32, Option<u8>) {
    let cluster = stack.resources["compute"]
        .config
        .downcast_ref::<ComputeCluster>()
        .expect("the cluster");
    let group = &cluster.capacity_groups[0];
    let zones = cluster.failure_domain_spread.get("extra").copied();
    (group.min_size, group.max_size, zones)
}

/// What a running container with one disk and its backups in place reports.
fn container_with_a_backed_up_disk(id: &str) -> ContainerOutputs {
    serde_json::from_value(serde_json::json!({
        "name": id,
        "status": "running",
        "currentReplicas": 1,
        "desiredReplicas": 1,
        "internalDns": format!("{id}.svc"),
        "replicas": [],
        "volumes": [{ "ordinal": 0, "volumeId": "disk-0", "zone": "zone-a" }],
        "volumeBackups": { "state": "active" },
    }))
    .expect("container outputs")
}

/// The state of an install that finished with `stack`.
fn running(stack: &Stack) -> StackState {
    let mut state = StackState::new(Platform::Aws);
    for (id, entry) in stack.resources() {
        let mut resource = StackResourceState::new_pending(
            entry.config.resource_type().to_string(),
            entry.config.clone(),
            Some(entry.lifecycle),
            entry.dependencies.clone(),
        );
        resource.status = ResourceStatus::Running;
        resource.internal_state = Some(serde_json::json!({}));
        if entry.config.downcast_ref::<Container>().is_some() {
            resource.outputs = Some(ResourceOutputs::new(container_with_a_backed_up_disk(id)));
        }
        state.resources.insert(id.clone(), resource);
    }
    state
}

/// Runs the update step to `target` on an install that finished with `metadata`.
async fn update_to(
    metadata: RuntimeMetadata,
    target: Stack,
    config: DeploymentConfig,
) -> alien_deployment::Result<RuntimeMetadata> {
    let state = running(metadata.prepared_stack.as_ref().unwrap());
    let updated = update_state(metadata, state, target, config).await?;
    Ok(updated.runtime_metadata.unwrap())
}

/// Runs the update step to `target` on an install with these resources.
async fn update_state(
    metadata: RuntimeMetadata,
    stack_state: StackState,
    target: Stack,
    config: DeploymentConfig,
) -> alien_deployment::Result<DeploymentState> {
    let release = |stack| ReleaseInfo {
        release_id: Some("release".into()),
        version: None,
        description: None,
        stack,
        signed: None,
        signer_lists: Vec::new(),
    };
    let current = DeploymentState {
        status: DeploymentStatus::UpdatePending,
        platform: Platform::Aws,
        current_release: Some(release(declared())),
        target_release: Some(release(target)),
        stack_state: Some(stack_state),
        error: None,
        environment_info: None,
        runtime_metadata: Some(metadata),
        retry_requested: false,
        protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
    };
    let updated = crate::support::step(current, config, client(), None)
        .await?
        .state;
    assert_eq!(updated.status, DeploymentStatus::Updating);
    Ok(updated)
}

/// The same release again, its target saved as the next baseline without running cloud
/// controllers.
async fn update(metadata: RuntimeMetadata, enabled: bool) -> RuntimeMetadata {
    let mut metadata = update_to(metadata, declared(), config(enabled))
        .await
        .expect("changing the input needs no setup");
    metadata.prepared_stack = metadata.pending_prepared_stack.take();
    metadata
}

#[tokio::test]
async fn an_input_turned_off_and_on_moves_its_pool_between_zero_and_the_chosen_count() {
    let mut metadata = installed(false).await;
    let (min, max, _) = pool(metadata.prepared_stack.as_ref().unwrap());
    assert_eq!((min, max), (0, 1), "a new install with the input off");

    // The second `false` and the second `true` are plain releases.
    for (enabled, expected) in [(false, 0), (true, 1), (true, 1), (false, 0), (false, 0)] {
        metadata = update(metadata, enabled).await;
        let stack = metadata.prepared_stack.as_ref().unwrap();
        assert_eq!(stack.resources.contains_key("telemetry"), enabled);
        let (min, max, zones) = pool(stack);
        assert_eq!((min, max), (expected, 1), "input {enabled}");
        assert_eq!(zones, Some(1), "the pool stays in its volume's zone");
    }
}

#[tokio::test]
async fn a_plain_release_keeps_the_idle_machine_an_older_install_runs() {
    let mut metadata = installed(false).await;
    metadata
        .prepared_stack
        .as_mut()
        .and_then(|stack| stack.resources.get_mut("compute"))
        .and_then(|entry| entry.config.downcast_mut::<ComputeCluster>())
        .expect("the cluster")
        .capacity_groups[0]
        .min_size = 1;

    metadata = update(metadata, false).await;
    let (min, max, _) = pool(metadata.prepared_stack.as_ref().unwrap());
    assert_eq!((min, max), (1, 1));
}

/// The release with a second pool, `added`, and the choice setup sends for it.
fn with_an_added_pool() -> (Stack, DeploymentConfig) {
    let mut target = declared();
    let cluster = target
        .resources
        .get_mut("compute")
        .and_then(|entry| entry.config.downcast_mut::<ComputeCluster>())
        .expect("the cluster");
    let mut added = cluster.capacity_groups[0].clone();
    added.group_id = "added".into();
    added.scale_policy = Some(CapacityGroupScalePolicy::Fixed {
        machines: ComputeChoiceRange {
            min: 1,
            max: 1,
            default: 1,
        },
    });
    cluster.capacity_groups.push(added);
    let mut config = config(false);
    let pools = &mut config.stack_settings.compute.as_mut().unwrap().pools;
    let chosen = pools["extra"].clone();
    pools.insert("added".into(), chosen);
    (target, config)
}

fn authorized(before: &Stack, registered: &Stack) -> SetupUpdateAuthorization {
    SetupUpdateAuthorization {
        nonce: "rerun".into(),
        baseline_frozen_digest: before.setup_update_digest(),
        target_frozen_digest: registered.setup_update_digest(),
        release_id: "release".into(),
        setup_target: "target".into(),
        setup_fingerprint: "fingerprint".into(),
        setup_fingerprint_version: 1,
    }
}

/// A release that adds a pool needs setup again. Setup prepares every count as chosen and records
/// the installed stack, where the idle pool is already at zero. The update must accept that record.
#[tokio::test]
async fn setup_run_again_for_a_new_pool_is_accepted_while_another_pool_is_at_zero() {
    let (target, config) = with_an_added_pool();
    let mut metadata = installed(false).await;
    let before = metadata.prepared_stack.clone().unwrap();
    assert_eq!(pool(&before).0, 0);
    update_to(metadata.clone(), target.clone(), config.clone())
        .await
        .expect_err("a new pool needs setup");

    let mut registered = alien_preflights::runner::PreflightRunner::new()
        .apply_mutations(target.clone(), &running(&before), &config)
        .await
        .expect("setup prepares the release");
    alien_core::remove_declined_live_resources(&mut registered, &["telemetry".to_string()]);
    metadata.setup_update_authorization = Some(authorized(&before, &registered));
    let updated = update_to(metadata, target, config)
        .await
        .expect("setup ran again for this release");
    let stack = updated.pending_prepared_stack.as_ref().unwrap();
    assert_eq!(pool(stack).0, 0, "the idle pool stays at zero");
}

/// Registration prepares every count as chosen. The first setup step lowers the idle pool before
/// anything is created, whether setup created the resources or left them to Alien.
#[tokio::test]
async fn the_first_setup_step_of_a_registered_install_lowers_its_idle_pool() {
    let config = config(false);
    let mut registered = alien_preflights::runner::PreflightRunner::new()
        .apply_mutations(declared(), &StackState::new(Platform::Aws), &config)
        .await
        .expect("registration prepares the release");
    alien_core::remove_declined_live_resources(&mut registered, &["telemetry".to_string()]);
    assert_eq!(pool(&registered).0, 1, "registration prepares every count");
    // The cluster alone: the local client has no controller for the cloud resources around it.
    registered.resources.retain(|id, _| id == "compute");
    registered.resources["compute"].dependencies.clear();

    for authority in [
        InitialSetupAuthority::ImportedHandoff,
        InitialSetupAuthority::DirectSetup,
    ] {
        let current = DeploymentState {
            status: DeploymentStatus::InitialSetup,
            platform: Platform::Aws,
            current_release: None,
            target_release: None,
            stack_state: Some(StackState::new(Platform::Aws)),
            error: None,
            environment_info: None,
            runtime_metadata: Some(RuntimeMetadata {
                prepared_stack: Some(registered.clone()),
                first_setup_machines_unselected: true,
                initial_setup_authority: authority,
                automatic_setup: authority == InitialSetupAuthority::DirectSetup,
                ..Default::default()
            }),
            retry_requested: false,
            protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        // The client reaches no cloud, so the cluster fails. The step still saves its plan.
        let stepped = crate::support::step(current, config.clone(), client(), None)
            .await
            .expect("the step reports its result")
            .state;
        let metadata = stepped.runtime_metadata.unwrap();
        let stack = metadata.prepared_stack.as_ref().unwrap();
        assert_eq!(pool(stack).0, 0, "{authority:?}");
    }
}

/// What a setup import records for `stack` with the input off, before anything is created.
async fn registered_by_setup(stack: Stack, config: &DeploymentConfig) -> RuntimeMetadata {
    let mut registered = alien_preflights::runner::PreflightRunner::new()
        .apply_mutations(stack, &StackState::new(Platform::Aws), config)
        .await
        .expect("registration prepares the release");
    alien_core::remove_declined_live_resources(&mut registered, &["telemetry".to_string()]);
    RuntimeMetadata {
        prepared_stack: Some(registered),
        first_setup_machines_unselected: true,
        initial_setup_authority: InitialSetupAuthority::ImportedHandoff,
        ..Default::default()
    }
}

/// An embedding platform that records the imported release as current starts the first rollout at
/// UpdatePending, so the setup step above never runs. The registered cluster has no machines yet:
/// it is still a new install, and its idle pool starts at zero.
#[tokio::test]
async fn the_first_rollout_of_a_registered_install_lowers_its_idle_pool() {
    let config = config(false);
    let metadata = registered_by_setup(declared(), &config).await;
    let registered = metadata.prepared_stack.clone().unwrap();
    assert_eq!(pool(&registered).0, 1, "registration prepares every count");

    // The marker stays on an install that never ran the setup step, so the cluster decides.
    for (cluster_status, expected) in [
        (ResourceStatus::Provisioning, 0),
        (ResourceStatus::Running, 1),
    ] {
        let mut state = running(&registered);
        state.resources.get_mut("compute").unwrap().status = cluster_status;
        let updated = update_state(metadata.clone(), state, declared(), config.clone())
            .await
            .expect("the first rollout needs no more setup");
        let stack_state = updated.stack_state.as_ref().unwrap();
        let metadata = updated.runtime_metadata.as_ref().unwrap();
        let target = metadata.pending_prepared_stack.as_ref().unwrap();
        assert_eq!(pool(target).0, expected, "{cluster_status:?}: the target");
        let cluster = stack_state.resources["compute"]
            .config
            .downcast_ref::<ComputeCluster>()
            .expect("the cluster");
        assert_eq!(
            cluster.capacity_groups[0].min_size, expected,
            "{cluster_status:?}: the registered cluster"
        );
    }
}

/// The stored stack keeps the counts setup registered until a rollout succeeds. The retry of one
/// that failed after it created the cluster must leave the idle pool at zero.
#[tokio::test]
async fn a_retry_of_a_failed_first_rollout_leaves_the_idle_pool_at_zero() {
    let config = config(false);
    let metadata = registered_by_setup(declared(), &config).await;
    let mut state = running(metadata.prepared_stack.as_ref().unwrap());
    state.resources.get_mut("compute").unwrap().status = ResourceStatus::Provisioning;
    let mut failed = update_state(metadata, state, declared(), config.clone())
        .await
        .expect("the first rollout");
    let mut state = failed.stack_state.take().unwrap();
    state.resources.get_mut("compute").unwrap().status = ResourceStatus::Running;

    let retried = update_state(failed.runtime_metadata.unwrap(), state, declared(), config)
        .await
        .expect("the retry");
    let target = retried.runtime_metadata.unwrap().pending_prepared_stack;
    assert_eq!(pool(&target.unwrap()).0, 0);
}

/// Setup that runs again before the first rollout created the cluster is authorized for the digest
/// of the registered stack, counts included.
#[tokio::test]
async fn setup_run_again_before_the_first_rollout_is_accepted() {
    let (target, target_config) = with_an_added_pool();
    let mut metadata = registered_by_setup(declared(), &config(false)).await;
    let before = metadata.prepared_stack.clone().unwrap();
    let registered = registered_by_setup(target.clone(), &target_config)
        .await
        .prepared_stack
        .unwrap();
    metadata.setup_update_authorization = Some(authorized(&before, &registered));
    let mut state = running(&before);
    state.resources.get_mut("compute").unwrap().status = ResourceStatus::Provisioning;

    let updated = update_state(metadata, state, target, target_config)
        .await
        .expect("setup ran again for this release");
    let stack = updated.runtime_metadata.unwrap().pending_prepared_stack;
    assert_eq!(pool(&stack.unwrap()).0, 0, "the idle pool starts at zero");
}
