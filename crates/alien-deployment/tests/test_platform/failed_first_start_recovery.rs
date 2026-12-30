//! A workload that failed its first start, on machines that also have to change, through the
//! full deployment loop. The workload waits for the machines before it starts again.

use super::*;
use alien_core::{ResourceRef, ResourceStatus};
use alien_infra::{
    give_test_worker_setup_grant, test_worker_configs_deployed, test_worker_deletes_issued,
    withhold_test_worker_setup_grant, StackResourceStateExt, TestSetupGrant,
};

struct Install {
    machines: String,
    agent: String,
}

impl Install {
    fn named(name: &str) -> Self {
        Self {
            machines: format!("first-start-machines-{name}"),
            agent: format!("first-start-agent-{name}"),
        }
    }

    fn machines_only(&self, image: &str) -> Stack {
        let mut stack = create_test_stack("first-start", &self.machines);
        add_live_worker(&mut stack, image_worker(&self.machines, image, 1024));
        stack
    }

    fn with_agent(&self, machines_image: &str, agent: Worker) -> Stack {
        let mut stack = self.machines_only(machines_image);
        add_live_worker(&mut stack, agent);
        stack.resources[&self.agent]
            .dependencies
            .push(ResourceRef::new("worker".into(), &self.machines));
        stack
    }

    fn agent(&self, image: &str) -> Worker {
        image_worker(&self.agent, image, 1024)
    }

    /// Its create gives up while it waits to become available, after the worker was created.
    /// The update flow can start from that checkpoint.
    fn agent_that_never_starts(&self, image: &str) -> Worker {
        let mut agent = self.agent(image);
        agent
            .environment
            .insert("SIMULATE_STAY_EXHAUSTION".into(), "2".into());
        agent
    }

    /// A running deployment whose `rel_v2` added an agent that failed its first start.
    async fn failed_first_start(&self, config: &DeploymentConfig) -> DeploymentState {
        let mut state = run_to_completion(
            create_initial_state(self.machines_only("test:v1")),
            config.clone(),
        )
        .await;
        assert_eq!(state.status, DeploymentStatus::Running);
        start_update(
            &mut state,
            release_of(
                "rel_v2",
                self.with_agent("test:v1", self.agent_that_never_starts("test:v2")),
            ),
        );
        let state = run_to_completion(state, config.clone()).await;
        assert_eq!(state.status, DeploymentStatus::UpdateFailed);
        self.assert_agent_failed_first_start(&state);
        state
    }

    fn assert_agent_failed_first_start(&self, state: &DeploymentState) {
        assert_eq!(
            self.resource(state, &self.machines).status,
            ResourceStatus::Running
        );
        self.assert_agent_checkpoint_kept(state);
    }

    fn assert_agent_checkpoint_kept(&self, state: &DeploymentState) {
        let agent = self.resource(state, &self.agent);
        assert_eq!(agent.status, ResourceStatus::ProvisionFailed);
        assert_eq!(
            agent.last_failed_state.as_ref().unwrap()["state"],
            "createWorkerPolling"
        );
    }

    fn resource<'a>(
        &self,
        state: &'a DeploymentState,
        id: &str,
    ) -> &'a alien_core::StackResourceState {
        &state.stack_state.as_ref().unwrap().resources[id]
    }

    fn assert_converged(&self, state: &DeploymentState) {
        assert_eq!(state.status, DeploymentStatus::Running, "{state:#?}");
        assert!(state.error.is_none());
        for id in [&self.machines, &self.agent] {
            let resource = self.resource(state, id);
            assert_eq!(resource.status, ResourceStatus::Running);
            assert!(resource.error.is_none());
            assert!(test_worker_deletes_issued(&identifier(id)).is_empty());
        }
    }
}

fn identifier(id: &str) -> String {
    format!("test:worker:{id}")
}

/// Accepts one retry of `state` and runs it until the deployment settles.
async fn retry(mut state: DeploymentState, config: &DeploymentConfig) -> DeploymentState {
    let failed = state.status;
    request_retry(&mut state);
    let state = crate::support::step(state, config.clone(), ClientConfig::Test, None)
        .await
        .expect("the retry is accepted")
        .state;
    assert_ne!(state.status, failed);
    run_to_completion(state, config.clone()).await
}

