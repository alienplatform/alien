//! A pool whose machines run a daemon next to a container replica, through setup registration.
//! On 2 x m7g.xlarge the 2 vCPU agent and the 2 vCPU worker do not fit on one machine (3.50 vCPU
//! after the system reserve).

use super::*;
use alien_core::import::ImportContext;
use alien_core::{
    emits_package_scaffolding, CapacityGroup, ClientConfig, ComputeCluster, Container,
    ContainerCode, ContainerResourceSelection, Daemon, DaemonCode, DeploymentConfig,
    EnvironmentVariablesSnapshot, ExternalBindings, InitialSetupAuthority, PersistentStorage,
    Resource, ResourceEntry, ResourceSpec, Sandbox, SandboxCode, SandboxEgress,
    SandboxLifecyclePolicy, SetupManagement, SetupTarget, StackInputDefinition,
};
use alien_preflights::runner::PreflightRunner;
use serde_json::Value;

const REFUSAL: &str = "Pool 'general' needs 4.00 vCPU and 3.0 GiB on each machine (daemons 'agent': 2.00 vCPU, 1.0 GiB; largest container replica 'worker': 2.00 vCPU, 2.0 GiB) but machine type m7g.xlarge has 3.50 vCPU";

/// Records a delivered resource with the config registration prepared, as the cluster importer
/// does: a re-import replaces the recorded config and keeps the controller's progress.
struct RecordsPreparedConfig;

impl alien_core::import::ResourceImporter for RecordsPreparedConfig {
    type ImportData = serde_json::Value;

    fn import(
        &self,
        _: serde_json::Value,
        ctx: &ImportContext<'_>,
    ) -> alien_core::Result<StackResourceState> {
        let mut state = StackResourceState::new_pending(
            ctx.resource.config.resource_type().to_string(),
            ctx.resource.config.clone(),
            Some(ctx.resource.lifecycle),
            ctx.resource.dependencies.clone(),
        );
        state.status = ResourceStatus::Provisioning;
        Ok(state)
    }

    fn merge_reimport(
        &self,
        mut existing: StackResourceState,
        imported: StackResourceState,
        _: &ImportContext<'_>,
    ) -> alien_core::Result<StackResourceState> {
        existing.config = imported.config;
        Ok(existing)
    }
}

fn importers(registry: &mut alien_infra::ImporterRegistry) {
    for resource_type in [
        ComputeCluster::RESOURCE_TYPE,
        Network::RESOURCE_TYPE,
        ServiceAccount::RESOURCE_TYPE,
        Storage::RESOURCE_TYPE,
        RemoteStackManagement::RESOURCE_TYPE,
        alien_core::Vault::RESOURCE_TYPE,
    ] {
        registry.register(resource_type, Platform::Aws, RecordsPreparedConfig);
    }
}

fn release(agent_cpu: &str) -> Stack {
    let spec = |value: &str| ResourceSpec {
        min: value.to_string(),
        desired: value.to_string(),
    };
    let agent = Daemon::new("agent".to_string())
        .code(DaemonCode::Image {
            image: "agent:1".to_string(),
        })
        .cpu(spec(agent_cpu))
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
    Stack::new("imported".to_string())
        .permission("agent", PermissionProfile::new())
        .permission("worker", PermissionProfile::new())
        .add(
            ComputeCluster::new("compute".to_string()).build(),
            ResourceLifecycle::Frozen,
        )
        .add(agent, ResourceLifecycle::Live)
        .add(worker, ResourceLifecycle::Live)
        .build()
}

fn cluster_with(groups: &[(&str, Option<&str>)]) -> Resource {
    let mut cluster = ComputeCluster::new("compute".to_string()).build();
    cluster.capacity_groups = groups
        .iter()
        .map(|(id, machine)| CapacityGroup {
            group_id: id.to_string(),
            instance_type: machine.map(str::to_string),
            profile: None,
            min_size: 2,
            max_size: 2,
            scale_policy: None,
            nested_virtualization: None,
            data_disk_gib_range: None,
        })
        .collect();
    Resource::new(cluster)
}

/// [`release`] with the worker behind the deployer input `workerEnabled`.
fn gated_release(default: bool) -> Stack {
    let mut stack = release("2");
    stack.resources.get_mut("worker").unwrap().enabled_when = Some("workerEnabled".into());
    stack.inputs.push(StackInputDefinition::deployer_boolean(
        "workerEnabled",
        "Worker",
        "Run the worker",
        Some(default),
    ));
    stack
}

fn settings(management: SetupManagement, machine: Option<&str>) -> StackSettings {
    StackSettings {
        setup_management: management,
        compute: Some(ComputeSettings {
            containers: Default::default(),
            pools: HashMap::from([(
                "general".to_string(),
                ComputePoolSelection::Fixed {
                    machines: 2,
                    machine: machine.map(str::to_string),
                    failure_domains: None,
                    data_disk_gib: None,
                },
            )]),
        }),
        ..StackSettings::default()
    }
}

