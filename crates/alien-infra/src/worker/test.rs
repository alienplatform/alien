use alien_error::{AlienError, Context};
use std::sync::Mutex;
use std::time::Duration;
use tracing::{info, warn};

use crate::core::ResourceControllerContext;
use crate::error::{ErrorData, Result};
use alien_core::{ResourceOutputs, ResourceRef, ResourceStatus, Worker, WorkerOutputs};
use alien_macros::controller;

pub(crate) const CREATE_POLL_COUNT: u32 = 3; // Reduced from 5 for faster tests
pub(crate) const UPDATE_POLL_COUNT: u32 = 2; // Reduced from 3
pub(crate) const DELETE_POLL_COUNT: u32 = 2; // Reduced from 3
pub(crate) const POLL_DELAY_MS: u64 = 50; // Short delay for tests

/// Every delete the test controller issued against a created worker: its identifier and the
/// config the delete handler saw.
static ISSUED_DELETES: Mutex<Vec<(String, Worker)>> = Mutex::new(Vec::new());

/// The configs seen by each delete issued against the worker with this identifier, in order.
///
/// Process-wide, so tests that read it should give their workers unique ids.
pub fn test_worker_deletes_issued(identifier: &str) -> Vec<Worker> {
    ISSUED_DELETES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .filter(|(issued_for, _)| issued_for == identifier)
        .map(|(_, config)| config.clone())
        .collect()
}

/// Workers whose controller asks for an update with their config unchanged, as a rotated secret
/// does for a real one.
static UPDATE_REQUESTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Makes the test controller of the worker with this identifier ask for an update while its
/// config is unchanged (`true`), or stop asking (`false`).
pub fn request_test_worker_update(identifier: &str, requested: bool) {
    let mut ids = UPDATE_REQUESTED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    ids.retain(|id| id != identifier);
    if requested {
        ids.push(identifier.to_string());
    }
}

/// Workers whose pending update also holds the creation of their dependents, as a sandbox's
/// image build does. A worker not listed here does not: its update never blocks a new dependent.
static HOLDS_DEPENDENT_CREATION: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Makes a pending update of the test controller of the worker with this identifier hold the
/// creation of its dependents (`true`, as for a sandbox), or not (`false`, the default).
pub fn hold_dependent_creation_of_test_worker(identifier: &str, holds: bool) {
    let mut ids = HOLDS_DEPENDENT_CREATION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    ids.retain(|id| id != identifier);
    if holds {
        ids.push(identifier.to_string());
    }
}

/// Workers whose update check fails, as one that cannot compute its inputs does.
static UPDATE_CHECK_FAILING: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Makes the update check of the test controller of the worker with this identifier fail
/// (`true`), or work again (`false`).
pub fn fail_test_worker_update_check(identifier: &str, failing: bool) {
    let mut ids = UPDATE_CHECK_FAILING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    ids.retain(|id| id != identifier);
    if failing {
        ids.push(identifier.to_string());
    }
}

/// Workers whose delete the test controller denies, as a role without the delete permission
/// would, and how many deletes it denied for each.
static DENIED_DELETES: Mutex<Vec<(String, u32)>> = Mutex::new(Vec::new());

/// Makes every delete of the worker with this identifier fail with access denied at the step
/// that deletes it (the second delete step), before anything is deleted, until
/// [`allow_test_worker_deletes`].
pub fn deny_test_worker_deletes(identifier: &str) {
    let mut denied = DENIED_DELETES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !denied.iter().any(|(id, _)| id == identifier) {
        denied.push((identifier.to_string(), 0));
    }
}

/// Grants the delete permission back. Returns how many deletes were denied meanwhile.
pub fn allow_test_worker_deletes(identifier: &str) -> u32 {
    let mut denied = DENIED_DELETES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let count = denied
        .iter()
        .find(|(id, _)| id == identifier)
        .map_or(0, |(_, count)| *count);
    denied.retain(|(id, _)| id != identifier);
    count
}

/// How many deletes of this worker were denied so far.
pub fn test_worker_deletes_denied(identifier: &str) -> u32 {
    DENIED_DELETES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .find(|(id, _)| id == identifier)
        .map_or(0, |(_, count)| *count)
}

/// Counts and reports a denied delete, or `false` when deletes are allowed.
fn delete_denied(identifier: &str) -> bool {
    let mut denied = DENIED_DELETES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match denied.iter_mut().find(|(id, _)| id == identifier) {
        Some((_, count)) => {
            *count += 1;
            true
        }
        None => false,
    }
}

/// The step of a test worker that needs something only the installation's setup provides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestSetupGrant {
    /// CreateWorker needs setup-owned configuration rewritten, as a workload role whose trust
    /// does not admit the nodes that run the worker.
    Create,
    /// UpdateConfigPolling, a step after the update started, needs a management permission,
    /// as an update that grows a volume and must read its modification state.
    Update,
}

