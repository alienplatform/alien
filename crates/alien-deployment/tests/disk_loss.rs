//! An update or a delete that would lose a container's disks stops before anything is touched,
//! through the real steps. The rule itself is tested beside it, in `src/disk_loss.rs`.
mod support;

use alien_core::{
    CapacityGroup, CapacityGroupScalePolicy, ClientConfig, ComputeChoiceRange, ComputeCluster,
    ComputePoolSelection, ComputeSettings, Container, ContainerCode, ContainerOutputs,
    DeletionPolicy, DeploymentConfig, DeploymentState, DeploymentStatus,
    EnvironmentVariablesSnapshot, MachineProfile, PermissionProfile, PersistentStorage, Platform,
    ReleaseInfo, ResourceLifecycle, ResourceOutputs, ResourceSpec, ResourceStatus, Stack,
    StackInputDefinition, StackResourceState, StackSettings, StackState, VolumeBackups,
};

fn spec(value: &str) -> ResourceSpec {
    ResourceSpec {
        min: value.into(),
        desired: value.into(),
    }
}

/// One pool that may run no machine, and one persistent container on it behind an input.
fn declared(backups_on: bool) -> Stack {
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
            backups: VolumeBackups {
                enabled: backups_on,
                ..Default::default()
            },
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

/// A finished install whose container has one disk, about to take the step of `status`.
async fn install(status: DeploymentStatus, backups_on: bool) -> DeploymentState {
    let metadata = alien_deployment::prepare_direct_setup_update(
        declared(backups_on),
        &StackState::new(Platform::Aws),
        &config(true),
        &client(),
        &Default::default(),
    )
    .await
    .expect("setup preparation");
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
        if id == "telemetry" {
            let outputs: ContainerOutputs = serde_json::from_value(serde_json::json!({
                "name": "telemetry",
                "status": "running",
                "currentReplicas": 1,
                "desiredReplicas": 1,
                "internalDns": "telemetry.svc",
                "replicas": [],
                "volumes": [{ "ordinal": 0, "volumeId": "disk-0", "zone": "zone-a" }],
                "volumeBackups": { "state": if backups_on { "active" } else { "disabled" } },
            }))
            .expect("container outputs");
            resource.outputs = Some(ResourceOutputs::new(outputs));
        }
        state.resources.insert(id.clone(), resource);
    }
    let release = ReleaseInfo {
        release_id: Some("release".into()),
        version: None,
        description: None,
        stack: declared(backups_on),
        signed: None,
        signer_lists: Vec::new(),
    };
    DeploymentState {
        status,
        platform: Platform::Aws,
        current_release: Some(release.clone()),
        target_release: Some(release),
        stack_state: Some(state),
        error: None,
        environment_info: None,
        runtime_metadata: Some(metadata),
        retry_requested: false,
        protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
    }
}

#[tokio::test]
async fn an_update_that_drops_a_container_without_backups_is_refused_and_the_next_one_goes_through()
{
    let current = install(DeploymentStatus::UpdatePending, false).await;
    let refused = crate::support::step(current.clone(), config(false), client(), None)
        .await
        .err()
        .expect("the update must be refused");
    assert_eq!(refused.code, "UPDATE_WOULD_LOSE_DISKS");
    assert!(
        refused.message.contains("backups are off for 'telemetry'"),
        "{}",
        refused.message
    );

    // The runner records the failure on the state it had. A release that keeps the container
    // then goes through, as an accepted retry does.
    let mut failed = current;
    failed.status = DeploymentStatus::UpdateFailed;
    failed.error = Some(refused.into_generic());
    failed.retry_requested = true;
    let again = crate::support::step(failed, config(true), client(), None)
        .await
        .expect("retry")
        .state;
    assert_eq!(again.status, DeploymentStatus::UpdatePending);
    let updating = crate::support::step(again, config(true), client(), None)
        .await
        .expect("a release that keeps the container")
        .state;
    assert_eq!(updating.status, DeploymentStatus::Updating);
}

#[tokio::test]
async fn an_update_that_drops_a_container_with_active_backups_goes_through() {
    let current = install(DeploymentStatus::UpdatePending, true).await;
    let updating = crate::support::step(current, config(false), client(), None)
        .await
        .expect("a final snapshot is taken")
        .state;
    assert_eq!(updating.status, DeploymentStatus::Updating);
}

/// A setup update prepares its own target and hands it to provisioning: it never takes the step
/// that an ordinary update is checked in.
#[tokio::test]
async fn a_setup_update_that_drops_a_container_without_backups_is_refused_too() {
    for backups_on in [false, true] {
        let mut current = install(DeploymentStatus::UpdatePending, backups_on).await;
        // What the command line calls before it runs setup again.
        let prepared = alien_deployment::prepare_direct_setup_update(
            declared(backups_on),
            current.stack_state.as_ref().unwrap(),
            &config(false),
            &client(),
            current.runtime_metadata.as_ref().unwrap(),
        )
        .await;
        // The manager's own setup update.
        current.runtime_metadata.as_mut().unwrap().automatic_setup = true;
        let stepped = crate::support::step(current, config(false), client(), None).await;
        if backups_on {
            prepared.expect("a final snapshot is taken");
            assert_eq!(
                stepped.expect("a final snapshot is taken").state.status,
                DeploymentStatus::InitialSetup
            );
        } else {
            assert_eq!(prepared.unwrap_err().code, "UPDATE_WOULD_LOSE_DISKS");
            assert_eq!(
                stepped.err().expect("must be refused").code,
                "UPDATE_WOULD_LOSE_DISKS"
            );
        }
    }
}

#[tokio::test]
async fn a_delete_that_keeps_data_is_refused_also_when_tried_again_and_an_erase_is_not() {
    for (status, retry) in [
        (DeploymentStatus::DeletePending, false),
        (DeploymentStatus::DeleteFailed, true),
    ] {
        let mut current = install(status, false).await;
        current.retry_requested = retry;
        let refused = crate::support::step(current.clone(), config(true), client(), None)
            .await
            .err()
            .expect("the delete must be refused");
        assert_eq!(refused.code, "DELETE_WOULD_LOSE_DISKS");

        current.runtime_metadata.as_mut().unwrap().deletion_policy = DeletionPolicy::Erase;
        let erased = crate::support::step(current, config(true), client(), None).await;
        assert!(
            !matches!(&erased, Err(error) if error.code == "DELETE_WOULD_LOSE_DISKS"),
            "an erase asks for exactly this"
        );
    }
}