fn config(request: &StackImportRequest) -> DeploymentConfig {
    DeploymentConfig::builder()
        .deployment_name(request.deployment_name.clone())
        .stack_settings(request.stack_settings.clone())
        .maybe_management_config(request.management_config.clone())
        .input_values(request.input_values.clone())
        .environment_variables(EnvironmentVariablesSnapshot {
            variables: Vec::new(),
            hash: String::new(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
        })
        .allow_frozen_changes(false)
        .external_bindings(ExternalBindings::default())
        .compute_backend(alien_core::ComputeBackend::Horizon(
            alien_core::HorizonConfig {
                url: "https://containers.example.invalid".into(),
                horizon_machine_image: None,
                clusters: Default::default(),
            },
        ))
        .build()
}

/// A registration of the setup resources `release` installs. The agent does not decide which
/// those are, so they are derived with a small one that fits on every machine.
async fn registration(release_id: Option<String>, settings: StackSettings) -> StackImportRequest {
    registration_with(release_id, settings, release("0.1")).await
}

async fn registration_with(
    release_id: Option<String>,
    settings: StackSettings,
    stack: Stack,
) -> StackImportRequest {
    let mut request = aws_s3_import_request("acme-prod", "us-east-1", "unused", "unused");
    request.release_id = release_id;
    request.stack_settings = settings;
    let prepared = PreflightRunner::new()
        .apply_mutations(stack, &StackState::new(Platform::Aws), &config(&request))
        .await
        .expect("the setup prepares");
    request.resources = prepared
        .resources()
        .filter(|(_, entry)| {
            emits_package_scaffolding(
                entry,
                request.stack_settings.setup_management,
                SetupTarget::new(Platform::Aws, None),
            )
        })
        .map(|(id, entry)| ImportedResource {
            id: id.clone(),
            resource_type: entry.config.resource_type(),
            import_data: serde_json::json!({}),
        })
        .collect();
    request
}

async fn fixture(stack: Stack) -> Fixture {
    let mut fixture = make_fixture(Some(stack)).await;
    fixture.state.host_registrations = alien_infra::HostRegistrations {
        importers,
        ..alien_infra::HostRegistrations::NONE
    };
    fixture
}

async fn publish(fixture: &Fixture, stack: Stack) -> String {
    fixture
        .state
        .release_store
        .create_release(
            &alien_manager::auth::Subject::system(),
            CreateReleaseParams {
                project_id: "default".to_string(),
                stacks: HashMap::from([(Platform::Aws, stack)]),
                git_commit_sha: None,
                git_commit_ref: None,
                git_commit_message: None,
                signed_stacks: Default::default(),
                setup_templates: Default::default(),
            },
        )
        .await
        .unwrap()
        .id
}

async fn register(
    fixture: &Fixture,
    request: &StackImportRequest,
) -> (StatusCode, serde_json::Value) {
    post_import(fixture, Some(&fixture.dg_token), request).await
}

fn machine_in(resource: &Resource) -> String {
    machine_of(resource, "general")
}

fn machine_of(resource: &Resource, pool: &str) -> String {
    resource
        .downcast_ref::<ComputeCluster>()
        .unwrap()
        .capacity_groups
        .iter()
        .find(|group| group.group_id == pool)
        .and_then(|group| group.instance_type.clone())
        .expect("the pool has a machine")
}

/// The machine the deployment's recorded state has for the pool.
async fn recorded_machine(fixture: &Fixture, id: &str) -> String {
    let state = stored(fixture, id).await.stack_state.unwrap();
    machine_in(&state.resources["compute"].config)
}

/// Records the deployment in `status` on `stack` with everything its setup prepared running,
/// except the agent, which is in `agent_status`.
async fn run(
    fixture: &Fixture,
    id: &str,
    stack: Stack,
    release_id: &str,
    status: DeploymentStatus,
    agent_status: ResourceStatus,
) {
    let record = stored(fixture, id).await;
    let mut metadata = record.runtime_metadata.unwrap();
    let prepared = metadata.prepared_stack.as_mut().unwrap();
    let agent = |stack: &mut Stack| -> Daemon {
        let entry = stack.resources.get_mut("agent").unwrap();
        entry.config.downcast_mut::<Daemon>().unwrap().clone()
    };
    let cpu = agent(&mut stack.clone()).cpu;
    let mut running = agent(prepared);
    running.cpu = cpu;
    prepared.resources.get_mut("agent").unwrap().config = Resource::new(running);
    let mut state = record.stack_state.unwrap();
    for (resource_id, entry) in &prepared.resources {
        let mut resource = StackResourceState::new_pending(
            entry.config.resource_type().to_string(),
            entry.config.clone(),
            Some(entry.lifecycle),
            entry.dependencies.clone(),
        );
        resource.status = if resource_id == "agent" {
            agent_status
        } else {
            ResourceStatus::Running
        };
        resource.internal_state = Some(serde_json::json!({ "state": "ready" }));
        state.resources.insert(resource_id.clone(), resource);
    }
    fixture
        .deployment_store
        .reconcile(
            &alien_manager::auth::Subject::system(),
            ReconcileData {
                deployment_id: id.to_string(),
                session: "test-reconcile".to_string(),
                execution_claim: None,
                state: DeploymentState {
                    status,
                    platform: Platform::Aws,
                    current_release: Some(ReleaseInfo {
                        release_id: Some(release_id.to_string()),
                        version: None,
                        description: None,
                        stack,
                        signed: None,
                        signer_lists: Vec::new(),
                    }),
                    target_release: None,
                    stack_state: Some(state),
                    error: None,
                    environment_info: record.environment_info,
                    runtime_metadata: Some(metadata),
                    retry_requested: false,
                    protocol_version: record.deployment_protocol_version,
                },
                update_heartbeat: false,
                suggested_delay_ms: None,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
                capabilities: vec![],
                operator_version: None,
                operations_report: None,
            },
        )
        .await
        .expect("the deployment runs");
}

/// The approved reservation that an ongoing-management registration completes.
async fn reserve(fixture: &Fixture, request: &StackImportRequest) {
    fixture
        .deployment_store
        .create_with_state(
            &alien_manager::auth::Subject::system(),
            CreateImportedDeploymentParams {
                name: request.deployment_name.clone(),
                deployment_group_id: fixture.deployment_group_id.clone(),
                platform: Platform::Aws,
                deployment_protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                base_platform: None,
                stack_settings: request.stack_settings.clone(),
                stack_state: StackState::new(Platform::Aws),
                environment_info: None,
                runtime_metadata: RuntimeMetadata::default(),
                status: "pending".into(),
                current_release_id: None,
                desired_release_id: None,
                import_source: Some(ImportSourceKind::CloudFormation),
                setup_metadata: Some(serde_json::json!({
                    "setupReservation": { "releaseId": request.release_id }
                })),
                setup_target: request.setup_target.clone(),
                setup_fingerprint: request.setup_fingerprint.clone(),
                setup_fingerprint_version: request.setup_fingerprint_version,
                deployment_token: None,
                management_config: None,
                input_values: Default::default(),
            },
        )
        .await
        .unwrap();
}

/// An install that runs the 2 vCPU agent and the 2 vCPU worker on 2 x m7g.xlarge, with the
/// registration that runs its setup again. It was set up with a smaller agent, which fits.
async fn short_install(
    management: SetupManagement,
    machine: Option<&str>,
    agent_status: ResourceStatus,
) -> (Fixture, String, StackImportRequest) {
    let fixture = fixture(release("0.1")).await;
    let mut request = registration(fixture.release_id.clone(), settings(management, machine)).await;
    if management == SetupManagement::Automatic {
        reserve(&fixture, &request).await;
    }
    let (status, json) = register(&fixture, &request).await;
    assert!(status.is_success(), "{json:#}");
    let id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    let running = publish(&fixture, release("2")).await;
    fixture
        .deployment_store
        .set_deployment_desired_release(&alien_manager::auth::Subject::system(), &id, &running)
        .await
        .unwrap();
    run(
        &fixture,
        &id,
        release("2"),
        &running,
        DeploymentStatus::Running,
        agent_status,
    )
    .await;
    assert_eq!(recorded_machine(&fixture, &id).await, "m7g.xlarge");
    request.release_id = Some(running);
    (fixture, id, request)
}

/// Plans a first deployment.
async fn plan_install(stack: Stack, settings: StackSettings) -> Result<Stack, String> {
    let mut request = aws_s3_import_request("acme-prod", "us-east-1", "unused", "unused");
    request.stack_settings = settings;
    PreflightRunner::new()
        .run_deployment_time_preflights(
            stack,
            &StackState::new(Platform::Aws),
            &config(&request),
            &ClientConfig::Local {
                state_directory: "/unused".into(),
            },
            None,
            None,
            Some(InitialSetupAuthority::ImportedHandoff),
        )
        .await
        .map(|(stack, _, _)| stack)
        .map_err(|error| format!("{error:?}"))
}

/// Plans the waiting update as the deployment does, from the record registration left.
async fn plan_update(
    fixture: &Fixture,
    id: &str,
    stack: Stack,
    request: &StackImportRequest,
) -> Result<(Stack, bool), String> {
    let record = stored(fixture, id).await;
    let metadata = record.runtime_metadata.unwrap();
    PreflightRunner::new()
        .run_deployment_time_preflights(
            stack,
            &record.stack_state.unwrap(),
            &config(request),
            &ClientConfig::Local {
                state_directory: "/unused".into(),
            },
            metadata.prepared_stack.as_ref(),
            metadata.setup_update_authorization.as_ref(),
            Some(InitialSetupAuthority::ImportedHandoff),
        )
        .await
        .map(|(stack, _, authorized)| (stack, authorized))
        .map_err(|error| format!("{error:?}"))
}

#[tokio::test]
async fn setup_run_again_on_a_chosen_machine_without_daemon_room_is_accepted() {
    let (fixture, id, request) = short_install(
        SetupManagement::Manual,
        Some("m7g.xlarge"),
        ResourceStatus::Running,
    )
    .await;
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    assert_eq!(recorded_machine(&fixture, &id).await, "m7g.xlarge");
}

/// The agent never came up, so a release on this pool is refused. Setup run again with the same
/// choices is not where that is reported.
#[tokio::test]
async fn setup_run_again_is_accepted_while_the_agent_is_not_running() {
    let (fixture, id, request) = short_install(
        SetupManagement::Manual,
        Some("m7g.xlarge"),
        ResourceStatus::ProvisionFailed,
    )
    .await;
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    assert_eq!(recorded_machine(&fixture, &id).await, "m7g.xlarge");
}

#[tokio::test]
async fn setup_run_again_keeps_the_machines_of_an_automatic_pool() {
    let (fixture, id, request) =
        short_install(SetupManagement::Manual, None, ResourceStatus::Running).await;
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    assert_eq!(recorded_machine(&fixture, &id).await, "m7g.xlarge");
}

/// A release with a new setup-created bucket needs setup's authorization. Setup registers it,
/// and the deployment plans the stack that was authorized, on the machines it has.
async fn assert_takes_a_setup_update(management: SetupManagement) {
    let (fixture, id, _) = short_install(management, None, ResourceStatus::Running).await;
    let next = release("2").add_extra_storage("extras");
    let next_id = publish(&fixture, next.clone()).await;
    let mut update = registration_with(
        Some(next_id),
        settings(management, None),
        release("0.1").add_extra_storage("extras"),
    )
    .await;
    update.setup_fingerprint = "updated".to_string();
    let (status, json) = register(&fixture, &update).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    let (planned, authorized) = plan_update(&fixture, &id, next, &update)
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(authorized);
    assert_eq!(
        machine_in(&planned.resources["compute"].config),
        "m7g.xlarge"
    );
}

#[tokio::test]
async fn an_automatic_pool_setup_owns_takes_a_setup_update_on_the_machines_it_has() {
    assert_takes_a_setup_update(SetupManagement::Manual).await;
}

#[tokio::test]
async fn an_automatic_pool_the_manager_owns_takes_a_setup_update_on_the_machines_it_has() {
    assert_takes_a_setup_update(SetupManagement::Automatic).await;
}

/// Terraform sends the answer as a boolean, a CloudFormation parameter as text.
#[tokio::test]
async fn a_worker_the_deployer_turned_off_does_not_count_at_registration() {
    for answer in [serde_json::json!(false), serde_json::json!("false")] {
        let fixture = fixture(gated_release(true)).await;
        let mut request = registration(
            fixture.release_id.clone(),
            settings(SetupManagement::Manual, Some("m7g.xlarge")),
        )
        .await;
        request
            .input_values
            .insert("workerEnabled".into(), answer.clone());
        let (status, json) = register(&fixture, &request).await;
        assert_eq!(status, StatusCode::CREATED, "{answer}: {json:#}");
    }
}

/// The deployer fixes a short pool by running setup again with a bigger machine.
#[tokio::test]
async fn setup_run_again_with_a_machine_that_fits_is_accepted() {
    let (fixture, id, mut request) = short_install(
        SetupManagement::Manual,
        Some("m7g.xlarge"),
        ResourceStatus::ProvisionFailed,
    )
    .await;
    request.stack_settings = settings(SetupManagement::Manual, Some("m7g.2xlarge"));
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    assert_eq!(recorded_machine(&fixture, &id).await, "m7g.2xlarge");
}

#[tokio::test]
async fn a_new_install_on_a_machine_without_daemon_room_is_refused() {
    let fixture = fixture(release("2")).await;
    let request = registration(
        fixture.release_id.clone(),
        settings(SetupManagement::Manual, Some("m7g.xlarge")),
    )
    .await;
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json:#}");
    assert!(json.to_string().contains(REFUSAL), "{json:#}");
}

/// The release leaves the worker off; the deployer turned it on.
#[tokio::test]
async fn a_worker_the_deployer_turned_on_counts_at_registration() {
    let fixture = fixture(gated_release(false)).await;
    let mut request = registration(
        fixture.release_id.clone(),
        settings(SetupManagement::Manual, Some("m7g.xlarge")),
    )
    .await;
    request
        .input_values
        .insert("workerEnabled".into(), serde_json::json!(true));
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json:#}");
    assert!(json.to_string().contains(REFUSAL), "{json:#}");
}

#[tokio::test]
async fn setup_run_again_that_moves_to_a_machine_without_daemon_room_is_refused() {
    let fixture = fixture(release("2")).await;
    let mut request = registration(
        fixture.release_id.clone(),
        settings(SetupManagement::Manual, Some("m7g.2xlarge")),
    )
    .await;
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::CREATED, "{json:#}");
    let id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    let release_id = fixture.release_id.clone().unwrap();
    run(
        &fixture,
        &id,
        release("2"),
        &release_id,
        DeploymentStatus::Running,
        ResourceStatus::Running,
    )
    .await;
    request.stack_settings = settings(SetupManagement::Manual, Some("m7g.xlarge"));
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json:#}");
    assert!(json.to_string().contains(REFUSAL), "{json:#}");
    assert_eq!(recorded_machine(&fixture, &id).await, "m7g.2xlarge");
}