#[tokio::test]
async fn one_retry_finishes_the_machines_and_then_starts_the_workload() {
    let _vault = test_vault_env().await;
    let install = Install::named("converges");
    let config = create_test_config("first-start", false);
    let mut state = install.failed_first_start(&config).await;

    state.target_release = Some(release_of(
        "rel_v3",
        install.with_agent("test:v3", install.agent("test:v3")),
    ));
    request_retry(&mut state);
    for _ in 0..MAX_STEPS {
        let machines_ready = deployed_worker_image(&state, &install.machines) == "test:v3"
            && install.resource(&state, &install.machines).status == ResourceStatus::Running;
        state = crate::support::step(state, config.clone(), ClientConfig::Test, None)
            .await
            .unwrap()
            .state;
        if images_sent(&install.agent).len() > 1 {
            assert!(
                machines_ready,
                "the workload must not start again before its machines are ready"
            );
        }
        if matches!(
            state.status,
            DeploymentStatus::Running | DeploymentStatus::UpdateFailed
        ) {
            break;
        }
    }

    install.assert_converged(&state);
    assert_eq!(images_sent(&install.machines), ["test:v1", "test:v3"]);
    assert_eq!(images_sent(&install.agent), ["test:v2", "test:v3"]);
    assert_eq!(release_id(state.current_release.as_ref()), Some("rel_v3"));
}

#[tokio::test]
async fn one_retry_recovers_a_saved_state_whose_machines_were_stopped_by_the_workload() {
    let _vault = test_vault_env().await;
    let install = Install::named("saved-state");
    let config = create_test_config("first-start", false);
    let mut state = install.failed_first_start(&config).await;

    state.target_release = Some(release_of(
        "rel_v3",
        install.with_agent("test:v3", install.agent("test:v3")),
    ));
    request_retry(&mut state);
    for _ in 0..3 {
        state = crate::support::step(state, config.clone(), ClientConfig::Test, None)
            .await
            .unwrap()
            .state;
    }
    // Machines stopped part-way through their update, blamed on the workload that waits for them.
    state.status = DeploymentStatus::UpdateFailed;
    let resources = &mut state.stack_state.as_mut().unwrap().resources;
    let machines = resources.get_mut(&install.machines).unwrap();
    let checkpoint = machines
        .last_failed_state
        .take()
        .or(machines.internal_state.take());
    assert_eq!(checkpoint.as_ref().unwrap()["state"], "updateCodePolling");
    machines.status = ResourceStatus::UpdateFailed;
    machines.internal_state = checkpoint.clone();
    machines.last_failed_state = checkpoint;
    machines.error = Some(
        alien_error::AlienError::new(alien_deployment::ErrorData::DeploymentInterrupted {
            failed_resource_id: install.agent.clone(),
            failed_resource_type: "worker".to_string(),
        })
        .into_generic(),
    );
    // The earliest records keep the runnable checkpoint and no separate failed one.
    let agent = resources.get_mut(&install.agent).unwrap();
    agent.internal_state = agent.last_failed_state.take();
    assert!(agent.get_last_failed_controller().unwrap().is_none());

    let state = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
    let state = retry(state, &config).await;

    install.assert_converged(&state);
    assert_eq!(images_sent(&install.machines), ["test:v1", "test:v3"]);
    assert_eq!(images_sent(&install.agent), ["test:v2", "test:v3"]);
}

#[tokio::test]
async fn a_workload_that_fails_again_on_ready_machines_fails_the_update() {
    let _vault = test_vault_env().await;
    let install = Install::named("fails-again");
    let config = create_test_config("first-start", false);
    let mut state = install.failed_first_start(&config).await;

    let mut broken = install.agent("test:v3");
    broken
        .environment
        .insert("SIMULATE_UPDATE_FAILURE".into(), "true".into());
    state.target_release = Some(release_of("rel_v3", install.with_agent("test:v3", broken)));
    let state = retry(state, &config).await;

    assert_eq!(state.status, DeploymentStatus::UpdateFailed);
    assert_eq!(
        install.resource(&state, &install.machines).status,
        ResourceStatus::Running
    );
    assert_eq!(deployed_worker_image(&state, &install.machines), "test:v3");
    let agent = install.resource(&state, &install.agent);
    assert_eq!(agent.status, ResourceStatus::UpdateFailed);
    assert!(agent
        .error
        .as_ref()
        .unwrap()
        .to_string()
        .contains("Simulated update failure"));
    assert_eq!(images_sent(&install.agent), ["test:v2", "test:v3"]);
}

