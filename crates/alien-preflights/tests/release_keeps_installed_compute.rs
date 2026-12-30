//! A release prepares the setup-owned compute cluster the installation already has.
//!
//! These tests run the real mutations for an install and for the next release from the same
//! deployment settings, then the update compatibility checks (the Frozen-resource comparison)
//! between the two prepared stacks, as an update does.

use alien_core::{
    compute_planner::plan_compute,
    permissions::{PermissionProfile, PermissionsConfig},
    AwsManagementConfig, ComputeCluster, ComputePoolSelection, ComputeSettings, Container,
    ContainerCode, DeploymentConfig, EnvironmentVariablesSnapshot, ExternalBindings,
    FailureDomainSelection, ManagementConfig, PersistentStorage, Platform, ResourceLifecycle,
    ResourceSpec, Stack, StackResourceState, StackSettings, StackState, VolumeBackups,
};
use alien_preflights::{runner::PreflightRunner, PreflightSummary};

fn container(id: &str, image: &str, persistent: bool) -> Container {
    let builder = Container::new(id.to_string())
        .code(ContainerCode::Image {
            image: image.to_string(),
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
        .permissions("app".to_string());
    if persistent {
        builder
            .persistent_storage(PersistentStorage {
                encryption_key: None,
                size: "20Gi".to_string(),
                mount_path: "/data".to_string(),
                backups: VolumeBackups::default(),
            })
            .stateful(true)
            .replicas(1)
            .build()
    } else {
        builder.build()
    }
}

/// An API container in the generated `general` pool and a database in the generated `stateful`
/// pool. Releases differ only in the database image.
fn release(database_image: &str) -> Stack {
    Stack::new("test-stack".to_string())
        .add(container("api", "api:1", false), ResourceLifecycle::Live)
        .add(
            container("database", database_image, true),
            ResourceLifecycle::Live,
        )
        .permissions(PermissionsConfig::new().with_profile(
            "app",
            PermissionProfile::new().global(["storage/data-read"]),
        ))
        .build()
}

fn with_failure_domains(
    selection: &ComputePoolSelection,
    domains: Option<FailureDomainSelection>,
) -> ComputePoolSelection {
    let mut selection = selection.clone();
    match &mut selection {
        ComputePoolSelection::Fixed {
            failure_domains, ..
        }
        | ComputePoolSelection::Autoscale {
            failure_domains, ..
        } => *failure_domains = domains,
    }
    selection
}

/// Settings as a CLI or API install saves them: the planner's machine choice for every pool,
/// and no failure-domain choice for the stateful pool.
fn settings_without_failure_domains(stack: &Stack) -> ComputeSettings {
    let plan = plan_compute(stack, Platform::Aws, None).expect("compute plan should build");
    ComputeSettings {
        containers: Default::default(),
        pools: plan
            .pools
            .iter()
            .map(|pool| {
                (
                    pool.pool_id.clone(),
                    with_failure_domains(&pool.recommended, None),
                )
            })
            .collect(),
    }
}

fn deployment_config(compute: ComputeSettings) -> DeploymentConfig {
    DeploymentConfig::builder()
        .stack_settings(StackSettings {
            compute: Some(compute),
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
        .allow_frozen_changes(false)
        .external_bindings(ExternalBindings::default())
        .build()
}

/// The stack state an install leaves: every prepared resource recorded with its config.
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

fn cluster(prepared: &Stack) -> &ComputeCluster {
    prepared.resources["compute"]
        .config
        .downcast_ref::<ComputeCluster>()
        .expect("the stack should have the generated compute cluster")
}

fn errors(summary: &PreflightSummary) -> Vec<String> {
    summary
        .results
        .iter()
        .flat_map(|result| result.errors.clone())
        .collect()
}

struct Installed {
    prepared: Stack,
    state: StackState,
    config: DeploymentConfig,
}

async fn install() -> Installed {
    let stack = release("database:1");
    let config = deployment_config(settings_without_failure_domains(&stack));
    let prepared = PreflightRunner::new()
        .apply_mutations(stack, &StackState::new(Platform::Aws), &config)
        .await
        .expect("install should prepare");
    // The new stateful pool gets the planner's single-domain default at install.
    let installed_cluster = cluster(&prepared);
    assert_eq!(
        prepared.resources["compute"].lifecycle,
        ResourceLifecycle::Frozen
    );
    assert_eq!(
        installed_cluster.failure_domain_spread.get("stateful"),
        Some(&1)
    );
    assert!(!installed_cluster
        .failure_domain_spread
        .contains_key("general"));
    let state = installed_state(&prepared);
    Installed {
        prepared,
        state,
        config,
    }
}

/// The next release from the same settings changes only a Live container. It must prepare the
/// installed compute cluster unchanged, and the update must not ask for setup.
#[tokio::test]
async fn release_that_does_not_touch_compute_keeps_the_installed_cluster() {
    let installed = install().await;
    let runner = PreflightRunner::new();

    let next = runner
        .apply_mutations(release("database:2"), &installed.state, &installed.config)
        .await
        .expect("the release should prepare");

    let summary = runner
        .run_compatibility_checks(&installed.prepared, &next, &installed.config, Platform::Aws)
        .await
        .expect("compatibility checks should run");
    assert!(
        summary.success,
        "an unchanged-compute release must not need setup: {:?}",
        errors(&summary)
    );
    assert_eq!(
        serde_json::to_value(cluster(&next)).unwrap(),
        serde_json::to_value(cluster(&installed.prepared)).unwrap(),
        "the release must prepare the installed compute cluster"
    );

    // The release after that, on the state the second one leaves, stays stable too.
    let third = runner
        .apply_mutations(
            release("database:3"),
            &installed_state(&next),
            &installed.config,
        )
        .await
        .expect("the third release should prepare");
    let summary = runner
        .run_compatibility_checks(&next, &third, &installed.config, Platform::Aws)
        .await
        .expect("compatibility checks should run");
    assert!(summary.success, "{:?}", errors(&summary));
}

/// A real topology change to the setup-owned cluster is still refused as a setup change.
#[tokio::test]
async fn release_that_changes_the_stateful_pool_topology_still_needs_setup() {
    let installed = install().await;
    let runner = PreflightRunner::new();

    let mut compute = installed
        .config
        .stack_settings
        .compute
        .clone()
        .expect("install has compute settings");
    let stateful = compute.pools["stateful"].clone();
    compute.pools.insert(
        "stateful".to_string(),
        with_failure_domains(
            &stateful,
            Some(FailureDomainSelection {
                spread: 1,
                selected_failure_domains: vec!["us-east-1b".to_string()],
            }),
        ),
    );
    let pinned_zone = deployment_config(compute);

    let next = runner
        .apply_mutations(release("database:2"), &installed.state, &pinned_zone)
        .await
        .expect("the release should prepare");
    assert_eq!(
        cluster(&next).selected_failure_domains["stateful"],
        ["us-east-1b"]
    );

    let summary = runner
        .run_compatibility_checks(&installed.prepared, &next, &pinned_zone, Platform::Aws)
        .await
        .expect("compatibility checks should run");
    assert!(!summary.success, "a topology change must need setup");
    let errors = errors(&summary);
    assert!(
        errors
            .iter()
            .any(|error| error.starts_with("Frozen resource 'compute' was modified")),
        "{errors:?}"
    );
}

/// An install that pinned its stateful pool to a zone keeps that zone on a later release whose
/// settings no longer name failure domains, and the release does not need setup.
#[tokio::test]
async fn release_without_failure_domain_settings_keeps_installed_zones() {
    let stack = release("database:1");
    let plain = settings_without_failure_domains(&stack);
    let mut pinned = plain.clone();
    let stateful = pinned.pools["stateful"].clone();
    pinned.pools.insert(
        "stateful".to_string(),
        with_failure_domains(
            &stateful,
            Some(FailureDomainSelection {
                spread: 1,
                selected_failure_domains: vec!["us-east-1b".to_string()],
            }),
        ),
    );
    let runner = PreflightRunner::new();
    let installed = runner
        .apply_mutations(
            stack,
            &StackState::new(Platform::Aws),
            &deployment_config(pinned),
        )
        .await
        .expect("install should prepare");
    assert_eq!(
        cluster(&installed).failure_domain_spread.get("stateful"),
        Some(&1)
    );
    assert_eq!(
        cluster(&installed).selected_failure_domains["stateful"],
        ["us-east-1b"]
    );

    let config = deployment_config(plain);
    let next = runner
        .apply_mutations(release("database:2"), &installed_state(&installed), &config)
        .await
        .expect("the release should prepare");
    let summary = runner
        .run_compatibility_checks(&installed, &next, &config, Platform::Aws)
        .await
        .expect("compatibility checks should run");
    assert!(summary.success, "{:?}", errors(&summary));
    assert_eq!(
        serde_json::to_value(cluster(&next)).unwrap(),
        serde_json::to_value(cluster(&installed)).unwrap(),
        "the release must keep the installed spread and zone"
    );
}

/// A stateless container placed on a pool by name.
fn pooled_worker(id: &str, pool: &str) -> Container {
    Container::new(id.to_string())
        .code(ContainerCode::Image {
            image: "worker:1".to_string(),
        })
        .cpu(ResourceSpec {
            min: "0.25".to_string(),
            desired: "0.25".to_string(),
        })
        .memory(ResourceSpec {
            min: "256Mi".to_string(),
            desired: "256Mi".to_string(),
        })
        .port(9090)
        .permissions("app".to_string())
        .pool(pool.to_string())
        .build()
}

/// The database alone, so the generated cluster has only the `stateful` pool, plus `extra`.
fn database_release(extra: Option<Container>) -> Stack {
    let mut stack = Stack::new("test-stack".to_string()).add(
        container("database", "database:1", true),
        ResourceLifecycle::Live,
    );
    if let Some(extra) = extra {
        stack = stack.add(extra, ResourceLifecycle::Live);
    }
    stack
        .permissions(PermissionsConfig::new().with_profile(
            "app",
            PermissionProfile::new().global(["storage/data-read"]),
        ))
        .build()
}

fn group_ids(prepared: &Stack) -> Vec<&str> {
    cluster(prepared)
        .capacity_groups
        .iter()
        .map(|group| group.group_id.as_str())
        .collect()
}

/// A release that adds a stateless container to the installed `stateful` pool by name runs it
/// there, prepares the installed cluster unchanged, and needs no setup. This holds with the
/// planner's settings (only `stateful`) and with settings that also name an unused `general`.
#[tokio::test]
async fn release_adding_a_container_to_an_installed_pool_keeps_the_cluster() {
    let runner = PreflightRunner::new();
    let install_stack = database_release(None);
    let planned = settings_without_failure_domains(&install_stack);
    let mut with_general = planned.clone();
    with_general.pools.insert(
        "general".to_string(),
        settings_without_failure_domains(&release("database:1")).pools["general"].clone(),
    );

    for settings in [planned, with_general] {
        let config = deployment_config(settings);
        let installed = runner
            .apply_mutations(
                install_stack.clone(),
                &StackState::new(Platform::Aws),
                &config,
            )
            .await
            .expect("install should prepare");
        assert_eq!(group_ids(&installed), ["stateful"]);

        let next = runner
            .apply_mutations(
                database_release(Some(pooled_worker("worker", "stateful"))),
                &installed_state(&installed),
                &config,
            )
            .await
            .expect("the release should prepare");
        let worker = next.resources["worker"]
            .config
            .downcast_ref::<Container>()
            .expect("worker is a container");
        assert_eq!(worker.cluster.as_deref(), Some("compute"));
        assert_eq!(worker.pool.as_deref(), Some("stateful"));
        assert_eq!(
            serde_json::to_value(cluster(&next)).unwrap(),
            serde_json::to_value(cluster(&installed)).unwrap(),
            "the release must prepare the installed compute cluster"
        );

        let summary = runner
            .run_compatibility_checks(&installed, &next, &config, Platform::Aws)
            .await
            .expect("compatibility checks should run");
        assert!(summary.success, "{:?}", errors(&summary));
    }
}

/// A fresh install whose containers all name their pool gets exactly those pools, sized from
/// what runs on them: a CPU-only container on a pool named `gpu` accepts the planner's CPU-only
/// machine.
#[tokio::test]
async fn install_creates_the_pools_containers_name() {
    let stack = Stack::new("test-stack".to_string())
        .add(
            container("database", "database:1", true),
            ResourceLifecycle::Live,
        )
        .add(pooled_worker("worker", "apps"), ResourceLifecycle::Live)
        .add(pooled_worker("encoder", "gpu"), ResourceLifecycle::Live)
        .permissions(PermissionsConfig::new().with_profile(
            "app",
            PermissionProfile::new().global(["storage/data-read"]),
        ))
        .build();
    let config = deployment_config(settings_without_failure_domains(&stack));
    let prepared = PreflightRunner::new()
        .apply_mutations(stack, &StackState::new(Platform::Aws), &config)
        .await
        .expect("install should prepare");
    assert_eq!(group_ids(&prepared), ["stateful", "gpu", "apps"]);
    let gpu_pool = cluster(&prepared)
        .capacity_groups
        .iter()
        .find(|group| group.group_id == "gpu")
        .expect("the gpu pool exists");
    assert_eq!(
        gpu_pool
            .profile
            .as_ref()
            .and_then(|profile| profile.gpu.as_ref()),
        None,
        "the pool runs a CPU-only container on a CPU-only machine"
    );
}

/// A release that adds a container on a pool the installation does not have is a compute
/// change, and is still refused as one.
#[tokio::test]
async fn release_adding_a_new_pool_still_needs_setup() {
    let runner = PreflightRunner::new();
    let install_stack = database_release(None);
    let config = deployment_config(settings_without_failure_domains(&install_stack));
    let installed = runner
        .apply_mutations(install_stack, &StackState::new(Platform::Aws), &config)
        .await
        .expect("install should prepare");

    let release = database_release(Some(pooled_worker("worker", "extra")));
    let release_config = deployment_config(settings_without_failure_domains(&release));
    let next = runner
        .apply_mutations(release, &installed_state(&installed), &release_config)
        .await
        .expect("the release should prepare");
    assert_eq!(group_ids(&next), ["stateful", "extra"]);

    let summary = runner
        .run_compatibility_checks(&installed, &next, &release_config, Platform::Aws)
        .await
        .expect("compatibility checks should run");
    assert!(!summary.success, "a new pool must need setup");
    let errors = errors(&summary);
    assert!(
        errors
            .iter()
            .any(|error| error.starts_with("Frozen resource 'compute' was modified")),
        "{errors:?}"
    );
}

#[tokio::test]
async fn deployment_allocations_survive_stateful_install_and_release_preparation() {
    use alien_core::{ContainerResourceChoices, ContainerResourceSelection, ResourceChoiceRange};

    let mut stack = release("database:1");
    let database = stack
        .resources
        .get_mut("database")
        .unwrap()
        .config
        .downcast_mut::<Container>()
        .unwrap();
    database.resource_choices = Some(ContainerResourceChoices {
        cpu: Some(ResourceChoiceRange {
            min: "0.5".to_string(),
            max: "4".to_string(),
            default: "1".to_string(),
        }),
        memory: Some(ResourceChoiceRange {
            min: "1Gi".to_string(),
            max: "8Gi".to_string(),
            default: "1Gi".to_string(),
        }),
    });
    let selections = ComputeSettings {
        pools: Default::default(),
        containers: [(
            "database".to_string(),
            ContainerResourceSelection {
                cpu: Some(serde_json::Number::from(4)),
                volume_size_gib: Some(40),
                memory: Some("8Gi".to_string()),
            },
        )]
        .into(),
    };
    let plan = plan_compute(&stack, Platform::Aws, Some(&selections)).unwrap();
    let config = deployment_config(ComputeSettings {
        pools: plan
            .pools
            .into_iter()
            .map(|pool| (pool.pool_id, pool.recommended))
            .collect(),
        ..selections
    });
    let prepared = PreflightRunner::new()
        .apply_mutations(stack.clone(), &StackState::new(Platform::Aws), &config)
        .await
        .unwrap();
    let installed = installed_state(&prepared);
    let next = PreflightRunner::new()
        .apply_mutations(stack, &installed, &config)
        .await
        .unwrap();
    for deployment in [&prepared, &next] {
        let database = deployment.resources["database"]
            .config
            .downcast_ref::<Container>()
            .unwrap();
        assert_eq!(
            database.cpu,
            ResourceSpec {
                min: "4".into(),
                desired: "4".into()
            }
        );
        assert_eq!(
            database.memory,
            ResourceSpec {
                min: "8Gi".into(),
                desired: "8Gi".into()
            }
        );
        assert!(database.stateful);
        assert_eq!(database.persistent_storage.as_ref().unwrap().size, "40Gi");
        assert_eq!(
            cluster(deployment).capacity_groups,
            cluster(&prepared).capacity_groups
        );
    }
}

/// A setup template is prepared once for every deployer, before any of them answers an input or
/// has anything installed. A worker that a deployer may turn off, on the machine the release
/// names, does not stop the template.
#[tokio::test]
async fn a_setup_template_prepares_a_declared_machine_without_daemon_room() {
    let spec = |value: &str| ResourceSpec {
        min: value.to_string(),
        desired: value.to_string(),
    };
    let agent = alien_core::Daemon::new("agent".to_string())
        .code(alien_core::DaemonCode::Image {
            image: "agent:1".to_string(),
        })
        .cpu(spec("2"))
        .memory(spec("1Gi"))
        .cluster("compute".to_string())
        .permissions("agent".to_string())
        .build();
    let mut worker = Container::new("worker".to_string())
        .code(ContainerCode::Image {
            image: "worker:1".to_string(),
        })
        .cpu(spec("2"))
        .memory(spec("2Gi"))
        .permissions("worker".to_string())
        .build();
    worker.replicas = Some(1);
    let mut stack = Stack::new("test-stack".to_string())
        .permission("agent", alien_core::permissions::PermissionProfile::new())
        .permission("worker", alien_core::permissions::PermissionProfile::new())
        .add(
            ComputeCluster::new("compute".to_string())
                .capacity_group(alien_core::CapacityGroup {
                    group_id: "general".to_string(),
                    instance_type: Some("m7g.xlarge".to_string()),
                    profile: None,
                    min_size: 2,
                    max_size: 2,
                    scale_policy: None,
                    nested_virtualization: None,
                    data_disk_gib_range: None,
                })
                .build(),
            ResourceLifecycle::Frozen,
        )
        .add(agent, ResourceLifecycle::Live)
        .add(worker, ResourceLifecycle::Live)
        .build();
    stack.resources.get_mut("worker").unwrap().enabled_when = Some("workerEnabled".into());
    stack
        .inputs
        .push(alien_core::StackInputDefinition::deployer_boolean(
            "workerEnabled",
            "Worker",
            "Run the worker",
            Some(true),
        ));
    let settings = settings_without_failure_domains(&stack);
    let prepared = PreflightRunner::new()
        .apply_mutations(
            stack,
            &StackState::new(Platform::Aws),
            &deployment_config(settings),
        )
        .await
        .expect("the template prepares");
    let machine = cluster(&prepared).capacity_groups[0]
        .instance_type
        .as_deref();
    assert_eq!(machine, Some("m7g.xlarge"));
}