/// An automatic pool gets a machine with room at its first registration and keeps it when
/// setup runs again.
#[tokio::test]
async fn a_new_automatic_pool_gets_daemon_room_and_keeps_it() {
    let fixture = fixture(release("2")).await;
    let request = registration(
        fixture.release_id.clone(),
        settings(SetupManagement::Manual, None),
    )
    .await;
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::CREATED, "{json:#}");
    let id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    assert_eq!(recorded_machine(&fixture, &id).await, "m7g.2xlarge");
    let release_id = fixture.release_id.clone().unwrap();
    run(
        &fixture,
        &id,
        release("2"),
        &release_id,
        DeploymentStatus::Running,
        ResourceStatus::Running,
    )
    .await;
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    assert_eq!(recorded_machine(&fixture, &id).await, "m7g.2xlarge");
    assert_eq!(
        stored(&fixture, &id).await.stack_settings,
        Some(request.stack_settings.clone()),
        "the stored choice stays automatic"
    );
    let (planned, _) = plan_update(&fixture, &id, release("2"), &request)
        .await
        .unwrap();
    assert_eq!(
        machine_in(&planned.resources["compute"].config),
        "m7g.2xlarge"
    );
}

/// The agent never came up on the chosen machine. A release that still does not fit is refused;
/// one with a smaller agent fits and goes ahead on the same machine.
#[tokio::test]
async fn a_short_pool_takes_a_release_that_fits() {
    let (fixture, id, request) = short_install(
        SetupManagement::Manual,
        Some("m7g.xlarge"),
        ResourceStatus::ProvisionFailed,
    )
    .await;
    let error = plan_update(&fixture, &id, release("2"), &request)
        .await
        .expect_err("the same agent still does not fit");
    assert!(error.contains(REFUSAL), "{error}");
    let (planned, _) = plan_update(&fixture, &id, release("1"), &request)
        .await
        .expect("1 vCPU of agent fits next to the worker");
    assert_eq!(
        machine_in(&planned.resources["compute"].config),
        "m7g.xlarge"
    );
}