/// Workers whose step needs something only setup provides, by worker id, with how many
/// times the step was refused.
static SETUP_GRANTS_WITHHELD: Mutex<Vec<(String, TestSetupGrant, u32)>> = Mutex::new(Vec::new());

/// Makes the given step of the worker with this id fail, as it would on an installation whose
/// setup has not granted what the step needs, until [`give_test_worker_setup_grant`].
pub fn withhold_test_worker_setup_grant(worker_id: &str, step: TestSetupGrant) {
    let mut withheld = SETUP_GRANTS_WITHHELD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    withheld.retain(|(id, _, _)| id != worker_id);
    withheld.push((worker_id.to_string(), step, 0));
}

/// What a setup run does for the worker: grants what its step needs. Returns how many times
/// the step was refused meanwhile.
pub fn give_test_worker_setup_grant(worker_id: &str) -> u32 {
    let mut withheld = SETUP_GRANTS_WITHHELD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let refused = withheld
        .iter()
        .find(|(id, _, _)| id == worker_id)
        .map_or(0, |(_, _, refused)| *refused);
    withheld.retain(|(id, _, _)| id != worker_id);
    refused
}

/// Counts a refused step, or `false` when setup granted what it needs.
fn setup_grant_withheld(worker_id: &str, step: TestSetupGrant) -> bool {
    let mut withheld = SETUP_GRANTS_WITHHELD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match withheld
        .iter_mut()
        .find(|(id, withheld_step, _)| id == worker_id && *withheld_step == step)
    {
        Some((_, _, refused)) => {
            *refused += 1;
            true
        }
        None => false,
    }
}

/// Every config the test controller deployed to a worker: in CreateWorker, where a real
/// controller creates the function with its code, and in UpdateStart, where it updates it.
static DEPLOYED_CONFIGS: Mutex<Vec<(String, Worker)>> = Mutex::new(Vec::new());

/// The configs deployed to the worker with this identifier, in order. Unlike the config the
/// executor records for the resource, this is what the worker actually received.
///
/// Process-wide, so tests that read it should give their workers unique ids.
pub fn test_worker_configs_deployed(identifier: &str) -> Vec<Worker> {
    DEPLOYED_CONFIGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .filter(|(deployed_to, _)| deployed_to == identifier)
        .map(|(_, config)| config.clone())
        .collect()
}

fn record_deployed_config(identifier: &str, config: &Worker) {
    DEPLOYED_CONFIGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push((identifier.to_string(), config.clone()));
}

#[controller]
pub struct TestWorkerController {
    /// The identifier of the Test worker, available after creation.
    pub(crate) identifier: Option<String>,
    /// The worker URL, available after URL creation.
    pub(crate) url: Option<String>,
    /// Tracks the number of retryable failures that have occurred for this instance.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) retryable_failures_count: u32,
    /// The target number of retryable failures before succeeding (from SIMULATE_RETRYABLE_FAILURE_COUNT).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) retryable_failure_target: Option<u32>,
    /// Tracks the number of transient failures attempted for this instance.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) transient_failures_attempted: u32,
    /// The target number of transient failures to simulate for this instance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) transient_failure_config: Option<u32>,
    /// Records the highest number of transient failures attempted for reporting/testing.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) transient_failures_recorded: u32,
    /// Counts Ready-handler executions when SIMULATE_OBSERVED_URL_REFRESH is
    /// set; each observation rewrites the url output, emulating a resource
    /// whose outputs mirror external reality (e.g. machine inventory).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) ready_observations: u32,
    /// Set once SIMULATE_OBSERVED_REFRESH_FAIL_ONCE has fired, so the
    /// simulated observation failure happens exactly once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) refresh_failure_simulated: bool,
    /// Polling counter for create worker
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) create_poll_count: u32,
    /// Polling counter for update code
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) update_code_poll_count: u32,
    /// Polling counter for update config
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) update_config_poll_count: u32,
    /// Polling counter for delete
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) delete_poll_count: u32,
    /// Delete attempts failed so far under SIMULATE_DELETE_FAILURE_COUNT.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) delete_failures_count: u32,
    /// Set once DeleteStart deleted the worker, so a repeated delete of it can answer the
    /// way a provider does for an object that is already gone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) worker_delete_issued: bool,
    /// Delete polls failed so far under SIMULATE_DELETE_POLL_FAILURE_COUNT.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) delete_poll_failures_count: u32,
    /// As a dependency: its dependents may apply their updates in its current state.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) dependents_may_update: bool,
    /// As a dependent: it can update against a dependency that is not Running.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) updates_during_dependency_change: bool,
    /// The sandbox versions this workload reports it can still launch, as a container
    /// scheduler reports its replicas' bindings. Absent: the controller cannot tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) launchable_sandbox_versions: Option<crate::core::LaunchableSandboxVersions>,
}