#[tokio::test]
async fn machines_that_fail_for_real_fail_the_update_the_workload_waits_for() {
    let _vault = test_vault_env().await;
    let install = Install::named("machines-fail");
    let config = create_test_config("first-start", false);
    let mut state = install.failed_first_start(&config).await;

    withhold_test_worker_setup_grant(&install.machines, TestSetupGrant::Update);
    let sibling = "first-start-sibling-machines-fail";
    let mut target = install.with_agent("test:v3", install.agent("test:v3"));
    add_live_worker(&mut target, image_worker(sibling, "test:v3", 1024));
    state.target_release = Some(release_of("rel_v3", target));
    let state = retry(state, &config).await;
    give_test_worker_setup_grant(&install.machines);

    assert_eq!(state.status, DeploymentStatus::UpdateFailed);
    let error_of = |id: &str| install.resource(&state, id).error.clone().unwrap();
    assert_eq!(
        install.resource(&state, &install.machines).status,
        ResourceStatus::UpdateFailed
    );
    assert_eq!(
        error_of(&install.machines).code,
        "MANAGEMENT_PERMISSION_MISSING"
    );
    let interrupted = error_of(sibling);
    assert_eq!(interrupted.code, "DEPLOYMENT_INTERRUPTED");
    assert!(
        interrupted.message.contains(&install.machines),
        "{interrupted}"
    );
    install.assert_agent_checkpoint_kept(&state);
    assert_eq!(
        images_sent(&install.agent),
        ["test:v2"],
        "the workload must not start again on machines that failed"
    );

    let state = retry(state, &config).await;
    install.assert_converged(&state);
}

/// A retry resumes a create whose only change is the version of a secret the deployer rewrote.
/// The create that fails again is a failure, not an update that has yet to start.
#[tokio::test]
async fn a_create_that_fails_again_after_its_secret_was_rewritten_fails_the_update() {
    use alien_bindings::Vault as _;

    let vault = test_vault_env().await;
    let install = Install::named("rewritten-secret");
    let config = create_test_config("first-start", false);
    let with_secret = |mut stack: Stack| {
        stack.inputs = vec![database_password_input()];
        stack
    };
    vault
        .customer_vault()
        .set_secret("database-password", "customer-value-v1")
        .await
        .unwrap();
    let mut state = run_to_completion(
        create_initial_state(with_secret(install.machines_only("test:v1"))),
        config.clone(),
    )
    .await;
    assert_eq!(state.status, DeploymentStatus::Running);
    start_update(
        &mut state,
        release_of(
            "rel_v2",
            with_secret(install.with_agent("test:v1", install.agent_that_never_starts("test:v2"))),
        ),
    );
    let state = run_to_completion(state, config.clone()).await;
    assert_eq!(state.status, DeploymentStatus::UpdateFailed);
    install.assert_agent_failed_first_start(&state);
    let failed_with = deployer_secret_version(&state, &install.agent);

    vault
        .customer_vault()
        .set_secret("database-password", "customer-value-v2")
        .await
        .unwrap();
    let state = retry(state, &config).await;

    assert_eq!(state.status, DeploymentStatus::UpdateFailed);
    install.assert_agent_failed_first_start(&state);
    assert_ne!(
        deployer_secret_version(&state, &install.machines),
        failed_with,
        "the rewritten secret reached the stack"
    );
    assert_eq!(
        deployer_secret_version(&state, &install.agent),
        failed_with,
        "the create resumed as it was recorded"
    );
}

/// A first install shares the completion rule: the retry runs through provisioning.
#[tokio::test]
async fn one_retry_finishes_a_first_install_whose_settings_changed() {
    let _vault = test_vault_env().await;
    let install = Install::named("first-install");
    let state = run_to_completion(
        create_initial_state(
            install.with_agent("test:v1", install.agent_that_never_starts("test:v1")),
        ),
        create_test_config("first-start", false),
    )
    .await;
    assert_eq!(state.status, DeploymentStatus::ProvisioningFailed);
    install.assert_agent_failed_first_start(&state);

    let mut changed = create_test_config("first-start-changed", false);
    changed.environment_variables.variables[0].value = "changed".to_string();
    let state = retry(state, &changed).await;

    install.assert_converged(&state);
    for id in [&install.machines, &install.agent] {
        assert_eq!(
            test_worker_configs_deployed(&identifier(id))
                .last()
                .unwrap()
                .environment["PLAIN_VAR"],
            "changed"
        );
    }
}