/// A setup update was authorized on the machines an automatic pool has, and the agent does not
/// run there. The update needs a bigger machine than was authorized and asks for setup; setup
/// run again authorizes that machine, and the update goes ahead.
#[tokio::test]
async fn setup_run_again_authorizes_the_bigger_machine_a_waiting_update_needs() {
    let (fixture, id, install) =
        short_install(SetupManagement::Automatic, None, ResourceStatus::Running).await;
    let next = release("2").add_extra_storage("extras");
    let next_id = publish(&fixture, next.clone()).await;
    let mut update = registration_with(
        Some(next_id),
        settings(SetupManagement::Automatic, None),
        release("0.1").add_extra_storage("extras"),
    )
    .await;
    update.setup_fingerprint = "updated".to_string();
    let (status, json) = register(&fixture, &update).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    run(
        &fixture,
        &id,
        release("2"),
        install.release_id.as_deref().unwrap(),
        DeploymentStatus::UpdateFailed,
        ResourceStatus::ProvisionFailed,
    )
    .await;
    let error = plan_update(&fixture, &id, next.clone(), &update)
        .await
        .expect_err("the authorized machine has no room for the agent");
    assert!(
        error.contains("the recorded setup update authorization does not cover this update"),
        "{error}"
    );

    let (status, json) = register(&fixture, &update).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    assert_eq!(stored(&fixture, &id).await.status, "update-pending");
    let (planned, authorized) = plan_update(&fixture, &id, next, &update)
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(authorized);
    assert_eq!(
        machine_in(&planned.resources["compute"].config),
        "m7g.2xlarge"
    );
}

/// Setup still sends the size the volume had before it grew, as a CloudFormation parameter does.
/// That is not a compute change: an automatic pool keeps its machine, and a bigger machine can
/// still be chosen.
#[tokio::test]
async fn setup_run_again_with_the_volume_size_from_before_it_grew_plans_the_same_machines() {
    for (installed, requested, expected) in [
        (None, None, "m7g.2xlarge"),
        (Some("m7g.2xlarge"), Some("m7g.4xlarge"), "m7g.4xlarge"),
    ] {
        let stateful = |agent_cpu: &str| {
            let mut stack = release(agent_cpu);
            stack.resources.get_mut("compute").unwrap().config = cluster_with(&[("general", None)]);
            let worker = stack.resources.get_mut("worker").unwrap();
            let worker = worker.config.downcast_mut::<Container>().unwrap();
            worker.stateful = true;
            worker.pool = Some("general".to_string());
            worker.persistent_storage = Some(PersistentStorage {
                size: "10Gi".to_string(),
                mount_path: "/data".to_string(),
                encryption_key: None,
                backups: Default::default(),
            });
            stack
        };
        let with_volume = |machine, size| {
            let mut settings = settings(SetupManagement::Manual, machine);
            settings.compute.as_mut().unwrap().containers.insert(
                "worker".to_string(),
                ContainerResourceSelection {
                    volume_size_gib: Some(size),
                    ..Default::default()
                },
            );
            settings
        };
        let fixture = fixture(stateful("2")).await;
        let release_id = fixture.release_id.clone().unwrap();
        let mut request = registration_with(
            Some(release_id.clone()),
            with_volume(installed, 20),
            stateful("0.1"),
        )
        .await;
        let (status, json) = register(&fixture, &request).await;
        assert_eq!(status, StatusCode::CREATED, "{json:#}");
        let id = serde_json::from_value::<StackImportResponse>(json)
            .unwrap()
            .deployment_id;
        run(
            &fixture,
            &id,
            stateful("2"),
            &release_id,
            DeploymentStatus::Running,
            ResourceStatus::Running,
        )
        .await;

        request.stack_settings = with_volume(requested, 10);
        let (status, json) = register(&fixture, &request).await;
        assert_eq!(status, StatusCode::OK, "{requested:?}: {json:#}");
        let record = stored(&fixture, &id).await;
        assert_eq!(recorded_machine(&fixture, &id).await, expected);
        assert_eq!(
            record
                .runtime_metadata
                .unwrap()
                .setup_update_authorization
                .is_some(),
            installed != requested,
            "only a new machine is a setup change"
        );
    }
}

