//! The digest a setup registration records for a release's target stack equals the digest the
//! update's deployment-time preflights compute for the same release, for an installed stack.
//! The registration prepares the target from an empty stack state; the update prepares it from
//! the installed one.

use alien_core::{
    ClientConfig, SetupUpdateAuthorization,
    permissions::{PermissionProfile, PermissionsConfig},
    AwsManagementConfig, ComputePoolSelection, ComputeSettings, Container, ContainerCode,
    DeploymentConfig, EnvironmentVariablesSnapshot, ExternalBindings, ManagementConfig, Platform,
    ResourceLifecycle, ResourceSpec, ServiceAccount, Stack, StackResourceState, StackSettings,
    StackState, Storage,
};
use alien_preflights::runner::PreflightRunner;

fn container() -> Container {
    Container::new("api".to_string())
        .code(ContainerCode::Image {
            image: "api:1".to_string(),
        })
        .cpu(ResourceSpec {
            min: "1".to_string(),
            desired: "1".to_string(),
        })
        .memory(ResourceSpec {
            min: "1Gi".to_string(),
            desired: "1Gi".to_string(),
        })
        .port(8080)
        .permissions("star".to_string())
        .build()
}

/// The installed release, or the next one that adds Frozen storage and a service account and
/// widens the `star` profile.
fn release(next: bool) -> Stack {
    let mut star = PermissionProfile::new().global(["storage/data-read"]);
    let mut builder = Stack::new("test-stack".to_string())
        .add(container(), ResourceLifecycle::Live);
    if next {
        star = PermissionProfile::new()
            .global(["storage/data-read", "storage/data-write"])
            .resource("files", ["storage/data-write"]);
        builder = builder
            .add(Storage::new("files".into()).build(), ResourceLifecycle::Frozen)
            .add(
                ServiceAccount::new("prefect-worker-sa".into()).build(),
                ResourceLifecycle::Frozen,
            );
    }
    builder
        .permissions(PermissionsConfig::new().with_profile("star", star))
        .build()
}

fn config(machine: &str) -> DeploymentConfig {
    DeploymentConfig::builder()
        .stack_settings(StackSettings {
            compute: Some(ComputeSettings {
                pools: [(
                    "general".to_string(),
                    ComputePoolSelection::Autoscale {
                        min: 1,
                        max: 2,
                        machine: Some(machine.to_string()),
                        failure_domains: None,
                        data_disk_gib: None,
                    },
                )]
                .into(),
                containers: Default::default(),
            }),
            ..StackSettings::default()
        })
        .management_config(ManagementConfig::Aws(AwsManagementConfig {
            managing_role_arn: "arn:aws:iam::111122223333:role/alien-management".to_string(),
        }))
        .environment_variables(EnvironmentVariablesSnapshot {
            variables: Vec::new(),
            hash: String::new(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
        })
        .compute_backend(alien_core::ComputeBackend::Horizon(
            alien_core::HorizonConfig {
                url: "https://containers.example.invalid".into(),
                horizon_machine_image: None,
                clusters: Default::default(),
            },
        ))
        .allow_frozen_changes(false)
        .external_bindings(ExternalBindings::default())
        .build()
}

fn installed_state(prepared: &Stack) -> StackState {
    let mut state = StackState::new(Platform::Aws);
    for (id, entry) in &prepared.resources {
        state.resources.insert(
            id.clone(),
            StackResourceState::new_pending(
                entry.config.resource_type().to_string(),
                entry.config.clone(),
                Some(entry.lifecycle),
                entry.dependencies.clone(),
            ),
        );
    }
    state
}

/// An AWS install from before machine workloads read secrets from the vault has no grant for
/// them. The release's setup registration prepares its target as a setup re-run, with the
/// grant; the update it authorizes must prepare the same target.
#[tokio::test]
async fn an_authorized_setup_update_passes_the_deployment_time_preflights() {
    let runner = PreflightRunner::new();
    let cfg = config("m6g.large");
    let legacy_state = installed_state(
        &Stack::new("legacy".to_string())
            .add(Storage::new("legacy".into()).build(), ResourceLifecycle::Frozen)
            .build(),
    );
    let installed = runner
        .apply_mutations(release(false), &legacy_state, &cfg)
        .await
        .expect("install prepares");
    let state = installed_state(&installed);
    let recorded = runner
        .apply_mutations(release(true), &StackState::new(Platform::Aws), &cfg)
        .await
        .expect("recording prepares");
    let authorization = SetupUpdateAuthorization {
        nonce: "n".into(),
        baseline_frozen_digest: installed.setup_update_digest(),
        target_frozen_digest: recorded.setup_update_digest(),
        release_id: "release".into(),
        setup_target: "target".into(),
        setup_fingerprint: "artifact".into(),
        setup_fingerprint_version: 1,
    };
    let client = ClientConfig::Local {
        state_directory: "/unused".into(),
    };
    let (prepared, _, authorized) = runner
        .run_deployment_time_preflights(
            release(true),
            &state,
            &cfg,
            &client,
            Some(&installed),
            Some(&authorization),
            Some(alien_core::InitialSetupAuthority::ImportedHandoff),
        )
        .await
        .expect("the authorized update passes");
    assert!(authorized);
    assert_eq!(prepared.setup_update_digest(), recorded.setup_update_digest());
}