#[controller]
impl TestWorkerController {
    async fn launchable_sandbox_versions(
        &self,
        _ctx: &ResourceControllerContext<'_>,
        _dependent_id: &str,
        _sandbox_id: &str,
    ) -> Result<crate::core::LaunchableSandboxVersions> {
        Ok(self
            .launchable_sandbox_versions
            .clone()
            .unwrap_or(crate::core::LaunchableSandboxVersions::NotObserved))
    }

    fn dependents_may_update(&self) -> bool {
        self.dependents_may_update
    }

    fn updates_during_dependency_change(&self, _dependency: &ResourceRef) -> bool {
        self.updates_during_dependency_change
    }

    fn needs_update_holds_dependent_creation(&self, resource_id: &str) -> bool {
        HOLDS_DEPENDENT_CREATION
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .any(|id| id == resource_id)
    }

    fn needs_update(&self, ctx: &ResourceControllerContext<'_>) -> Result<bool> {
        let worker = ctx.desired_resource_config::<Worker>()?;
        if UPDATE_CHECK_FAILING
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .any(|id| id == &worker.id)
        {
            return Err(AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "the update check cannot run".to_string(),
                resource_id: Some(worker.id.clone()),
            }));
        }
        Ok(UPDATE_REQUESTED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .any(|id| id == &worker.id))
    }

    fn nothing_deleted_yet(&self) -> bool {
        matches!(
            self.state,
            TestWorkerState::DeleteStart | TestWorkerState::DeleteWorker
        ) && !self.worker_delete_issued
    }

    // ─────────────── CREATE FLOW ──────────────────────────────
    #[flow_entry(Create)]
    #[handler(
        state = CreateStart,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn create_start(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<HandlerAction> {
        let target_func = ctx.desired_resource_config::<Worker>()?;

        println!(
            "→ [test-create] Handling CreateStart for `{}`",
            target_func.id
        );

        // --- Initialize retryable failure configuration ---
        if self.retryable_failure_target.is_none() {
            // Check for count-based retryable failures
            if let Some(count_str) = target_func
                .environment
                .get("SIMULATE_RETRYABLE_FAILURE_COUNT")
            {
                if let Ok(count) = count_str.parse::<u32>() {
                    self.retryable_failure_target = Some(count);
                }
            }
            // Check for single retryable failure (backwards compatibility)
            else if target_func
                .environment
                .get("SIMULATE_RETRYABLE_FAILURE")
                .is_some_and(|v| v == "true")
            {
                self.retryable_failure_target = Some(1);
            }
        }

        // --- Simulate retryable failures based on configuration ---
        if let Some(target_failures) = self.retryable_failure_target {
            if self.retryable_failures_count < target_failures {
                self.retryable_failures_count += 1;
                println!(
                    "→ [test-create] TRIGGERING SIMULATED RETRYABLE FAILURE {}/{} for {}",
                    self.retryable_failures_count, target_failures, target_func.id
                );
                return Err(AlienError::new(ErrorData::ExecutionStepFailed {
                    message: format!(
                        "Simulated retryable failure {}/{}",
                        self.retryable_failures_count, target_failures
                    ),
                    resource_id: Some(target_func.id.clone()),
                }));
            }
        }

        // Check for persistent failure mode (fails continuously)
        if target_func
            .environment
            .get("SIMULATE_PERSISTENT_FAILURE")
            .is_some_and(|v| v == "true")
        {
            println!(
                "→ [test-create] TRIGGERING SIMULATED PERSISTENT FAILURE for {}",
                target_func.id
            );
            return Err(AlienError::new(ErrorData::ExecutionStepFailed {
                message: "Simulated persistent failure".to_string(),
                resource_id: Some(target_func.id.clone()),
            }));
        }

        if target_func
            .environment
            .get("SIMULATE_DEPENDENCY_NOT_READY")
            .is_some_and(|v| v == "true")
        {
            return Err(AlienError::new(ErrorData::DependencyNotReady {
                resource_id: target_func.id.clone(),
                dependency_id: "simulated-test-dependency".to_string(),
            }));
        }

        // Initialize transient failure config from environment
        if self.transient_failure_config.is_none() {
            self.transient_failure_config = target_func
                .environment
                .get("SIMULATE_TRANSIENT_FAILURE_COUNT")
                .and_then(|v| v.parse::<u32>().ok());
        }

        // --- Simulate transient failure based on internal counter ---
        if let Some(target_failures) = self.transient_failure_config {
            if self.transient_failures_attempted < target_failures {
                warn!(
                    "!!! SIMULATING TRANSIENT FAILURE (Attempt {}/{}) for {} !!!",
                    self.transient_failures_attempted + 1,
                    target_failures,
                    target_func.id
                );
                self.transient_failures_attempted += 1;
                // Record the maximum attempt number reached
                self.transient_failures_recorded = self
                    .transient_failures_recorded
                    .max(self.transient_failures_attempted);

                return Ok(HandlerAction::Continue {
                    state: CreateStart,
                    suggested_delay: Some(Duration::from_millis(POLL_DELAY_MS)),
                });
            }
        }

        // --- Simulate config-based failure (memory limit) ---
        if target_func.memory_mb > 4096 {
            return Err(AlienError::new(ErrorData::ResourceConfigInvalid {
                message: format!(
                    "Simulated failure: Memory {}MB exceeds 4096MB limit",
                    target_func.memory_mb
                ),
                resource_id: Some(target_func.id.clone()),
            }));
        }

        info!(
            "   Attempting CreateWorker with Memory: {}",
            target_func.memory_mb
        );

        // Create the worker identifier
        self.identifier = Some(format!("test:worker:{}", target_func.id));
        self.transient_failures_attempted = 0; // Reset for next state

        Ok(HandlerAction::Continue {
            state: CreateWorker,
            suggested_delay: None,
        })
    }

    #[handler(
        state = CreateWorker,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn create_function(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let target_func = ctx.desired_resource_config::<Worker>()?;
        let identifier = self.identifier.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceControllerConfigError {
                resource_id: target_func.id.clone(),
                message: "Identifier missing in CreateWorker state".to_string(),
            })
        })?;

        // Fails after CreateStart recorded the identifier, at a checkpoint the Update flow
        // does not start from: a partly created resource that only a delete can clean up.
        if target_func
            .environment
            .get("SIMULATE_CREATE_WORKER_FAILURE")
            .is_some_and(|v| v == "true")
        {
            return Err(AlienError::new(ErrorData::ResourceConfigInvalid {
                message: format!("Simulated CreateWorker failure for `{}`", identifier),
                resource_id: Some(target_func.id.clone()),
            }));
        }

        if setup_grant_withheld(&target_func.id, TestSetupGrant::Create) {
            return Err(AlienError::new(ErrorData::SetupRerunRequired {
                resource_id: target_func.id.clone(),
                message: format!(
                    "the workload role of `{identifier}` does not trust the nodes that run it; \
                     rerun setup to rewrite its trust"
                ),
            }));
        }

        record_deployed_config(identifier, target_func);
        info!(
            "→ [test-create] Start polling (0/{}) for worker readiness `{}`",
            CREATE_POLL_COUNT, identifier
        );

        self.create_poll_count = 0;

        Ok(HandlerAction::Continue {
            state: CreateWorkerPolling,
            suggested_delay: Some(Duration::from_millis(POLL_DELAY_MS)),
        })
    }

    #[handler(
        state = CreateWorkerPolling,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
        progress = "Waiting for the worker to become available.",
    )]
    async fn create_function_polling(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let target_func = ctx.desired_resource_config::<Worker>()?;
        let identifier = self.identifier.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceControllerConfigError {
                resource_id: target_func.id.clone(),
                message: "Identifier missing in CreateWorkerPolling state".to_string(),
            })
        })?;

        // Support Stay-based exhaustion simulation for testing Bug 1/2 fixes.
        // When set, the handler always returns Stay and never advances, so the
        // macro's exhaustion path is exercised rather than the manual poll counter.
        // SIMULATE_STAY_DELAY_MS sets the delay each Stay asks for, so a driver's
        // scheduling can be checked against a real poll budget (attempts x delay).
        if let Some(max_times_str) = target_func.environment.get("SIMULATE_STAY_EXHAUSTION") {
            let max_times: u32 = max_times_str.parse().unwrap_or(3);
            let delay_ms = target_func
                .environment
                .get("SIMULATE_STAY_DELAY_MS")
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(POLL_DELAY_MS);
            info!(
                "→ [test-create] SIMULATE_STAY_EXHAUSTION active (max_times={}, delay_ms={}) for `{}`",
                max_times, delay_ms, identifier
            );
            return Ok(HandlerAction::Stay {
                max_times: Some(max_times),
                suggested_delay: Some(Duration::from_millis(delay_ms)),
            });
        }

        self.create_poll_count += 1;

        if self.create_poll_count <= CREATE_POLL_COUNT {
            info!(
                "→ [test-create] Polling ({}/{}) for worker readiness `{}`",
                self.create_poll_count, CREATE_POLL_COUNT, identifier
            );

            Ok(HandlerAction::Continue {
                state: CreateWorkerPolling,
                suggested_delay: Some(Duration::from_millis(POLL_DELAY_MS)),
            })
        } else {
            info!(
                "→ [test-create] Polling complete ({}/{}), worker `{}` is active (simulated), proceeding to CreateUrl",
                self.create_poll_count, CREATE_POLL_COUNT, identifier
            );

            Ok(HandlerAction::Continue {
                state: CreateUrl,
                suggested_delay: None,
            })
        }
    }

    #[handler(
        state = CreateUrl,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn create_url(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<HandlerAction> {
        let target_func = ctx.desired_resource_config::<Worker>()?;
        let identifier = self.identifier.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceControllerConfigError {
                resource_id: target_func.id.clone(),
                message: "Identifier missing in CreateUrl state".to_string(),
            })
        })?;

        info!("→ [test-create] CreateWorkerUrl `{}`", identifier);

        self.url = Some(format!("https://{}.test", target_func.id));

        let url = self.url.as_ref().unwrap();
        info!("✓ [test-create] `{}` created at {}", identifier, url);

        Ok(HandlerAction::Continue {
            state: Ready,
            suggested_delay: None,
        })
    }

    // ─────────────── READY STATE ────────────────────────────────
    #[handler(
        state = Ready,
        on_failure = RefreshFailed,
        status = ResourceStatus::Running,
    )]
    async fn ready(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<HandlerAction> {
        // Emulate a controller whose Ready handler observes external reality
        // and refreshes its outputs (like machine inventory counts).
        if let Ok(target_func) = ctx.desired_resource_config::<Worker>() {
            if target_func
                .environment
                .get("SIMULATE_OBSERVED_URL_REFRESH")
                .is_some_and(|v| v == "true")
            {
                self.ready_observations += 1;
                self.url = Some(format!("https://observed-{}.test", self.ready_observations));

                // Optionally fail one observation with an error, so tests can prove the reason
                // is kept while the resource is in RefreshFailed and gone once it recovers.
                if !self.refresh_failure_simulated
                    && target_func
                        .environment
                        .get("SIMULATE_OBSERVED_REFRESH_ERROR_ONCE")
                        .is_some_and(|v| v == "true")
                {
                    self.refresh_failure_simulated = true;
                    return Err(AlienError::new(ErrorData::ResourceConfigInvalid {
                        message: "Simulated observation failure".to_string(),
                        resource_id: Some(target_func.id.clone()),
                    }));
                }

                // Optionally simulate one failed observation: dip into
                // RefreshFailed once, so tests can prove observation recovers.
                if !self.refresh_failure_simulated
                    && target_func
                        .environment
                        .get("SIMULATE_OBSERVED_REFRESH_FAIL_ONCE")
                        .is_some_and(|v| v == "true")
                {
                    self.refresh_failure_simulated = true;
                    return Ok(HandlerAction::Continue {
                        state: RefreshFailed,
                        suggested_delay: None,
                    });
                }
            }
        }

        // A permanent observation failure: the health check can never pass.
        if let Ok(target_func) = ctx.desired_resource_config::<Worker>() {
            if target_func
                .environment
                .get("SIMULATE_PERMANENT_OBSERVATION_FAILURE")
                .is_some_and(|v| v == "true")
            {
                return Err(AlienError::new(ErrorData::ResourceConfigInvalid {
                    message: "Simulated permanent observation failure".to_string(),
                    resource_id: Some(target_func.id.clone()),
                }));
            }
        }

        // Real Ready handlers return an explicit heartbeat delay (30 s for the Kubernetes
        // ones); a fixture can ask for one so loop pacing tests see a realistic cadence.
        let heartbeat = ctx
            .desired_resource_config::<Worker>()
            .ok()
            .and_then(|worker| worker.environment.get("SIMULATE_READY_DELAY_SECS").cloned())
            .and_then(|seconds| seconds.parse::<u64>().ok())
            .map(Duration::from_secs);

        // The system will automatically know if config changed and transition to update
        Ok(HandlerAction::Continue {
            state: Ready,
            suggested_delay: heartbeat,
        })
    }

    /// Failed-observation state: refreshes the observation and recovers to
    /// Ready, mirroring how real controllers must treat RefreshFailed as a
    /// retrying state rather than a terminal parking spot.
    #[handler(
        state = RefreshFailed,
        on_failure = RefreshFailed,
        status = ResourceStatus::RefreshFailed,
    )]
    async fn refresh_failed(
        &mut self,
        _ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        // A permanent failure stays failed, as a controller whose RefreshFailed is terminal does.
        if let Ok(target_func) = _ctx.desired_resource_config::<Worker>() {
            if target_func
                .environment
                .get("SIMULATE_PERMANENT_OBSERVATION_FAILURE")
                .is_some_and(|v| v == "true")
            {
                return Ok(HandlerAction::Continue {
                    state: RefreshFailed,
                    suggested_delay: None,
                });
            }
        }
        self.ready_observations += 1;
        self.url = Some(format!("https://observed-{}.test", self.ready_observations));
        Ok(HandlerAction::Continue {
            state: Ready,
            suggested_delay: None,
        })
    }

    // ─────────────── UPDATE FLOW ──────────────────────────────
    #[flow_entry(Update, from = [Ready, CreateWorkerPolling])]
    #[handler(
        state = UpdateStart,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_start(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<HandlerAction> {
        let target_func = ctx.desired_resource_config::<Worker>()?;
        let identifier = self.identifier.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceControllerConfigError {
                resource_id: target_func.id.clone(),
                message: "Identifier missing in UpdateStart state".to_string(),
            })
        })?;

        record_deployed_config(identifier, target_func);
        info!(
            "→ [test-update] Start UpdateCode polling (0/{}) `{}`",
            UPDATE_POLL_COUNT, identifier
        );

        self.update_code_poll_count = 0;

        Ok(HandlerAction::Continue {
            state: UpdateCodePolling,
            suggested_delay: Some(Duration::from_millis(POLL_DELAY_MS)),
        })
    }

    #[handler(
        state = UpdateCodePolling,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_code_polling(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let target_func = ctx.desired_resource_config::<Worker>()?;
        // An update that never succeeds, as a rollout whose new version is never healthy.
        if target_func
            .environment
            .get("SIMULATE_UPDATE_FAILURE")
            .is_some_and(|value| value == "true")
        {
            return Err(AlienError::new(ErrorData::ExecutionStepFailed {
                message: "Simulated update failure".to_string(),
                resource_id: Some(target_func.id.clone()),
            }));
        }
        if target_func
            .environment
            .get("SIMULATE_UPDATE_PENDING")
            .is_some_and(|value| value == "true")
        {
            return Ok(HandlerAction::Stay {
                max_times: Some(1000),
                suggested_delay: Some(Duration::from_millis(POLL_DELAY_MS)),
            });
        }
        // A rollout that waits on something outside Alien, in a state that opted in to
        // being interrupted by a newer config.
        if target_func
            .environment
            .get("SIMULATE_UPDATE_EXTERNAL_WAIT")
            .is_some_and(|value| value == "true")
        {
            return Ok(HandlerAction::Continue {
                state: UpdateExternalWait,
                suggested_delay: Some(Duration::from_millis(POLL_DELAY_MS)),
            });
        }
        let identifier = self.identifier.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceControllerConfigError {
                resource_id: target_func.id.clone(),
                message: "Identifier missing in UpdateCodePolling state".to_string(),
            })
        })?;

        self.update_code_poll_count += 1;

        if self.update_code_poll_count <= UPDATE_POLL_COUNT {
            info!(
                "→ [test-update] Polling UpdateCode ({}/{}) `{}`",
                self.update_code_poll_count, UPDATE_POLL_COUNT, identifier
            );

            Ok(HandlerAction::Continue {
                state: UpdateCodePolling,
                suggested_delay: Some(Duration::from_millis(POLL_DELAY_MS)),
            })
        } else {
            info!(
                "→ [test-update] UpdateCode polling complete ({}/{}), proceeding to UpdateConfig polling (0/{}) `{}`",
                self.update_code_poll_count, UPDATE_POLL_COUNT, UPDATE_POLL_COUNT, identifier
            );

            self.update_config_poll_count = 0;

            Ok(HandlerAction::Continue {
                state: UpdateConfigPolling,
                suggested_delay: Some(Duration::from_millis(POLL_DELAY_MS)),
            })
        }
    }

    #[handler(
        state = UpdateExternalWait,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
        interruptible = true,
    )]
    async fn update_external_wait(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let target_func = ctx.desired_resource_config::<Worker>()?;
        // Waits until the waited-on thing is done, which here is the flag going away.
        if target_func
            .environment
            .get("SIMULATE_UPDATE_EXTERNAL_WAIT")
            .is_some_and(|value| value == "true")
        {
            return Ok(HandlerAction::Stay {
                max_times: Some(1000),
                suggested_delay: Some(Duration::from_millis(POLL_DELAY_MS)),
            });
        }
        self.update_config_poll_count = 0;
        Ok(HandlerAction::Continue {
            state: UpdateConfigPolling,
            suggested_delay: Some(Duration::from_millis(POLL_DELAY_MS)),
        })
    }

    #[handler(
        state = UpdateConfigPolling,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_config_polling(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let target_func = ctx.desired_resource_config::<Worker>()?;
        let identifier = self.identifier.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceControllerConfigError {
                resource_id: target_func.id.clone(),
                message: "Identifier missing in UpdateConfigPolling state".to_string(),
            })
        })?;

        if setup_grant_withheld(&target_func.id, TestSetupGrant::Update) {
            return Err(AlienError::new(ErrorData::ManagementPermissionMissing {
                resource_id: target_func.id.clone(),
                operation: format!("finish updating `{identifier}`"),
                action: "test:DescribeWorkerModifications".to_string(),
            }));
        }

        self.update_config_poll_count += 1;

        if self.update_config_poll_count <= UPDATE_POLL_COUNT {
            info!(
                "→ [test-update] Polling UpdateConfig ({}/{}) `{}`",
                self.update_config_poll_count, UPDATE_POLL_COUNT, identifier
            );

            Ok(HandlerAction::Continue {
                state: UpdateConfigPolling,
                suggested_delay: Some(Duration::from_millis(POLL_DELAY_MS)),
            })
        } else {
            info!(
                "→ [test-update] UpdateConfig polling complete ({}/{}), update finished for `{}`",
                self.update_config_poll_count, UPDATE_POLL_COUNT, identifier
            );

            Ok(HandlerAction::Continue {
                state: Ready,
                suggested_delay: None,
            })
        }
    }

    // ─────────────── DELETE FLOW ──────────────────────────────
    // The first delete step deletes nothing, like real controllers whose first step only looks
    // things up; the worker is deleted in DeleteWorker.
    #[flow_entry(Delete)]
    #[handler(
        state = DeleteStart,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn delete_start(
        &mut self,
        _ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        Ok(HandlerAction::Continue {
            state: DeleteWorker,
            suggested_delay: None,
        })
    }

    #[handler(
        state = DeleteWorker,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn delete_worker(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        // If no identifier exists, the resource was never created, go directly to deleted
        let Some(identifier) = self.identifier.clone() else {
            info!("Resource failed before creation, marking as Deleted.");
            return Ok(HandlerAction::Continue {
                state: Deleted,
                suggested_delay: None,
            });
        };
        let target_func = ctx.desired_resource_config::<Worker>()?;

        if let Some(target_failures) = target_func
            .environment
            .get("SIMULATE_DELETE_FAILURE_COUNT")
            .and_then(|count| count.parse::<u32>().ok())
        {
            if self.delete_failures_count < target_failures {
                self.delete_failures_count += 1;
                return Err(AlienError::new(ErrorData::ExecutionStepFailed {
                    message: format!(
                        "Simulated delete failure {}/{}",
                        self.delete_failures_count, target_failures
                    ),
                    resource_id: Some(target_func.id.clone()),
                }));
            }
        }

        if delete_denied(&identifier) {
            return Err(AlienError::new(
                alien_client_core::ErrorData::RemoteAccessDenied {
                    resource_type: "Worker".to_string(),
                    resource_name: identifier.clone(),
                    message: "permission denied".to_string(),
                },
            ))
            .context(ErrorData::CloudPlatformError {
                message: format!("Simulated denied delete of worker `{identifier}`"),
                resource_id: Some(target_func.id.clone()),
            });
        }

        // The worker is the first of two delete steps. Deleting it again answers not-found,
        // which the executor treats as "the whole resource is gone".
        if self.worker_delete_issued
            && target_func
                .environment
                .get("SIMULATE_DELETED_WORKER_NOT_FOUND")
                .is_some_and(|v| v == "true")
        {
            return Err(AlienError::new(
                alien_client_core::ErrorData::RemoteResourceNotFound {
                    resource_type: "Worker".to_string(),
                    resource_name: identifier.clone(),
                },
            ))
            .context(ErrorData::CloudPlatformError {
                message: "Simulated delete of an already deleted worker".to_string(),
                resource_id: Some(target_func.id.clone()),
            });
        }

        ISSUED_DELETES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((identifier.clone(), target_func.clone()));
        self.worker_delete_issued = true;

        // Denied after this step already deleted the worker, like a handler that deletes one
        // child and is then denied on the next.
        if target_func
            .environment
            .get("SIMULATE_DELETE_DENIED_AFTER_DELETE")
            .is_some_and(|v| v == "true")
        {
            return Err(AlienError::new(
                alien_client_core::ErrorData::RemoteAccessDenied {
                    resource_type: "WorkerUrl".to_string(),
                    resource_name: identifier.clone(),
                    message: "permission denied".to_string(),
                },
            ))
            .context(ErrorData::CloudPlatformError {
                message: format!("Simulated denied delete after deleting worker `{identifier}`"),
                resource_id: Some(target_func.id.clone()),
            });
        }
        info!(
            "→ [test-delete] Start Delete polling (0/{}) `{}`",
            DELETE_POLL_COUNT, identifier
        );

        self.delete_poll_count = 0;

        Ok(HandlerAction::Continue {
            state: DeleteWorkerPolling,
            suggested_delay: Some(Duration::from_millis(POLL_DELAY_MS)),
        })
    }

    #[handler(
        state = DeleteWorkerPolling,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn delete_worker_polling(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let target_func = ctx.desired_resource_config::<Worker>()?;
        let identifier = self.identifier.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceControllerConfigError {
                resource_id: target_func.id.clone(),
                message: "Identifier missing in DeleteWorkerPolling state".to_string(),
            })
        })?;

        if target_func
            .environment
            .get("SIMULATE_DELETE_NOT_FOUND")
            .is_some_and(|v| v == "true")
        {
            return Err(AlienError::new(
                alien_client_core::ErrorData::RemoteResourceNotFound {
                    resource_type: "Worker".to_string(),
                    resource_name: target_func.id.clone(),
                },
            ))
            .context(ErrorData::CloudPlatformError {
                message: "Simulated delete not found".to_string(),
                resource_id: Some(target_func.id.clone()),
            });
        }

        if target_func
            .environment
            .get("SIMULATE_DELETE_ACCESS_DENIED")
            .is_some_and(|v| v == "true")
        {
            return Err(AlienError::new(
                alien_client_core::ErrorData::RemoteAccessDenied {
                    resource_type: "Worker".to_string(),
                    resource_name: target_func.id.clone(),
                    message: "permission denied".to_string(),
                },
            ))
            .context(ErrorData::CloudPlatformError {
                message: "Simulated delete access denied".to_string(),
                resource_id: Some(target_func.id.clone()),
            });
        }

        // The second delete step failing, after the worker itself was deleted.
        if let Some(target_failures) = target_func
            .environment
            .get("SIMULATE_DELETE_POLL_FAILURE_COUNT")
            .and_then(|count| count.parse::<u32>().ok())
        {
            if self.delete_poll_failures_count < target_failures {
                self.delete_poll_failures_count += 1;
                return Err(AlienError::new(ErrorData::ExecutionStepFailed {
                    message: format!(
                        "Simulated delete poll failure {}/{}",
                        self.delete_poll_failures_count, target_failures
                    ),
                    resource_id: Some(target_func.id.clone()),
                }));
            }
        }

        self.delete_poll_count += 1;

        if self.delete_poll_count <= DELETE_POLL_COUNT {
            info!(
                "→ [test-delete] Polling Delete ({}/{}) `{}`",
                self.delete_poll_count, DELETE_POLL_COUNT, identifier
            );

            Ok(HandlerAction::Continue {
                state: DeleteWorkerPolling,
                suggested_delay: Some(Duration::from_millis(POLL_DELAY_MS)),
            })
        } else {
            info!(
                "→ [test-delete] Delete polling complete ({}/{}), `{}` deleted",
                self.delete_poll_count, DELETE_POLL_COUNT, identifier
            );

            Ok(HandlerAction::Continue {
                state: Deleted,
                suggested_delay: None,
            })
        }
    }

    // ─────────────── TERMINALS ────────────────────────────────
    terminal_state!(
        state = CreateFailed,
        status = ResourceStatus::ProvisionFailed
    );

    terminal_state!(state = UpdateFailed, status = ResourceStatus::UpdateFailed);

    terminal_state!(state = DeleteFailed, status = ResourceStatus::DeleteFailed);

    terminal_state!(state = Deleted, status = ResourceStatus::Deleted);

    // The #[controller] macro only wires outputs through the trait when
    // `build_outputs` is defined INSIDE this impl block; a same-named method
    // in a separate impl block is never called. (The macro's generated
    // get_outputs already returns None for Deleted.)
    fn build_outputs(&self) -> Option<ResourceOutputs> {
        // Outputs are generally available once identifier exists
        if let Some(identifier) = &self.identifier {
            let url = self.url.as_ref().filter(|u| !u.is_empty());
            Some(ResourceOutputs::new(WorkerOutputs {
                worker_name: identifier.clone(),
                identifier: Some(identifier.clone()),
                public_endpoints: url
                    .map(|url| {
                        std::collections::HashMap::from([(
                            "default".to_string(),
                            alien_core::PublicEndpointOutput {
                                url: url.clone(),
                                host: alien_core::public_url_host(url).unwrap_or_default(),
                                protocol: alien_core::ExposeProtocol::Http,
                                port: alien_core::public_url_port(url).unwrap_or(443),
                                wildcard_host: None,
                                load_balancer_endpoint: None,
                            },
                        )])
                    })
                    .unwrap_or_default(),
                commands_push_target: None,
            }))
        } else {
            None
        }
    }
}

/// Helper worker for skip_serializing_if
fn is_zero(n: &u32) -> bool {
    *n == 0
}