/// One pool is short on its chosen machine. Setup run again is accepted, and the other pool,
/// which chose its machine automatically, keeps it.
#[tokio::test]
async fn a_short_pool_does_not_move_another_pool_when_setup_runs_again() {
    let two_pools = |agent_cpu: &str| {
        let mut stack = release(agent_cpu);
        stack.resources.get_mut("compute").unwrap().config =
            cluster_with(&[("general", None), ("batch", None)]);
        for id in ["agent", "worker"] {
            let config = &mut stack.resources.get_mut(id).unwrap().config;
            if let Some(daemon) = config.downcast_mut::<Daemon>() {
                daemon.pool = Some("general".to_string());
            } else {
                config.downcast_mut::<Container>().unwrap().pool = Some("general".to_string());
            }
        }
        let full = release("2");
        for id in ["agent", "worker"] {
            let mut entry = full.resources[id].clone();
            let batch_id = format!("batch-{id}");
            if let Some(daemon) = entry.config.downcast_mut::<Daemon>() {
                daemon.id = batch_id.clone();
                daemon.pool = Some("batch".to_string());
            } else {
                let container = entry.config.downcast_mut::<Container>().unwrap();
                container.id = batch_id.clone();
                container.pool = Some("batch".to_string());
            }
            stack.resources.insert(batch_id, entry);
        }
        stack
    };
    let mut settings = settings(SetupManagement::Manual, Some("m7g.xlarge"));
    settings.compute.as_mut().unwrap().pools.insert(
        "batch".to_string(),
        ComputePoolSelection::Fixed {
            machines: 2,
            machine: None,
            failure_domains: None,
            data_disk_gib: None,
        },
    );
    let fixture = fixture(two_pools("0.1")).await;
    let mut request =
        registration_with(fixture.release_id.clone(), settings, two_pools("0.1")).await;
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::CREATED, "{json:#}");
    let id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    let running = publish(&fixture, two_pools("2")).await;
    fixture
        .deployment_store
        .set_deployment_desired_release(&alien_manager::auth::Subject::system(), &id, &running)
        .await
        .unwrap();
    run(
        &fixture,
        &id,
        two_pools("2"),
        &running,
        DeploymentStatus::Running,
        ResourceStatus::ProvisionFailed,
    )
    .await;

    request.release_id = Some(running);
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    let state = stored(&fixture, &id).await.stack_state.unwrap();
    let cluster = &state.resources["compute"].config;
    assert_eq!(machine_of(cluster, "general"), "m7g.xlarge");
    assert_eq!(machine_of(cluster, "batch"), "m7g.2xlarge");
}

/// The agent runs on one installed pool and the worker on another, both on 2 x m7g.xlarge. A
/// release that moves the agent next to the worker is a change to that pool: the agent has not
/// run there, so the pool has no room for it and the release is refused, though the agent runs.
#[tokio::test]
async fn a_release_that_moves_a_running_daemon_to_a_pool_without_room_is_refused() {
    let agent_on = |pool: &str| {
        let mut stack = release("2");
        stack.resources.get_mut("compute").unwrap().config =
            cluster_with(&[("general", None), ("batch", None)]);
        let agent = &mut stack.resources.get_mut("agent").unwrap().config;
        agent.downcast_mut::<Daemon>().unwrap().pool = Some(pool.to_string());
        let worker = &mut stack.resources.get_mut("worker").unwrap().config;
        worker.downcast_mut::<Container>().unwrap().pool = Some("batch".to_string());
        stack
    };
    let mut settings = settings(SetupManagement::Manual, Some("m7g.xlarge"));
    let general = settings.compute.as_ref().unwrap().pools["general"].clone();
    settings
        .compute
        .as_mut()
        .unwrap()
        .pools
        .insert("batch".to_string(), general);
    let fixture = fixture(agent_on("general")).await;
    let request =
        registration_with(fixture.release_id.clone(), settings, agent_on("general")).await;
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::CREATED, "{json:#}");
    let id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    run(
        &fixture,
        &id,
        agent_on("general"),
        fixture.release_id.as_deref().unwrap(),
        DeploymentStatus::Running,
        ResourceStatus::Running,
    )
    .await;

    plan_update(&fixture, &id, agent_on("general"), &request)
        .await
        .expect("the release that keeps the agent where it runs goes ahead");
    let error = plan_update(&fixture, &id, agent_on("batch"), &request)
        .await
        .expect_err("the moved agent does not fit next to the worker");
    assert!(
        error.contains(&REFUSAL.replace("Pool 'general'", "Pool 'batch'")),
        "{error}"
    );
}

/// Preparing a stack can add containers of its own to a pool, such as the gateway of a sandbox
/// with internet egress. An automatic pool gets a machine that holds them too.
#[tokio::test]
async fn an_automatic_pool_has_room_for_the_containers_preparation_adds() {
    let mut machines = Vec::new();
    for agent in [None, Some("2")] {
        let mut stack = release(agent.unwrap_or("2"));
        if agent.is_none() {
            stack.resources.shift_remove("agent");
        }
        let worker = stack.resources.get_mut("worker").unwrap();
        worker.config.downcast_mut::<Container>().unwrap().cpu = ResourceSpec {
            min: "1.2".to_string(),
            desired: "1.2".to_string(),
        };
        let sandbox = Sandbox::new("sandbox".into())
            .code(SandboxCode::Image {
                image: "example.invalid/base:1".into(),
                bundled_from: None,
            })
            .egress(SandboxEgress::Internet)
            .lifecycle(SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        stack.resources.insert(
            "sandbox".to_string(),
            ResourceEntry {
                config: Resource::new(sandbox),
                ..stack.resources["worker"].clone()
            },
        );
        let mut settings = settings(SetupManagement::Manual, None);
        settings.compute.as_mut().unwrap().pools.insert(
            "general".to_string(),
            ComputePoolSelection::Fixed {
                machines: 1,
                machine: None,
                failure_domains: None,
                data_disk_gib: None,
            },
        );
        machines.push(match plan_install(stack, settings).await {
            Ok(planned) => machine_in(&planned.resources["compute"].config).to_string(),
            Err(error) => error.to_string(),
        });
    }
    assert_eq!(machines, ["t4g.xlarge", "m7g.2xlarge"]);
}

/// A pool nothing runs on yet still gets a machine when it chooses one automatically.
#[tokio::test]
async fn an_automatic_pool_without_workloads_gets_a_machine() {
    let mut stack = release("2");
    stack.resources.retain(|id, _| id == "compute");
    stack.resources.get_mut("compute").unwrap().config = cluster_with(&[("general", None)]);
    let planned = plan_install(stack, settings(SetupManagement::Manual, None))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        machine_in(&planned.resources["compute"].config),
        "t4g.medium"
    );
}

