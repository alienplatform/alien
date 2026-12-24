//! Turning an input off and on changes the machines of the pool behind it, through the real
//! preparation and update steps. A plain release doesn't.
mod support;

use alien_core::{
    CapacityGroup, CapacityGroupScalePolicy, ClientConfig, ComputeChoiceRange, ComputeCluster,
    ComputePoolSelection, ComputeSettings, Container, ContainerCode, DeploymentConfig,
    DeploymentState, DeploymentStatus, EnvironmentVariablesSnapshot, MachineProfile,
    PermissionProfile, PersistentStorage, Platform, ReleaseInfo, ResourceLifecycle, ResourceSpec,
    ResourceStatus, RuntimeMetadata, Stack, StackInputDefinition, StackResourceState,
    StackSettings, StackState,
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

/// Runs the update step on an install that finished with `metadata`, and saves its target as
/// the next baseline without running cloud controllers.
async fn update(mut metadata: RuntimeMetadata, enabled: bool) -> RuntimeMetadata {
    let mut state = StackState::new(Platform::Aws);
    for (id, entry) in metadata.prepared_stack.as_ref().unwrap().resources() {
        let mut resource = StackResourceState::new_pending(
            entry.config.resource_type().to_string(),
            entry.config.clone(),
            Some(entry.lifecycle),
            entry.dependencies.clone(),
        );
        resource.status = ResourceStatus::Running;
        resource.internal_state = Some(serde_json::json!({}));
        state.resources.insert(id.clone(), resource);
    }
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
        target_release: Some(release(declared())),
        stack_state: Some(state),
        error: None,
        environment_info: None,
        runtime_metadata: Some(metadata),
        retry_requested: false,
        protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
    };
    let updated = crate::support::step(current, config(enabled), client(), None)
        .await
        .expect("changing the input needs no setup")
        .state;
    assert_eq!(updated.status, DeploymentStatus::Updating);
    metadata = updated.runtime_metadata.unwrap();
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
