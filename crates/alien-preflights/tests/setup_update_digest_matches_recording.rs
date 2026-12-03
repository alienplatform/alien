//! The digest a setup registration records for a release's target stack equals the digest the
//! update's deployment-time preflights compute for the same release, whatever order the release
//! lists its permission profiles in. The generated service accounts, and the dependencies of the
//! resources they are granted on, follow that order.

use alien_core::{
    permissions::{PermissionProfile, PermissionsConfig},
    AwsManagementConfig, ClientConfig, ComputePoolSelection, ComputeSettings, Container,
    ContainerCode, DeploymentConfig, EnvironmentVariablesSnapshot, ExternalBindings,
    ManagementConfig, Platform, ResourceLifecycle, ResourceSpec, ServiceAccount,
    SetupUpdateAuthorization, Stack, StackResourceState, StackSettings, StackState, Storage,
};
use alien_preflights::runner::PreflightRunner;

fn container(id: &str, profile: &str) -> Container {
    Container::new(id.to_string())
        .code(ContainerCode::Image {
            image: format!("{id}:1"),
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
        .permissions(profile.to_string())
        .build()
}

/// A release whose Frozen storage is granted to two workloads' profiles, listed in `profiles`
/// order.
fn release(profiles: [&str; 2]) -> Stack {
    let mut permissions = PermissionsConfig::new();
    for name in profiles {
        permissions = permissions.with_profile(
            name,
            PermissionProfile::new().resource("files", ["storage/data-write"]),
        );
    }
    Stack::new("test-stack".to_string())
        .add(
            Storage::new("files".into()).build(),
            ResourceLifecycle::Frozen,
        )
        .add(container("api", "api"), ResourceLifecycle::Live)
        .add(container("worker", "worker"), ResourceLifecycle::Live)
        .permissions(permissions)
        .build()
}

fn config() -> DeploymentConfig {
    DeploymentConfig::builder()
        .stack_settings(StackSettings {
            compute: Some(ComputeSettings {
                pools: [(
                    "general".to_string(),
                    ComputePoolSelection::Autoscale {
                        min: 1,
                        max: 2,
                        machine: Some("m6g.large".to_string()),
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

/// The registration prepares the release in the order it was registered with; the update
/// receives the same release with its permission profiles in another order. Both prepare the
/// same setup, so the digest the registration recorded authorizes the update.
#[tokio::test]
async fn an_authorized_setup_update_passes_whatever_order_the_release_lists_its_profiles_in() {
    let runner = PreflightRunner::new();
    let cfg = config();
    let installed_release = Stack::new("test-stack".to_string())
        .add(container("api", "api"), ResourceLifecycle::Live)
        .permissions(PermissionsConfig::new().with_profile("api", PermissionProfile::new()))
        .build();
    let installed = runner
        .apply_mutations(installed_release, &StackState::new(Platform::Aws), &cfg)
        .await
        .expect("install prepares");
    let state = installed_state(&installed);

    let recorded = runner
        .apply_mutations(
            release(["api", "worker"]),
            &StackState::new(Platform::Aws),
            &cfg,
        )
        .await
        .expect("recording prepares");
    let reordered = release(["worker", "api"]);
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
            reordered,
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
    assert_eq!(
        prepared.setup_update_digest(),
        recorded.setup_update_digest()
    );
}