/// The first deployment of an imported setup does not check daemon room, so a worker turned on
/// when setup runs again is checked at registration even though the machines are the same.
#[tokio::test]
async fn setup_run_again_with_a_worker_turned_on_is_refused_without_room_for_it() {
    let fixture = fixture(gated_release(false)).await;
    let mut request = registration(
        fixture.release_id.clone(),
        settings(SetupManagement::Manual, Some("m7g.xlarge")),
    )
    .await;
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::CREATED, "{json:#}");
    let id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    let release_id = fixture.release_id.clone().unwrap();
    run(
        &fixture,
        &id,
        gated_release(false),
        &release_id,
        DeploymentStatus::ProvisioningFailed,
        ResourceStatus::ProvisionFailed,
    )
    .await;
    request
        .input_values
        .insert("workerEnabled".into(), serde_json::json!(true));
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json:#}");
    assert!(json.to_string().contains(REFUSAL), "{json:#}");
}

/// An install from before compute choices were stored: the release names the machine and the
/// setup sends no choice.
#[tokio::test]
async fn setup_run_again_without_a_compute_choice_is_accepted_on_a_short_pool() {
    let declared = |agent_cpu: &str| {
        let mut stack = release(agent_cpu);
        stack.resources.get_mut("compute").unwrap().config =
            cluster_with(&[("general", Some("m7g.xlarge"))]);
        stack
    };
    let fixture = fixture(declared("0.1")).await;
    let mut request = registration_with(
        fixture.release_id.clone(),
        StackSettings::default(),
        declared("0.1"),
    )
    .await;
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::CREATED, "{json:#}");
    let id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    let running = publish(&fixture, declared("2")).await;
    fixture
        .deployment_store
        .set_deployment_desired_release(&alien_manager::auth::Subject::system(), &id, &running)
        .await
        .unwrap();
    run(
        &fixture,
        &id,
        declared("2"),
        &running,
        DeploymentStatus::Running,
        ResourceStatus::ProvisionFailed,
    )
    .await;
    request.release_id = Some(running);
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");
    assert_eq!(recorded_machine(&fixture, &id).await, "m7g.xlarge");
}

/// The 2 vCPU agent runs alone on 2 x m7g.xlarge. A newer release adds the 2 vCPU worker, which
/// does not fit next to the agent: setup run again for it is refused, though the compute choice
/// is the same.
#[tokio::test]
async fn setup_run_again_for_a_release_that_adds_a_workload_without_room_is_refused() {
    let agent_alone = || {
        let mut stack = release("2");
        stack.resources.shift_remove("worker");
        stack
    };
    let fixture = fixture(agent_alone()).await;
    let request = registration_with(
        fixture.release_id.clone(),
        settings(SetupManagement::Manual, Some("m7g.xlarge")),
        agent_alone(),
    )
    .await;
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::CREATED, "{json:#}");
    let id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    run(
        &fixture,
        &id,
        agent_alone(),
        fixture.release_id.as_deref().unwrap(),
        DeploymentStatus::Running,
        ResourceStatus::Running,
    )
    .await;

    let with_worker = publish(&fixture, release("2")).await;
    fixture
        .deployment_store
        .set_deployment_desired_release(&alien_manager::auth::Subject::system(), &id, &with_worker)
        .await
        .unwrap();
    let request = registration_with(
        Some(with_worker),
        settings(SetupManagement::Manual, Some("m7g.xlarge")),
        release("2"),
    )
    .await;
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json:#}");
    assert!(json.to_string().contains(REFUSAL), "{json:#}");
}

/// The release names `machines` x m7g.2xlarge for a 3.5 vCPU agent and nine 1 vCPU worker
/// replicas. The agent leaves 4.00 vCPU on each machine, so three machines hold the worker and
/// two do not. Two machines pass the fleet check, which counts the agent once, so only the
/// daemon room check refuses them.
fn named_fleet(machines: u32) -> Stack {
    let mut stack = release("3.5");
    let mut cluster = cluster_with(&[("general", Some("m7g.2xlarge"))]);
    let group = &mut cluster
        .downcast_mut::<ComputeCluster>()
        .unwrap()
        .capacity_groups[0];
    group.min_size = machines;
    group.max_size = machines;
    stack.resources.get_mut("compute").unwrap().config = cluster;
    let worker = &mut stack.resources.get_mut("worker").unwrap().config;
    let worker = worker.downcast_mut::<Container>().unwrap();
    worker.cpu = ResourceSpec {
        min: "1".to_string(),
        desired: "1".to_string(),
    };
    worker.replicas = Some(9);
    stack
}

/// A release, or a setup run again, that names fewer of the machines a pool runs on is a change:
/// the daemon room refuses it instead of warning.
#[tokio::test]
async fn fewer_named_machines_without_room_for_the_daemon_are_refused() {
    const TOO_SMALL: &str =
        "Pool 'general' is too small for its containers: 2 x m7g.2xlarge hold 8.00 vCPU";
    let fixture = fixture(named_fleet(3)).await;
    let mut request = registration_with(
        fixture.release_id.clone(),
        StackSettings::default(),
        named_fleet(3),
    )
    .await;
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::CREATED, "{json:#}");
    let id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    run(
        &fixture,
        &id,
        named_fleet(3),
        fixture.release_id.as_deref().unwrap(),
        DeploymentStatus::Running,
        ResourceStatus::Running,
    )
    .await;

    plan_update(&fixture, &id, named_fleet(3), &request)
        .await
        .expect("the installed machines hold the agent and the worker");
    let error = plan_update(&fixture, &id, named_fleet(2), &request)
        .await
        .expect_err("two machines leave too little room next to the agent");
    assert!(error.contains(TOO_SMALL), "{error}");

    let smaller = publish(&fixture, named_fleet(2)).await;
    fixture
        .deployment_store
        .set_deployment_desired_release(&alien_manager::auth::Subject::system(), &id, &smaller)
        .await
        .unwrap();
    request.release_id = Some(smaller);
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json:#}");
    assert!(json.to_string().contains(TOO_SMALL), "{json:#}");
}

/// An empty setup emitter for the cluster, containers and daemons, which the built-in registries
/// do not register.
struct ClusterSetup;

impl alien_terraform::TfEmitter for ClusterSetup {
    fn emit(
        &self,
        _: &alien_core::import::EmitContext<'_>,
    ) -> alien_core::Result<alien_terraform::TfFragment> {
        Ok(Default::default())
    }

    fn emit_import_ref(
        &self,
        _: &alien_core::import::EmitContext<'_>,
    ) -> alien_core::Result<hcl::expr::Expression> {
        Ok(hcl::expr::Expression::Object(Default::default()))
    }
}

impl alien_cloudformation::CfEmitter for ClusterSetup {
    fn emit_resources(
        &self,
        _: &alien_core::import::EmitContext<'_>,
    ) -> alien_core::Result<Vec<alien_cloudformation::CfResource>> {
        Ok(Vec::new())
    }

    fn emit_import_ref(
        &self,
        _: &alien_core::import::EmitContext<'_>,
    ) -> alien_core::Result<alien_cloudformation::CfExpression> {
        Ok(alien_cloudformation::CfExpression::object([(
            "clusterId",
            alien_cloudformation::CfExpression::from("compute"),
        )]))
    }
}

/// The `compute` settings a CloudFormation stack created with the default parameters registers.
/// The registration handler reads number parameters back from their strings.
fn cloudformation_compute(prepared: &Stack, source: &Stack, settings: &StackSettings) -> Value {
    fn find<'a>(value: &'a Value) -> Option<&'a Value> {
        match value {
            Value::Object(map) => map
                .get("compute")
                .filter(|compute| compute.get("pools").is_some())
                .or_else(|| map.values().find_map(find)),
            Value::Array(items) => items.iter().find_map(find),
            _ => None,
        }
    }
    fn resolve(value: &Value, parameters: &Value) -> Value {
        match value {
            Value::Object(map) => match map.get("Ref").and_then(Value::as_str) {
                Some(name) if parameters[name]["Type"] == "Number" => {
                    let default = &parameters[name]["Default"];
                    default.as_str().map_or_else(
                        || default.clone(),
                        |text| text.parse::<u64>().unwrap().into(),
                    )
                }
                Some(name) => parameters[name]["Default"].clone(),
                None => map
                    .iter()
                    .map(|(key, value)| (key.clone(), resolve(value, parameters)))
                    .collect(),
            },
            value => value.clone(),
        }
    }
    let mut registry = alien_cloudformation::CfRegistry::built_in();
    for resource_type in [
        ComputeCluster::RESOURCE_TYPE,
        Container::RESOURCE_TYPE,
        Daemon::RESOURCE_TYPE,
    ] {
        registry.register(resource_type, Platform::Aws, ClusterSetup);
    }
    let template = alien_cloudformation::generate_cloudformation_template(
        prepared,
        alien_cloudformation::CloudFormationOptions {
            registry: &registry,
            target: alien_cloudformation::CloudFormationTarget::Aws,
            source_stack: source,
            stack_settings: settings.clone(),
            setup_target: "aws".to_string(),
            setup_fingerprint: "test".to_string(),
            setup_fingerprint_version: 1,
            registration: alien_cloudformation::RegistrationMode::CustomResource {
                lambda_arn: "arn:aws:lambda:us-east-1:111122223333:function:register".to_string(),
                callback_url: None,
            },
            description: None,
            management_trust: Default::default(),
            pins: Default::default(),
        },
    )
    .expect("the template renders");
    let template = serde_json::to_value(&template).unwrap();
    for section in ["Resources", "Outputs"] {
        assert!(
            !template[section].to_string().contains("m7g."),
            "{section} name a machine"
        );
    }
    let compute = find(&template["Resources"]).expect("the registration carries the pools");
    resolve(compute, &template["Parameters"])
}

/// The `compute` settings a Terraform module applied with the default variables registers.
fn terraform_compute(prepared: &Stack, settings: &StackSettings) -> Value {
    let mut registry = alien_terraform::TfRegistry::built_in();
    for resource_type in [
        ComputeCluster::RESOURCE_TYPE,
        Container::RESOURCE_TYPE,
        Daemon::RESOURCE_TYPE,
    ] {
        registry.register(resource_type, Platform::Aws, ClusterSetup);
    }
    let module = alien_terraform::generate_terraform_module(
        prepared,
        alien_terraform::TerraformTarget::Aws,
        alien_terraform::TerraformOptions {
            registry: &registry,
            display_name: None,
            stack_settings: settings.clone(),
            registration: None,
            setup_identity: None,
            helm_install: None,
            supported_aws_regions: Vec::new(),
            pins: Default::default(),
        },
    )
    .expect("the module renders");
    for (name, body) in module.iter() {
        assert!(!body.contains("m7g."), "{name} names a machine");
    }
    let variables = module
        .iter()
        .find(|(name, _)| *name == "variables.tf")
        .map(|(_, body)| body.to_string())
        .unwrap();
    let variables: hcl::Body = hcl::parse(&variables).unwrap();
    variables
        .blocks()
        .flat_map(|block| block.body().attributes())
        .filter_map(|attribute| match attribute.expr() {
            hcl::Expression::String(default) => serde_json::from_str::<Value>(default).ok(),
            _ => None,
        })
        .find_map(|settings| settings.get("compute").cloned())
        .expect("the module's settings carry the pools")
}

/// A setup template is prepared without the daemon rule, so it plans a smaller machine than
/// registration. The registration the template sends carries no machine: the deployment runs the
/// one registration planned, and the next release neither asks for setup nor replaces machines.
#[tokio::test]
async fn an_automatic_pool_whose_template_planned_a_smaller_machine_runs_the_bigger_one() {
    let automatic = settings(SetupManagement::Manual, None);
    let request = aws_s3_import_request("acme-prod", "us-east-1", "unused", "unused");
    let template_config = DeploymentConfig {
        stack_settings: automatic.clone(),
        ..config(&request)
    };
    let prepared = PreflightRunner::new()
        .apply_mutations(
            release("2"),
            &StackState::new(Platform::Aws),
            &template_config,
        )
        .await
        .expect("the setup prepares");
    assert_eq!(
        machine_in(&prepared.resources["compute"].config),
        "m7g.xlarge",
        "the template plans without the daemons"
    );
    for (setup, compute) in [
        (
            "CloudFormation",
            cloudformation_compute(&prepared, &release("2"), &automatic),
        ),
        ("Terraform", terraform_compute(&prepared, &automatic)),
    ] {
        let registered = StackSettings {
            compute: Some(serde_json::from_value(compute).unwrap()),
            ..automatic.clone()
        };
        assert_eq!(registered, automatic, "{setup} registers no machine");

        let fixture = fixture(release("2")).await;
        let request = registration_with(fixture.release_id.clone(), registered, release("2")).await;
        let (status, json) = register(&fixture, &request).await;
        assert_eq!(status, StatusCode::CREATED, "{setup}: {json:#}");
        let id = serde_json::from_value::<StackImportResponse>(json)
            .unwrap()
            .deployment_id;

        // The first deployment runs what registration recorded.
        let metadata = stored(&fixture, &id).await.runtime_metadata.unwrap();
        let recorded = metadata.prepared_stack.unwrap();
        assert_eq!(
            machine_in(&recorded.resources["compute"].config),
            "m7g.2xlarge",
            "{setup}"
        );
        assert_eq!(recorded_machine(&fixture, &id).await, "m7g.2xlarge");
        assert!(metadata.setup_update_authorization.is_none(), "{setup}");

        // Planned again before anything runs, it stays the same.
        let (planned, _) = plan_update(&fixture, &id, release("2"), &request)
            .await
            .unwrap_or_else(|error| panic!("{setup}: {error}"));
        assert_eq!(
            planned.setup_update_digest(),
            recorded.setup_update_digest(),
            "{setup}"
        );

        run(
            &fixture,
            &id,
            release("2"),
            fixture.release_id.as_deref().unwrap(),
            DeploymentStatus::Running,
            ResourceStatus::Running,
        )
        .await;
        let mut next = release("2");
        next.resources
            .get_mut("worker")
            .unwrap()
            .config
            .downcast_mut::<Container>()
            .unwrap()
            .code = ContainerCode::Image {
            image: "worker:2".to_string(),
        };
        let (planned, _) = plan_update(&fixture, &id, next, &request)
            .await
            .unwrap_or_else(|error| panic!("{setup}: {error}"));
        assert_eq!(
            planned.setup_update_digest(),
            recorded.setup_update_digest(),
            "{setup}: the release needs no setup"
        );
        let state = stored(&fixture, &id).await.stack_state.unwrap();
        assert_eq!(
            planned.resources["compute"].config, state.resources["compute"].config,
            "{setup}: the cluster does not change"
        );
    }
}

/// Setup runs again for `next` on an install of `installed` whose host keeps `kept`. The module
/// sends `sent`. Plans the waiting update with the settings the host saved; returns them and the
/// pool's planned size.
async fn update_after_setup_runs_again(
    installed: Stack,
    kept: StackSettings,
    next: Stack,
    sent: StackSettings,
) -> Result<(StackSettings, u32), String> {
    let mut fixture = fixture(installed.clone()).await;
    fixture.state.deployment_store =
        Arc::new(SqliteDeploymentStore::new(fixture.db.clone()).with_compute_kept_over_setup());
    let mut request = registration_with(fixture.release_id.clone(), kept, installed.clone()).await;
    let (status, json) = register(&fixture, &request).await;
    assert!(status.is_success(), "{json:#}");
    let id = serde_json::from_value::<StackImportResponse>(json)
        .unwrap()
        .deployment_id;
    run(
        &fixture,
        &id,
        installed,
        request.release_id.as_deref().unwrap(),
        DeploymentStatus::Running,
        ResourceStatus::Running,
    )
    .await;

    let next_id = publish(&fixture, next.clone()).await;
    request = registration_with(Some(next_id), sent, next.clone()).await;
    request.setup_fingerprint = "updated".to_string();
    let (status, json) = register(&fixture, &request).await;
    assert_eq!(status, StatusCode::OK, "{json:#}");

    let saved = stored(&fixture, &id).await.stack_settings.unwrap();
    request.stack_settings = saved.clone();
    let (planned, authorized) = plan_update(&fixture, &id, next, &request).await?;
    assert!(authorized, "setup authorized the update");
    let cluster = planned.resources["compute"]
        .config
        .downcast_ref::<ComputeCluster>()
        .unwrap();
    Ok((saved, cluster.capacity_groups[0].max_size))
}

/// [`settings`] with this many machines.
fn settings_with(count: u32) -> StackSettings {
    let mut settings = settings(SetupManagement::Manual, Some("m7g.xlarge"));
    let pools = &mut settings.compute.as_mut().unwrap().pools;
    let Some(ComputePoolSelection::Fixed { machines, .. }) = pools.get_mut("general") else {
        panic!("the pool is fixed");
    };
    *machines = count;
    settings
}

#[tokio::test]
async fn setup_run_again_with_the_kept_machine_count_authorizes_the_update() {
    let next = release("0.1").add_extra_storage("extras");
    let kept = settings_with(2);
    assert_eq!(
        update_after_setup_runs_again(release("0.1"), kept.clone(), next, kept.clone()).await,
        Ok((kept, 2))
    );
}

#[tokio::test]
async fn setup_run_again_with_the_count_from_before_a_resize_authorizes_the_update() {
    let next = release("0.1").add_extra_storage("extras");
    let kept = settings_with(2);
    assert_eq!(
        update_after_setup_runs_again(release("0.1"), kept.clone(), next, settings_with(1)).await,
        Ok((kept, 2))
    );
}

/// The saved size of a container the release removes does not refuse the registration.
#[tokio::test]
async fn setup_run_again_for_a_release_without_a_sized_container_authorizes_the_update() {
    let mut installed = release("0.1");
    let mut retired = installed.resources["worker"].clone();
    let container = retired.config.downcast_mut::<Container>().unwrap();
    container.id = "retired".to_string();
    installed.resources.insert("retired".to_string(), retired);
    let mut kept = settings_with(2);
    kept.compute.as_mut().unwrap().containers.insert(
        "retired".to_string(),
        ContainerResourceSelection {
            memory: Some("2Gi".to_string()),
            ..Default::default()
        },
    );
    let next = release("0.1").add_extra_storage("extras");
    assert_eq!(
        update_after_setup_runs_again(installed, kept.clone(), next, settings_with(1)).await,
        Ok((kept, 2))
    );
}

/// A pool the release removes is not saved again from the kept compute (ALIEN-9805).
#[tokio::test]
async fn setup_run_again_for_a_release_without_a_pool_saves_no_choice_for_it() {
    let mut installed = release("0.1");
    let mut batch = installed.resources["worker"].clone();
    let container = batch.config.downcast_mut::<Container>().unwrap();
    container.id = "batch".to_string();
    container.pool = Some("jobs".to_string());
    installed.resources.insert("batch".to_string(), batch);
    let mut kept = settings_with(2);
    let pools = &mut kept.compute.as_mut().unwrap().pools;
    pools.insert("jobs".to_string(), pools["general"].clone());
    let next = release("0.1").add_extra_storage("extras");
    assert_eq!(
        update_after_setup_runs_again(installed, kept, next, settings_with(1)).await,
        Ok((settings_with(2), 2))
    );
}
