//! Deployment loop — background task that drives deployment state machines.
//!
//! The loop:
//! 1. Polls for deployments needing work (via `DeploymentStore::acquire`)
//! 2. Resolves credentials for each deployment (via `CredentialResolver`)
//! 3. Calls `alien_deployment::step()` repeatedly until stable or delayed
//! 4. Reconciles the result (via `DeploymentStore::reconcile`)
//! 5. Releases the lock (via `DeploymentStore::release`)

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{stream, FutureExt, StreamExt};
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use alien_bindings::BindingsProviderApi;
use alien_core::{
    environment_conflict, targets_cover, CredentialRetry, DeploymentConfig, DeploymentModel,
    DeploymentState, DeploymentStatus, EnvironmentVariable, EnvironmentVariableType,
    EnvironmentVariablesSnapshot, ManagementConfig, Platform, ReceiverCommandCredential,
    ReleaseInfo, Stack, ENV_ALIEN_DEPLOYMENT_ID, ENV_ALIEN_DEPLOYMENT_NAME,
};
use alien_deployment::loop_contract::LoopOperation;
use alien_deployment::runner::{failed_status_for_deployment_error, RunnerPolicy, RunnerResult};
use alien_error::{AlienError, Context, GenericError};
use alien_infra::DefaultPlatformServiceProvider;
use alien_local::{LocalBindingsProvider, LocalContainerManager};
use alien_preflights::mutations::remote_stack_management::{
    management_identity_installed, stack_renders_management_identity,
};

use crate::auth::Subject;
use crate::config::ManagerConfig;
use crate::error::ErrorData;
use crate::traits::deployment_store::{DeploymentFilter, DeploymentRecord, ReconcileData};
use crate::traits::{
    CredentialResolver, DeploymentStore, ReleaseStore, ServerBindings, SigningStore,
};
use crate::transports::ManagerTransport;

/// Maximum number of step() calls per deployment per tick.
const MAX_STEPS_PER_TICK: usize = 100;
const MAX_STEPS_PER_HEARTBEAT: usize = 1;
/// Maximum number of deployments to process concurrently per tick.
///
/// This is also the acquire batch size. A deployment's lease is only renewed
/// once it is actually being processed, so acquiring more than can be processed
/// at once would leave the surplus holding leases that nothing is extending.
pub(crate) const MAX_CONCURRENT_DEPLOYMENTS: usize = 4;
/// Maximum acquire/process batches before yielding back to the interval sleep.
const MAX_ACQUIRE_BATCHES_PER_TICK: usize = 16;
/// How long the loop leaves alone a deployment whose phase its credentials
/// cannot provision, unless the deployment's status changes first. Only a
/// setup-capable driver (the CLI) can move such a deployment, and it acquires
/// it directly, so re-acquiring it every tick only rewrites its row.
const UNPROVISIONABLE_RECHECK_INTERVAL: chrono::Duration = chrono::Duration::minutes(5);
/// Bound credential outages, including GCP's initial IAM propagation window.
/// The first failure records a timestamp in deployment state; acquisition and
/// later failures never move it, even if a store synthesizes record timestamps.
const CREDENTIAL_ERROR_GRACE_PERIOD: Duration = Duration::from_secs(10 * 60);
const CREDENTIAL_RETRY_INTERVAL: chrono::Duration = chrono::Duration::seconds(5);
/// How long the loop leaves alone a deployment whose phase failed before it
/// could start (no credentials, no management identity) and whose failure is
/// saved, unless the deployment changes first.
const PHASE_FAILURE_RECHECK_INTERVAL: chrono::Duration = chrono::Duration::minutes(5);

/// Build a `HorizonMachineImage` from `ALIEN_BYO_HORIZON_AMI_AMD64`/`_ARM64`
/// + `AWS_REGION` env vars. Returns `None` when no AMI env vars are set so
/// the production resolver stays in charge.
fn synthesize_byo_horizon_machine_image() -> Option<alien_core::HorizonMachineImage> {
    use alien_core::{
        HorizonAwsMachineImages, HorizonMachineArchitecture, HorizonMachineBaseImage,
        HorizonMachineImage,
    };

    let amd64 = std::env::var("ALIEN_BYO_HORIZON_AMI_AMD64").ok();
    let arm64 = std::env::var("ALIEN_BYO_HORIZON_AMI_ARM64").ok();
    if amd64.as_deref().unwrap_or("").is_empty() && arm64.as_deref().unwrap_or("").is_empty() {
        return None;
    }

    let region = std::env::var("AWS_REGION")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "us-east-1".to_string());

    let mut amis: HashMap<HorizonMachineArchitecture, HashMap<String, String>> = HashMap::new();
    if let Some(ami) = amd64.filter(|s| !s.is_empty()) {
        let mut by_region = HashMap::new();
        by_region.insert(region.clone(), ami);
        amis.insert(HorizonMachineArchitecture::Amd64, by_region);
    }
    if let Some(ami) = arm64.filter(|s| !s.is_empty()) {
        let mut by_region = HashMap::new();
        by_region.insert(region.clone(), ami);
        amis.insert(HorizonMachineArchitecture::Arm64, by_region);
    }

    Some(HorizonMachineImage {
        runtime_isolation_generation: 0,
        channel: "byo".to_string(),
        machine_image_version: "byo-local".to_string(),
        horizond_version: "byo".to_string(),
        git_sha: "byo".to_string(),
        created_at: "1970-01-01T00:00:00Z".to_string(),
        base_image: HorizonMachineBaseImage {
            name: "byo".to_string(),
            version: "byo".to_string(),
        },
        horizond_artifacts: HashMap::new(),
        aws: Some(HorizonAwsMachineImages { amis }),
        gcp: None,
        azure: None,
    })
}

#[derive(Debug, Clone, Copy)]
struct ProcessOptions {
    max_steps: usize,
    require_heartbeats_enabled: bool,
}

impl ProcessOptions {
    fn deployment_tick() -> Self {
        Self {
            max_steps: MAX_STEPS_PER_TICK,
            require_heartbeats_enabled: false,
        }
    }

    fn heartbeat_tick() -> Self {
        Self {
            max_steps: MAX_STEPS_PER_HEARTBEAT,
            require_heartbeats_enabled: true,
        }
    }
}
fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str()
    } else {
        "<non-string panic payload>"
    }
}

fn active_work_statuses() -> Vec<String> {
    vec![
        "pending",
        "initial-setup",
        "provisioning",
        "waiting-for-machines",
        "waiting-for-secrets",
        "update-pending",
        "updating",
        "delete-pending",
        "deleting",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn retryable_failed_statuses() -> Vec<String> {
    vec![
        "preflights-failed",
        "initial-setup-failed",
        "provisioning-failed",
        "refresh-failed",
        "update-failed",
        "delete-failed",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn manager_candidate_statuses() -> Vec<String> {
    let mut statuses = active_work_statuses();
    statuses.extend(retryable_failed_statuses());
    statuses
}

fn get_or_create_local_bindings_provider(
    cache: &Mutex<HashMap<String, Arc<LocalBindingsProvider>>>,
    state_dir: &Path,
    deployment_id: &str,
) -> Result<Arc<LocalBindingsProvider>, AlienError> {
    if let Some(existing) = cache
        .lock()
        .expect("local_bindings_cache poisoned")
        .get(deployment_id)
        .cloned()
    {
        return Ok(existing);
    }

    let local_state_dir = state_dir.join(deployment_id);
    let provider = LocalBindingsProvider::new(&local_state_dir).context(GenericError {
        message: format!(
            "Failed to create LocalBindingsProvider for {}",
            deployment_id
        ),
    })?;

    let mut cache = cache.lock().expect("local_bindings_cache poisoned");
    Ok(cache
        .entry(deployment_id.to_string())
        .or_insert_with(|| provider)
        .clone())
}

pub struct DeploymentLoop {
    runtime_credentials: Option<Arc<crate::auth::runtime_capability::RuntimeCredentials>>,
    config: Arc<ManagerConfig>,
    deployment_store: Arc<dyn DeploymentStore>,
    release_store: Arc<dyn ReleaseStore>,
    credential_resolver: Arc<dyn CredentialResolver>,
    server_bindings: Arc<ServerBindings>,
    /// Signer lists and signed configs, which a protected deployment's enforcers verify its
    /// release with. `None` on a manager that stores no signing data.
    signing: Option<Arc<dyn SigningStore>>,
    /// Signal dev mode watchers when deployment state changes.
    dev_status_tx: Option<watch::Sender<()>>,
    /// Keep local providers alive across ticks so runtime managers retain in-memory state.
    local_bindings_cache: Mutex<HashMap<String, Arc<LocalBindingsProvider>>>,
    /// The settled release's stack, per deployment. An update re-reads it on
    /// every tick until it finishes, and a release never changes once created,
    /// so hold the last one instead of refetching and re-deserializing it.
    /// One entry per deployment, replaced when it moves to another release.
    settled_stack_cache: Mutex<HashMap<String, (String, Option<Stack>)>>,
    /// The release whose images were all in the registry, per provisioning deployment, so an
    /// install does not look them up again on every tick.
    releases_in_registry: Mutex<HashMap<String, String>>,
    http_client: reqwest::Client,
    /// Acquisition backoff shared by deployment and heartbeat ticks. The retry
    /// deadline itself comes from persisted retry state, never from this cache.
    deferred: Mutex<HashMap<String, DeferredDeployment>>,
    /// Deployments whose last machine-list refresh failed, so a failure that repeats every
    /// minute is logged once and its recovery once.
    membership_failing: Mutex<std::collections::HashSet<String>>,
    /// The bundles of the extensions deployments' releases list. `None` for a manager that
    /// stores none, which can't run a stack with extensions.
    extension_bundles: Option<Arc<crate::extension_bundles::ExtensionBundles>>,
    /// Holds the values of deployments whose config carries `valueSlots`.
    values: Option<Arc<crate::values::ValueStore>>,
    /// Where the commands key of command receivers built before capability
    /// files is issued. Without it, such a receiver fails to deploy with a
    /// named cause instead of starting without a credential.
    commands_keys: Option<(
        Arc<dyn crate::traits::TokenStore>,
        Arc<crate::dev::LogBuffer>,
    )>,
    /// Release channels, when the manager has them; see `ReleaseTargeting`.
    release_channels: Option<Arc<dyn crate::traits::ReleaseChannelStore>>,
}

/// A phase that can't start, to be saved as the deployment's failure.
struct PhaseFailure<'a> {
    deployment: &'a DeploymentRecord,
    status: DeploymentStatus,
    deployment_stack: Option<&'a Stack>,
    target_release_id: Option<&'a str>,
    current_release: Option<ReleaseInfo>,
    had_credential_retry: bool,
    error: AlienError,
    session: &'a str,
    execution_claim: Option<crate::traits::deployment_store::ExecutionClaim>,
}

/// The backoff and retry flag left by this processing attempt.
struct AcquisitionBackoff {
    status: DeploymentStatus,
    delay: chrono::Duration,
    retry_requested: bool,
}

/// A deployment waiting for credentials or another driver.
#[derive(Debug, Clone)]
struct DeferredDeployment {
    /// The status it was skipped in.
    status: DeploymentStatus,
    updated_at: Option<chrono::DateTime<chrono::Utc>>,
    retry_requested: bool,
    /// When the loop may acquire it again if the record has not changed.
    recheck_after: chrono::DateTime<chrono::Utc>,
}

impl DeploymentLoop {
    /// The settled release's stack for a deployment, fetched once and then
    /// held. Releases are immutable, so the only reason to refetch is the
    /// deployment moving to a different one.
    async fn settled_stack(
        &self,
        subject: &crate::auth::Subject,
        deployment_id: &str,
        release_id: &str,
        platform: Platform,
    ) -> Result<Option<Stack>, AlienError> {
        if let Some((cached_release_id, stack)) = self
            .settled_stack_cache
            .lock()
            .expect("settled_stack_cache poisoned")
            .get(deployment_id)
        {
            if cached_release_id == release_id {
                return Ok(stack.clone());
            }
        }

        let stack = self
            .release_store
            .get_release(subject, release_id)
            .await?
            .and_then(|release| release.stacks.get(&platform).cloned());
        self.settled_stack_cache
            .lock()
            .expect("settled_stack_cache poisoned")
            .insert(
                deployment_id.to_string(),
                (release_id.to_string(), stack.clone()),
            );
        Ok(stack)
    }

    /// Refuses to start rolling out a release whose images this manager's registry does not hold.
    /// Only AWS releases are pushed to every manager of a project.
    async fn check_release_images(
        &self,
        deployment: &DeploymentRecord,
        status: DeploymentStatus,
        release_id: Option<&str>,
        stack: Option<&Stack>,
    ) -> crate::error::Result<()> {
        let provisioning = status == DeploymentStatus::Provisioning;
        let found = || {
            self.releases_in_registry
                .lock()
                .expect("releases_in_registry poisoned")
        };
        // Remembered while the deployment provisions; dropped at its next check or its deletion.
        if !provisioning {
            found().remove(&deployment.id);
        }
        let (Platform::Aws, Some(release_id), Some(stack)) =
            (deployment.platform, release_id, stack)
        else {
            return Ok(());
        };
        // An install that setup registered starts at `Provisioning`, and may still be applying a
        // release that is no longer the target. The target then starts with an update of its own.
        // When a tick that began with the older release gets that far, the newer one is not
        // checked: it fails where it pulls the image, and a retry is checked.
        let applies_target = deployment
            .runtime_metadata
            .as_ref()
            .and_then(|metadata| metadata.pending_prepared_release_id.as_deref())
            .is_none_or(|applied| applied == release_id);
        let starts = match status {
            DeploymentStatus::Pending | DeploymentStatus::UpdatePending => true,
            DeploymentStatus::PreflightsFailed | DeploymentStatus::UpdateFailed => {
                deployment.retry_requested
            }
            DeploymentStatus::ProvisioningFailed => deployment.retry_requested && applies_target,
            _ => provisioning && applies_target,
        };
        let already_found = provisioning
            && found()
                .get(&deployment.id)
                .is_some_and(|id| id == release_id);
        if !starts || already_found {
            return Ok(());
        }
        let base_url = self.config.base_url();
        let host = alien_core::image_rewrite::strip_url_scheme(&base_url)
            .split('/')
            .next()
            .unwrap_or_default();
        let all_answered = crate::release_images::ensure_in_registry(
            &self.server_bindings.registry_routing_table,
            &self.http_client,
            host,
            deployment,
            release_id,
            stack,
        )
        .await?;
        if provisioning && all_answered {
            found().insert(deployment.id.clone(), release_id.to_string());
        }
        Ok(())
    }

    pub fn new(
        config: Arc<ManagerConfig>,
        deployment_store: Arc<dyn DeploymentStore>,
        release_store: Arc<dyn ReleaseStore>,
        credential_resolver: Arc<dyn CredentialResolver>,
        server_bindings: Arc<ServerBindings>,
        dev_status_tx: Option<watch::Sender<()>>,
    ) -> Self {
        Self {
            runtime_credentials: None,
            config,
            deployment_store,
            release_store,
            credential_resolver,
            server_bindings,
            signing: None,
            dev_status_tx,
            local_bindings_cache: Mutex::new(HashMap::new()),
            settled_stack_cache: Mutex::new(HashMap::new()),
            releases_in_registry: Mutex::new(HashMap::new()),
            http_client: reqwest::Client::new(),
            deferred: Mutex::new(HashMap::new()),
            membership_failing: Mutex::new(std::collections::HashSet::new()),
            extension_bundles: None,
            values: None,
            commands_keys: None,
            release_channels: None,
        }
    }

    /// Load the extensions of deployments' releases from `bundles`.
    pub fn with_extension_bundles(
        mut self,
        bundles: Option<Arc<crate::extension_bundles::ExtensionBundles>>,
    ) -> Self {
        self.extension_bundles = bundles;
        self
    }

    /// Use `signing` for the signer lists and signed configs of protected deployments.
    pub fn with_signing(mut self, signing: Option<Arc<dyn SigningStore>>) -> Self {
        self.signing = signing;
        self
    }

    /// Give a protected deployment's step what its enforcers verify: each release the step
    /// carries (the target being deployed, the current one being looked after or deleted) with
    /// its signed statement for this platform and the project's signer list chain, and the
    /// deployment's newest signed config. Controllers hand them over unchanged; the enforcers
    /// check them against the install's own trust. Unprotected deployments are left as they are.
    async fn add_signed_statements(
        &self,
        deployment: &DeploymentRecord,
        state: &mut DeploymentState,
        config: &mut DeploymentConfig,
    ) -> Result<(), AlienError> {
        if config.stack_settings.signing.is_none() {
            return Ok(());
        }
        let has_release = |release: &Option<ReleaseInfo>| {
            release
                .as_ref()
                .is_some_and(|release| release.release_id.is_some())
        };
        if !has_release(&state.target_release) && !has_release(&state.current_release) {
            return Ok(());
        }
        let signing = self.signing.as_ref().ok_or_else(|| {
            AlienError::new(GenericError {
                message: format!(
                    "Deployment {} is protected, but this manager stores no signer lists to verify its releases with",
                    deployment.id
                ),
            })
        })?;
        for release in [
            state.target_release.as_mut(),
            state.current_release.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            let Some(release_id) = release.release_id.clone() else {
                continue;
            };
            let stored = self
                .release_store
                .get_release(&Subject::system(), &release_id)
                .await?
                .ok_or_else(|| {
                    AlienError::new(GenericError {
                        message: format!("Release {release_id} not found"),
                    })
                })?;
            release.signed = stored.signed_stacks.get(&deployment.platform).cloned();
            release.signer_lists = signing
                .signer_lists(&stored.project_id)
                .await?
                .into_iter()
                .map(|record| record.statement)
                .collect();
        }
        config.signed_config = signing.latest_config_statement(&deployment.id).await?;
        Ok(())
    }

    pub(crate) fn with_commands_keys(
        mut self,
        token_store: Arc<dyn crate::traits::TokenStore>,
        log_buffer: Arc<crate::dev::LogBuffer>,
    ) -> Self {
        self.commands_keys = Some((token_store, log_buffer));
        self
    }

    pub(crate) fn with_runtime_credentials(
        mut self,
        credentials: Option<Arc<crate::auth::runtime_capability::RuntimeCredentials>>,
    ) -> Self {
        self.runtime_credentials = credentials;
        self
    }

    /// Send a deployment that finishes Running on a release other than the one
    /// its channel or pin selects on to that release.
    pub fn with_release_channels(
        mut self,
        channels: Option<Arc<dyn crate::traits::ReleaseChannelStore>>,
    ) -> Self {
        self.release_channels = channels;
        self
    }

    /// Load deployments' held values from `values` before they step.
    pub fn with_value_store(mut self, values: Option<Arc<crate::values::ValueStore>>) -> Self {
        self.values = values;
        self
    }

    /// Add acquisition exclusions without enumerating a possibly capped candidate list.
    /// Refresh cached revisions once per tick; later batches only add newly deferred IDs.
    pub(crate) async fn exclude_deferred(
        &self,
        caller: &Subject,
        filter: &mut DeploymentFilter,
        refresh: bool,
    ) -> Result<bool, AlienError> {
        let now = chrono::Utc::now();
        let cached = {
            let mut deferred = self.deferred.lock().expect("deferred poisoned");
            deferred.retain(|_, entry| entry.recheck_after > now);
            deferred.clone()
        };
        if refresh {
            let mut revisions = stream::iter(cached.into_iter().filter(|(_, entry)| {
                filter.statuses.as_ref().is_none_or(|statuses| {
                    statuses
                        .iter()
                        .any(|status| parse_status(status) == entry.status)
                })
            }))
            .map(|(id, entry)| async move {
                let record = self.deployment_store.get_deployment(caller, &id).await;
                (id, entry, record)
            })
            .buffer_unordered(MAX_CONCURRENT_DEPLOYMENTS);
            while let Some((id, entry, record)) = revisions.next().await {
                let unchanged = match record {
                    Ok(Some(record)) => {
                        entry.status == parse_status(&record.status)
                            && entry.updated_at == record.updated_at
                            && entry.retry_requested == record.retry_requested
                    }
                    Ok(None) => false,
                    Err(error) => {
                        warn!(deployment_id = %id, %error, "Could not refresh acquisition backoff; allowing a recheck");
                        false
                    }
                };
                if !unchanged {
                    let mut deferred = self.deferred.lock().expect("deferred poisoned");
                    if deferred
                        .get(&id)
                        .is_some_and(|current| current.recheck_after == entry.recheck_after)
                    {
                        deferred.remove(&id);
                    }
                }
            }
        }
        let deferred_ids: std::collections::HashSet<String> = self
            .deferred
            .lock()
            .expect("deferred poisoned")
            .iter()
            .filter(|(_, entry)| {
                filter.statuses.as_ref().is_none_or(|statuses| {
                    statuses
                        .iter()
                        .any(|status| parse_status(status) == entry.status)
                })
            })
            .map(|(id, _)| id.clone())
            .collect();
        if self.deployment_store.supports_acquire_exclusions() {
            filter.excluded_deployment_ids.extend(deferred_ids);
            filter.excluded_deployment_ids.sort();
            filter.excluded_deployment_ids.dedup();
        } else if !deferred_ids.is_empty() {
            // Preserve the candidate snapshot fallback for stores that cannot
            // exclude before acquisition. Snapshot at most once per tick; later
            // batches remove newly deferred IDs from the same inclusion list.
            if filter.deployment_ids.is_none() {
                filter.deployment_ids = Some(
                    self.deployment_store
                        .list_deployment_ids(caller, filter)
                        .await?,
                );
            }
            let ids = filter
                .deployment_ids
                .as_mut()
                .expect("candidate IDs set above");
            ids.retain(|id| !deferred_ids.contains(id));
            return Ok(!ids.is_empty());
        }
        Ok(true)
    }

    /// Run the deployment loop forever.
    pub async fn run(&self) {
        let (_sender, shutdown) = tokio::sync::watch::channel(false);
        self.run_until_shutdown(shutdown).await;
    }

    pub(crate) async fn run_until_shutdown(
        &self,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        info!(
            interval_secs = self.config.deployment_interval_secs,
            "Starting deployment loop"
        );

        while !*shutdown.borrow() {
            if let Err(payload) = AssertUnwindSafe(self.tick()).catch_unwind().await {
                error!(
                    panic = panic_payload_message(payload.as_ref()),
                    "Deployment loop tick panicked"
                );
            }
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tokio::time::sleep(Duration::from_secs(self.config.deployment_interval_secs)) => {}
            }
        }
    }

    /// Drains the native runtimes of local deployments loaded by this process.
    ///
    /// When `stop_local_containers_on_shutdown` is set (`alien dev`), it also stops the
    /// Docker containers of local push deployments, including saved deployments this
    /// process has not reconciled yet. Every stop is attempted before an error returns.
    pub(crate) async fn shutdown_local_runtimes(&self) -> crate::error::Result<()> {
        let providers: Vec<(String, Arc<LocalBindingsProvider>)> = {
            let mut cache = self
                .local_bindings_cache
                .lock()
                .expect("local_bindings_cache poisoned");
            cache.drain().collect()
        };
        futures::future::join_all(
            providers
                .iter()
                .map(|(_, provider)| provider.clone().shutdown()),
        )
        .await;

        for (deployment_id, _) in &providers {
            self.server_bindings
                .local_queues
                .unregister(deployment_id)
                .await;
        }

        if !self.config.stop_local_containers_on_shutdown {
            return Ok(());
        }
        let loaded_results = futures::future::join_all(providers.iter().map(
            |(deployment_id, provider)| async move {
                provider
                    .stop_containers()
                    .await
                    .context(crate::error::ErrorData::InternalError {
                        message: format!(
                            "Failed to stop local containers of deployment '{deployment_id}'"
                        ),
                    })
            },
        ))
        .await;
        let saved_result = self
            .stop_saved_local_containers(
                &providers
                    .iter()
                    .map(|(deployment_id, _)| deployment_id.as_str())
                    .collect::<Vec<_>>(),
            )
            .await;
        for result in loaded_results {
            result?;
        }
        saved_result
    }

    /// Stops containers recorded by saved local push deployments that have no
    /// provider in this process, e.g. when a resumed session stops before its first
    /// reconciliation.
    async fn stop_saved_local_containers(&self, loaded: &[&str]) -> crate::error::Result<()> {
        let Some(state_dir) = &self.config.state_dir else {
            return Ok(());
        };
        let deployments = self
            .deployment_store
            .list_deployments(
                &Subject::system(),
                &DeploymentFilter {
                    platforms: Some(vec![Platform::Local]),
                    deployment_model: Some(DeploymentModel::Push),
                    ..Default::default()
                },
            )
            .await
            .context(crate::error::ErrorData::InternalError {
                message: "Failed to load saved local workloads for shutdown".to_string(),
            })?;
        let results = futures::future::join_all(
            deployments
                .iter()
                .filter(|deployment| !loaded.contains(&deployment.id.as_str()))
                .map(|deployment| (deployment.id.as_str(), state_dir.join(&deployment.id)))
                .filter(|(_, directory)| directory.join("containers").is_dir())
                .map(|(deployment_id, directory)| async move {
                    let manager = LocalContainerManager::new(directory).context(
                        crate::error::ErrorData::InternalError {
                            message: format!(
                                "Failed to load saved containers of deployment '{deployment_id}'"
                            ),
                        },
                    )?;
                    manager
                        .shutdown_all()
                        .await
                        .context(crate::error::ErrorData::InternalError {
                            message: format!(
                                "Failed to stop saved containers of deployment '{deployment_id}'"
                            ),
                        })
                }),
        )
        .await;
        for result in results {
            result?;
        }
        Ok(())
    }

    /// One iteration of the deployment loop.
    async fn tick(&self) {
        let mut filter = DeploymentFilter {
            statuses: Some(manager_candidate_statuses()),
            platforms: if self.config.targets.is_empty() {
                None
            } else {
                Some(self.config.targets.clone())
            },
            deployment_model: Some(DeploymentModel::Push),
            ..Default::default()
        };

        // Internal loop: no inbound caller. `Subject::system()` carries an
        // empty `bearer_token` — the documented signal to embedders that
        // no caller passthrough is available.
        let caller = Subject::system();

        match self.exclude_deferred(&caller, &mut filter, true).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                error!(%error, "Failed to list deployment candidates");
                return;
            }
        }

        for batch_index in 0..MAX_ACQUIRE_BATCHES_PER_TICK {
            let session = uuid::Uuid::new_v4().to_string();

            match self
                .deployment_store
                .acquire(
                    &caller,
                    &session,
                    &filter,
                    MAX_CONCURRENT_DEPLOYMENTS as u32,
                )
                .await
            {
                Ok(acquired) => {
                    if acquired.is_empty() {
                        break;
                    }

                    debug!(
                        count = acquired.len(),
                        session = %session,
                        batch_index,
                        "Acquired deployments"
                    );
                    stream::iter(acquired)
                        .for_each_concurrent(MAX_CONCURRENT_DEPLOYMENTS, |item| async {
                            self.process_deployment(
                                item.deployment,
                                item.execution_claim,
                                &session,
                                ProcessOptions::deployment_tick(),
                            )
                            .await;
                        })
                        .await;
                    match self.exclude_deferred(&caller, &mut filter, false).await {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(error) => {
                            error!(%error, "Failed to filter remaining deployment candidates");
                            break;
                        }
                    }
                }
                Err(e) => {
                    error!(error = %e, "Failed to acquire deployments");
                    break;
                }
            }
        }

        debug!(
            max_batches = MAX_ACQUIRE_BATCHES_PER_TICK,
            "Deployment loop tick yielded"
        );
    }

    pub(crate) async fn process_heartbeat_deployment(
        &self,
        deployment: DeploymentRecord,
        execution_claim: Option<crate::traits::deployment_store::ExecutionClaim>,
        session: &str,
    ) {
        self.process_deployment(
            deployment,
            execution_claim,
            session,
            ProcessOptions::heartbeat_tick(),
        )
        .await;
    }

    /// Reports a failed machine-list refresh once per streak (the next attempt is a minute
    /// away, and repeating the same line would bury everything else), and its recovery.
    fn note_membership_result<T, E: std::fmt::Display>(
        &self,
        deployment_id: &str,
        result: &Result<T, E>,
    ) {
        let mut failing = self
            .membership_failing
            .lock()
            .expect("membership_failing poisoned");
        match result {
            Err(error) => {
                if failing.insert(deployment_id.to_string()) {
                    error!(
                        %deployment_id,
                        %error,
                        "Could not update the machines the deployment's cluster admits; keeping the list as it is (further failures are not logged until it recovers)"
                    );
                }
            }
            Ok(_) => {
                if failing.remove(deployment_id) {
                    info!(%deployment_id, "Updating the machines the deployment's cluster admits works again");
                }
            }
        }
    }

    /// Process a single deployment: step until stable, reconcile, release.
    ///
    /// Returns `true` when acquisition should wait before trying this deployment again.
    async fn process_deployment(
        &self,
        deployment: DeploymentRecord,
        execution_claim: Option<crate::traits::deployment_store::ExecutionClaim>,
        session: &str,
        options: ProcessOptions,
    ) -> bool {
        let deployment_id = deployment.id.clone();

        // Always release the lock when we are done, even on error.
        let result = self
            .process_deployment_inner(deployment, execution_claim.clone(), session, options)
            .await;

        if let Err(e) = &result {
            error!(
                deployment_id = %deployment_id,
                error = %e,
                "Error processing deployment"
            );
        }

        // Capture the revision while we still own the lease.
        let caller = Subject::system();
        let deferred = if let Ok(Some(backoff)) = result {
            // A checkpoint may have changed the status and timestamp. Remember
            // the persisted record so later user actions can end the backoff.
            match self
                .deployment_store
                .get_deployment(&caller, &deployment_id)
                .await
            {
                Ok(Some(record)) => {
                    self.deferred.lock().expect("deferred poisoned").insert(
                        deployment_id.clone(),
                        DeferredDeployment {
                            status: backoff.status,
                            updated_at: record.updated_at,
                            // The reread can already contain a new user retry. Comparing
                            // against our own checkpoint must let that request through.
                            retry_requested: backoff.retry_requested,
                            recheck_after: chrono::Utc::now() + backoff.delay,
                        },
                    );
                }
                Ok(None) => {}
                Err(error) => {
                    error!(%deployment_id, %error, "Failed to remember deployment backoff")
                }
            }
            true
        } else {
            false
        };
        // Release lock unconditionally, including when reading the revision failed.
        if let Err(e) = self
            .deployment_store
            .release(&caller, &deployment_id, session, execution_claim.clone())
            .await
        {
            error!(
                deployment_id = %deployment_id,
                error = %e,
                "Failed to release deployment lock"
            );
        }
        deferred
    }

    async fn process_deployment_inner(
        &self,
        mut deployment: DeploymentRecord,
        execution_claim: Option<crate::traits::deployment_store::ExecutionClaim>,
        session: &str,
        options: ProcessOptions,
    ) -> Result<Option<AcquisitionBackoff>, AlienError> {
        let deployment_id = deployment.id.clone();
        let stack_settings = deployment
            .stack_settings
            .as_ref()
            .expect("stored deployment carries stack_settings");

        let skip_credentials = stack_settings.deployment_model == alien_core::DeploymentModel::Pull
            || (options.require_heartbeats_enabled && !stack_settings.heartbeats.is_enabled());

        let status = parse_status(&deployment.status);
        let had_credential_retry = deployment
            .runtime_metadata
            .as_ref()
            .is_some_and(|metadata| metadata.credential_retry.is_some());
        if let Some(metadata) = deployment.runtime_metadata.as_mut() {
            if metadata
                .credential_retry
                .as_ref()
                .is_some_and(|retry| retry.status != status)
            {
                metadata.credential_retry = None;
            }
        }

        if skip_credentials {
            if had_credential_retry {
                self.clear_skipped_credential_retry(&deployment, session, execution_claim)
                    .await?;
            }
            debug!(deployment_id = %deployment_id, "Skipping credentials for pull-mode or disabled heartbeat work");
            return Ok(None);
        }

        // 1. Get the release for this deployment.
        let prepared_startup_release = if deployment.platform == alien_core::Platform::Local
            && matches!(
                status,
                DeploymentStatus::InitialSetup | DeploymentStatus::Provisioning
            ) {
            deployment
                .runtime_metadata
                .as_ref()
                .filter(|metadata| metadata.pending_prepared_stack.is_none())
                .and_then(|metadata| metadata.pending_prepared_release_id.clone())
        } else {
            None
        };
        let target_release_id = prepared_startup_release
            .as_deref()
            .or(deployment.desired_release_id.as_deref())
            .or(deployment.current_release_id.as_deref());
        // Retention intentionally clears release references. A later explicit erase
        // operates on the saved resource controllers, without needing a build release.
        let deleting = matches!(
            status,
            DeploymentStatus::DeletePending
                | DeploymentStatus::Deleting
                | DeploymentStatus::DeleteFailed
        );
        if target_release_id.is_none() && !deleting {
            return Err(AlienError::new(GenericError {
                message: format!(
                    "Deployment {} has neither desired_release_id nor current_release_id",
                    deployment_id
                ),
            }));
        }

        let system = crate::auth::Subject::system();
        let (_, supplied_current) = supplied_release_stacks(&deployment);
        let deployment_stack = match target_release_id {
            Some(id) => target_release_stack(self.release_store.as_ref(), &deployment, id).await?,
            None => None,
        };

        // `current_release` is the release currently deployed, so its stack has
        // to come from that release. During an update it differs from the
        // target, and carrying the target's stack here would make anything
        // that asks "what is deployed now?" compare the target against itself.
        // The pull path hydrates it the same way.
        // A supplied current stack can differ from the target even for the
        // same release, when only the control plane's additions change.
        let current_release = match (deployment.current_release_id.as_ref(), supplied_current) {
            (None, _) => None,
            (Some(id), Some(stack)) => Some(ReleaseInfo {
                release_id: Some(id.clone()),
                version: None,
                description: None,
                stack,
                signed: None,
                signer_lists: Vec::new(),
            }),
            (Some(id), None) if Some(id.as_str()) == target_release_id => {
                deployment_stack.as_ref().map(|stack| ReleaseInfo {
                    release_id: Some(id.clone()),
                    version: None,
                    description: None,
                    stack: stack.clone(),
                    signed: None,
                    signer_lists: Vec::new(),
                })
            }
            (Some(id), None) => self
                .settled_stack(&system, &deployment_id, id, deployment.platform)
                .await?
                .map(|stack| ReleaseInfo {
                    release_id: Some(id.clone()),
                    version: None,
                    description: None,
                    stack,
                    signed: None,
                    signer_lists: Vec::new(),
                }),
        };

        let mut recorded_state = state_from_record(
            &deployment,
            status,
            deployment_stack.as_ref(),
            target_release_id,
        );
        recorded_state.current_release = current_release.clone();
        // A failed update that only refreshes the machines its cluster admits. Whatever goes
        // wrong before that refresh is logged and the lease released: nothing here may replace
        // the update's own error or write a checkpoint.
        let membership_only = status == DeploymentStatus::UpdateFailed
            && alien_deployment::membership_tick_wanted(&recorded_state);
        if let Some(next_status) = alien_deployment::destroy_without_runtime(&recorded_state) {
            info!(
                deployment_id = %deployment_id,
                next_status = ?next_status,
                "Runtime never started; skipping runtime cleanup"
            );
            let state_after = DeploymentState {
                status: next_status,
                error: None,
                retry_requested: false,
                ..recorded_state
            };
            // AWS revokes before the checkpoint, which hands the deployment to setup teardown.
            let state_after = crate::registry_access::revoke_before_persisting(
                self.deployment_store.as_ref(),
                &self.server_bindings.bindings_provider,
                &self.server_bindings.target_bindings_providers,
                &deployment_id,
                &deployment.project_id,
                state_after,
            )
            .await
            .map_err(|error| error.into_generic())?;
            self.checkpoint_without_step(
                &deployment_id,
                session,
                state_after.clone(),
                execution_claim,
            )
            .await?;
            crate::registry_access::revoke_after_persisting(
                self.deployment_store.as_ref(),
                &self.server_bindings.bindings_provider,
                &self.server_bindings.target_bindings_providers,
                &deployment_id,
                &deployment.project_id,
                &state_after,
            )
            .await
            .map_err(|error| error.into_generic())?;
            if state_after.status == DeploymentStatus::Deleted {
                self.server_bindings
                    .local_queues
                    .unregister(&deployment_id)
                    .await;
                self.local_bindings_cache
                    .lock()
                    .expect("local_bindings_cache poisoned")
                    .remove(&deployment_id);
                self.releases_in_registry
                    .lock()
                    .expect("releases_in_registry poisoned")
                    .remove(&deployment_id);
                self.deployment_store
                    .delete_deployment(&system, &deployment_id)
                    .await?;
            }
            return Ok(None);
        }

        // 2. Resolve credentials for the target platform and lifecycle phase.
        let resolved_credentials = match self
            .credential_resolver
            .resolve_with_capability(&deployment)
            .await
        {
            Ok(resolved) => resolved,
            Err(e) => {
                let e = crate::providers::credential_errors::classify_credential_error(e);
                if membership_only {
                    warn!(
                        deployment_id = %deployment_id,
                        error_code = %e.code,
                        error = %e,
                        "Credentials unavailable; not updating the machines the failed deployment's cluster admits"
                    );
                    return Ok(None);
                }
                let now = chrono::Utc::now();
                let retry_remaining = credential_error_retry_remaining(&deployment, &e, now);
                let waiting_for_driver = should_wait_for_credential_handoff(status, &deployment);
                if waiting_for_driver || retry_remaining.is_some() {
                    let retry = deployment
                        .runtime_metadata
                        .as_ref()
                        .and_then(|metadata| metadata.credential_retry.as_ref());
                    // One checkpoint starts the window; subsequent failures only release
                    // the lease. Expected setup-driver waits retain their existing semantics.
                    let checkpoint_retry_state = (!waiting_for_driver && retry.is_none())
                        || (waiting_for_driver && had_credential_retry);
                    let mut retry_state_saved = true;
                    if checkpoint_retry_state {
                        recorded_state
                            .runtime_metadata
                            .get_or_insert_default()
                            .credential_retry = (!waiting_for_driver).then_some(CredentialRetry {
                            started_at: now,
                            status,
                        });
                        recorded_state.error = deployment_record_error(&deployment.error);
                        let expected_retry = recorded_state
                            .runtime_metadata
                            .as_ref()
                            .and_then(|metadata| metadata.credential_retry.clone());
                        let saved = self
                            .checkpoint_without_step(
                                &deployment_id,
                                session,
                                recorded_state,
                                execution_claim.clone(),
                            )
                            .await;
                        retry_state_saved = match saved {
                            Ok(record)
                                if record
                                    .runtime_metadata
                                    .as_ref()
                                    .and_then(|metadata| metadata.credential_retry.as_ref())
                                    == expected_retry.as_ref() =>
                            {
                                true
                            }
                            Ok(_) => {
                                warn!(%deployment_id, "Store dropped credential retry state; failing with the credential error");
                                false
                            }
                            Err(error) => {
                                warn!(%deployment_id, %error, "Store rejected credential retry state; failing with the credential error");
                                false
                            }
                        };
                    }
                    if retry_state_saved {
                        warn!(
                            deployment_id = %deployment_id,
                            status = ?status,
                            platform = ?deployment.platform,
                            retry_window_remaining_secs = ?retry_remaining.map(|duration| duration.as_secs()),
                            error_code = %e.code,
                            error = %e,
                            "Credentials unavailable for deployment phase; waiting to retry or for credential handoff"
                        );
                        return Ok(Some(AcquisitionBackoff {
                            status,
                            delay: CREDENTIAL_RETRY_INTERVAL,
                            retry_requested: checkpoint_retry_state && deployment.retry_requested,
                        }));
                    }
                }
                warn!(
                    deployment_id = %deployment_id,
                    status = ?status,
                    platform = ?deployment.platform,
                    retryable = e.retryable,
                    error_code = %e.code,
                    error = %e,
                    "Credential resolution failed for manager-owned phase"
                );
                let error = if deleting {
                    let mut current = state_from_record(
                        &deployment,
                        status,
                        deployment_stack.as_ref(),
                        target_release_id,
                    );
                    current.current_release = current_release.clone();
                    explain_lost_management_role(&deployment, &current, e.into_generic())
                } else {
                    e.into_generic()
                };
                return self
                    .checkpoint_phase_failure(PhaseFailure {
                        deployment: &deployment,
                        status,
                        deployment_stack: deployment_stack.as_ref(),
                        target_release_id,
                        current_release,
                        had_credential_retry,
                        error,
                        session,
                        execution_claim,
                    })
                    .await;
            }
        };

        if had_credential_retry {
            deployment
                .runtime_metadata
                .as_mut()
                .expect("retry metadata exists")
                .credential_retry = None;
            recorded_state.runtime_metadata = deployment.runtime_metadata.clone();
            recorded_state.error = deployment_record_error(&deployment.error);
            // The cleared retry window is persisted by exactly one checkpoint: the
            // runner's own step checkpoint, or the one below when no step runs.
            // A separate checkpoint before the step would be a second write under
            // the same claim, and a checkpoint that settles a Running or
            // RefreshFailed heartbeat ends that claim, so the step's checkpoint
            // would then be refused as a lost claim.
        }

        if needs_provision_capability(status) && !resolved_credentials.has_provision_capability {
            debug!(
                deployment_id = %deployment_id,
                status = ?status,
                platform = ?deployment.platform,
                "Skipping bootstrap phase because resolved credentials cannot provision"
            );
            // Acquisition consumes the persisted retry. If we cannot run setup,
            // return it while we still own the lease so a setup-capable driver
            // can acquire the same failed deployment after we release it.
            if deployment.retry_requested || had_credential_retry {
                self.checkpoint_without_step(
                    &deployment_id,
                    session,
                    DeploymentState {
                        error: deployment_record_error(&deployment.error),
                        ..recorded_state
                    },
                    execution_claim,
                )
                .await?;
            }
            return Ok(Some(AcquisitionBackoff {
                status,
                delay: UNPROVISIONABLE_RECHECK_INTERVAL,
                retry_requested: deployment.retry_requested,
            }));
        }
        let client_config = resolved_credentials.client_config;

        if let Some(id) = target_release_id {
            if deployment_stack.is_none() {
                return Err(AlienError::new(GenericError {
                    message: format!(
                        "Release {} does not contain a stack for platform {}",
                        id, deployment.platform
                    ),
                }));
            }
        }
        if let Err(error) = self
            .check_release_images(
                &deployment,
                status,
                target_release_id,
                deployment_stack.as_ref(),
            )
            .await
        {
            return self
                .checkpoint_phase_failure(PhaseFailure {
                    deployment: &deployment,
                    status,
                    deployment_stack: deployment_stack.as_ref(),
                    target_release_id,
                    current_release,
                    had_credential_retry,
                    error: error.into_generic(),
                    session,
                    execution_claim,
                })
                .await;
        }
        let mut state = recorded_state.clone();
        // Worked out again below from the release this step runs.
        state.error = deployment_record_error(&deployment.error)
            .filter(|error| !is_inputs_not_applied(error));

        // 4. Build the deployment config. External runners that acquire this
        //    deployment get the same config from the acquire route. Without
        //    its management identity a setup render can't proceed; that is
        //    saved as the deployment's failure, like a credential failure.
        let management_config = match resolve_deployment_management_config(
            self.credential_resolver.as_ref(),
            &deployment,
            deployment.platform,
            ManagementRenderer::Runner,
        )
        .await
        {
            Ok(management_config) => management_config,
            Err(error) => {
                warn!(
                    deployment_id = %deployment_id,
                    status = ?status,
                    platform = ?deployment.platform,
                    error = %error,
                    "Management identity unavailable for a setup render"
                );
                if membership_only {
                    return Ok(None);
                }
                return self
                    .checkpoint_phase_failure(PhaseFailure {
                        deployment: &deployment,
                        status,
                        deployment_stack: deployment_stack.as_ref(),
                        target_release_id,
                        current_release,
                        had_credential_retry,
                        error,
                        session,
                        execution_claim,
                    })
                    .await;
            }
        };
        // Values the deployment keeps on this manager are loaded only for the
        // config and the in-memory state; neither is saved with them.
        let loaded = async {
            let held =
                crate::values::hydrate_held_values(self.values.as_deref(), &deployment).await?;
            let (held, generated) = crate::values::with_generated_inputs(
                self.values.as_deref(),
                deployment_stack.as_ref(),
                held,
            )
            .await?;
            let step_values = crate::values::HeldValues::of_step(
                self.values.as_deref(),
                &self.config,
                &deployment,
                &held,
                deployment_stack.as_ref(),
            )
            .await?;
            step_values.restore(state.stack_state.as_mut())?;
            Ok::<_, AlienError<crate::error::ErrorData>>((held, generated.slots, step_values))
        }
        .await;
        let (held, generated_slots, step_values) = match loaded {
            Ok(loaded) => loaded,
            Err(error) => {
                warn!(
                    deployment_id = %deployment_id,
                    error = %error,
                    "Held values could not be loaded for the deployment"
                );
                if membership_only {
                    return Ok(None);
                }
                return self
                    .checkpoint_phase_failure(PhaseFailure {
                        deployment: &deployment,
                        status,
                        deployment_stack: deployment_stack.as_ref(),
                        target_release_id,
                        current_release,
                        had_credential_retry,
                        error: error.into_generic(),
                        session,
                        execution_claim,
                    })
                    .await;
            }
        };
        let mut config = RunnerConfigSources {
            config: &self.config,
            credential_resolver: self.credential_resolver.as_ref(),
            bindings_provider: &self.server_bindings.bindings_provider,
            target_bindings_providers: &self.server_bindings.target_bindings_providers,
            commands_keys: self
                .commands_keys
                .as_ref()
                .map(
                    |(token_store, log_buffer)| crate::auth::commands_key::CommandsKeyStores {
                        signing_key: &self.config.response_signing_key,
                        token_store: token_store.as_ref(),
                        log_buffer: log_buffer.as_ref(),
                    },
                ),
        }
        .deployment_config(
            &held,
            deployment_stack.as_ref(),
            management_config,
            !alien_infra::extension_bundle::release_extensions(&state).is_empty(),
        )
        .await?;
        let inputs_not_applied = deployment_stack
            .as_ref()
            .filter(|_| !deleting && shows_inputs_not_applied(&deployment))
            .and_then(|stack| inputs_not_applied(stack, &held));
        drop(held);
        self.add_signed_statements(&deployment, &mut state, &mut config)
            .await?;

        // Local `alien dev` workers keep the deployment token.
        let runtime_credentials = self
            .runtime_credentials
            .as_ref()
            .filter(|_| deployment.platform != Platform::Local);
        if let Some(credentials) = runtime_credentials {
            // Controllers obtain bounded credentials from the trusted per-deployment
            // provider below; the audience itself carries no authority.
            config.runtime_identity_audience = Some(credentials.audience().to_owned());
        }

        // Standalone-mode bridge: inject a BYO Horizon backend from env vars
        // when an external control plane did not supply one. It stays out of
        // the shared config: its management token is this manager's own
        // secret, not something to hand to every runner that acquires.
        if config.compute_backend.is_none() {
            if let (Ok(url), Ok(cluster_id), Ok(token)) = (
                std::env::var("ALIEN_BYO_HORIZON_URL"),
                std::env::var("ALIEN_BYO_HORIZON_CLUSTER_ID"),
                std::env::var("ALIEN_BYO_HORIZON_MANAGEMENT_TOKEN"),
            ) {
                if !url.is_empty() && !cluster_id.is_empty() && !token.is_empty() {
                    let mut clusters = std::collections::HashMap::new();
                    clusters.insert(
                        cluster_id.clone(),
                        alien_core::HorizonClusterConfig {
                            machine_url: None,
                            cluster_id,
                            management_token: token,
                            runtime_identity: None,
                            horizon_machine_image: None,
                        },
                    );
                    config.compute_backend = Some(alien_core::ComputeBackend::Horizon(
                        alien_core::HorizonConfig {
                            url,
                            horizon_machine_image: synthesize_byo_horizon_machine_image(),
                            clusters,
                        },
                    ));
                }
            }
        }

        // 6. Build service provider.
        // Use LocalBindingsProvider for local platform, default provider for cloud platforms.
        let mut service_provider = match deployment.platform {
            alien_core::Platform::Local => {
                let state_dir = self.config.state_dir.as_ref().ok_or_else(|| {
                    AlienError::new(GenericError {
                        message: "state_dir is required for Local platform deployments but was not configured".to_string(),
                    })
                })?;
                let local_bindings = get_or_create_local_bindings_provider(
                    &self.local_bindings_cache,
                    state_dir,
                    &deployment_id,
                )?;
                self.server_bindings.local_queues.register(
                    &deployment_id,
                    local_bindings.queue_manager().clone(),
                    &self.config.base_url(),
                );
                DefaultPlatformServiceProvider::with_local_bindings(local_bindings)
            }
            _ => DefaultPlatformServiceProvider::default(),
        };
        if let Some(credentials) = runtime_credentials {
            service_provider = service_provider.with_runtime_registry_credentials(Arc::new(
                crate::auth::runtime_capability::DeploymentRegistryCredentials::new(
                    credentials.clone(),
                    &deployment,
                    deployment_stack
                        .as_ref()
                        .map(|stack| stack.command_targets())
                        .unwrap_or_default(),
                ),
            ));
        }
        let service_provider: Arc<dyn alien_infra::PlatformServiceProvider> = match self
            .with_extensions(service_provider, &deployment, &state)
            .await
        {
            Ok(provider) => Arc::new(provider),
            Err(error) => {
                warn!(
                    deployment_id = %deployment_id,
                    error = %error,
                    "Extension bundles could not be loaded"
                );
                return self
                    .checkpoint_phase_failure(PhaseFailure {
                        deployment: &deployment,
                        status,
                        deployment_stack: deployment_stack.as_ref(),
                        target_release_id,
                        current_release,
                        had_credential_retry,
                        error,
                        session,
                        execution_claim,
                    })
                    .await;
            }
        };

        // 7. Step loop — use the shared runner with ManagerTransport for
        //    per-step reconciliation (state persistence + registry access).
        let operation = if matches!(
            state.status,
            DeploymentStatus::DeletePending
                | DeploymentStatus::Deleting
                | DeploymentStatus::DeleteFailed
        ) {
            LoopOperation::Delete
        } else {
            LoopOperation::Deploy
        };

        let policy = RunnerPolicy {
            max_steps: options.max_steps,
            operation,
            delay_strategy: alien_deployment::runner::DelayStrategy::Yield,
        };

        let transport = ManagerTransport::new(
            self.deployment_store.clone(),
            self.server_bindings.bindings_provider.clone(),
            self.server_bindings.target_bindings_providers.clone(),
            deployment.project_id.clone(),
            session.to_string(),
            execution_claim.clone(),
            self.config.supported_aws_regions.clone(),
        )
        .with_held_values(step_values)
        .with_generated_slots(generated_slots)
        .with_inputs_not_applied(inputs_not_applied)
        .with_release_targeting(Some(crate::release_targeting::ReleaseTargeting {
            release_store: self.release_store.clone(),
            channels: self.release_channels.clone(),
        }));

        let mut config = config;

        // A failed update takes no step, and a failed cluster takes a step that does
        // nothing, so neither would refresh the machines the cluster admits. That is
        // all this tick does: it writes nothing to the deployment, and a request to
        // retry is never read here (such a deployment takes the normal step below).
        if alien_deployment::membership_tick_wanted(&state) {
            let tick = alien_deployment::run_membership_tick(
                &state,
                &config,
                &client_config,
                &deployment_id,
                &transport,
                service_provider.clone(),
            )
            .await;
            self.note_membership_result(&deployment_id, &tick);
            if state.status == DeploymentStatus::UpdateFailed {
                // Nothing is checkpointed, not even a cleared credential-retry window. A
                // failed refresh was reported above and changes nothing, so it is no error here.
                return Ok(None);
            }
        }

        let runner_result = if options.require_heartbeats_enabled {
            alien_deployment::runner::run_running_refresh_step_loop(
                &mut state,
                &mut config,
                &client_config,
                &deployment_id,
                &policy,
                &transport,
                Some(service_provider),
                None,
            )
            .await
        } else {
            alien_deployment::runner::run_step_loop(
                &mut state,
                &mut config,
                &client_config,
                &deployment_id,
                &policy,
                &transport,
                Some(service_provider),
                None,
            )
            .await
        };

        match &runner_result {
            Ok(RunnerResult {
                loop_result,
                steps_executed,
                ..
            }) => {
                info!(
                    deployment_id = %deployment_id,
                    status = ?loop_result.final_status,
                    stop_reason = ?loop_result.stop_reason,
                    outcome = ?loop_result.outcome,
                    steps = steps_executed,
                    "Deployment step loop completed"
                );
            }
            Err(e) => {
                error!(
                    deployment_id = %deployment_id,
                    error = %e,
                    "Deployment step loop failed"
                );
            }
        }

        // A runner that ran no step wrote no checkpoint, so the cleared credential
        // retry window still needs its single write.
        if had_credential_retry
            && matches!(&runner_result, Ok(result) if result.steps_executed == 0)
        {
            self.checkpoint_without_step(&deployment_id, session, recorded_state, execution_claim)
                .await?;
        }

        // 8. Handle deleted deployments — clean up the record. Loop
        // context — no inbound caller; pass `Subject::system()`.
        if state.status == DeploymentStatus::Deleted {
            self.server_bindings
                .local_queues
                .unregister(&deployment_id)
                .await;
            self.local_bindings_cache
                .lock()
                .expect("local_bindings_cache poisoned")
                .remove(&deployment_id);
            self.releases_in_registry
                .lock()
                .expect("releases_in_registry poisoned")
                .remove(&deployment_id);
            info!(deployment_id = %deployment_id, "Deployment deleted, removing record");
            let caller = Subject::system();
            if let Err(e) = self
                .deployment_store
                .delete_deployment(&caller, &deployment_id)
                .await
            {
                error!(
                    deployment_id = %deployment_id,
                    error = %e,
                    "Failed to delete deployment record"
                );
            }
        }

        // 9. Notify dev-mode watchers of state change.
        if let Some(ref tx) = self.dev_status_tx {
            let _ = tx.send(());
        }

        // Propagate step loop errors to the caller (which logs and releases the lock).
        runner_result.map(|_| None).map_err(|e| e.into_generic())
    }

    /// `provider` with the extensions of the releases `state` names, from this manager's bundles,
    /// each stepping its controller for `deployment`.
    async fn with_extensions(
        &self,
        provider: DefaultPlatformServiceProvider,
        deployment: &DeploymentRecord,
        state: &DeploymentState,
    ) -> Result<DefaultPlatformServiceProvider, AlienError> {
        if alien_infra::extension_bundle::release_extensions(state).is_empty() {
            return Ok(provider);
        }
        let bundles = self.extension_bundles.as_ref().ok_or_else(|| {
            AlienError::new(GenericError {
                message: "The deployment's releases use extensions, and this manager stores no extension bundles".to_string(),
            })
        })?;
        bundles
            .provider_for(
                provider,
                &deployment.project_id,
                &deployment.id,
                state,
                |extension| {
                    Some(crate::extension_controllers::identity_credentials(
                        self.credential_resolver.clone(),
                        deployment,
                        extension,
                    ))
                },
            )
            .await
    }

    /// Saves `failure` as the deployment's error in its phase's failed status and backs off
    /// acquisition. A failure already saved unchanged is not written again.
    async fn checkpoint_phase_failure(
        &self,
        failure: PhaseFailure<'_>,
    ) -> Result<Option<AcquisitionBackoff>, AlienError> {
        let PhaseFailure {
            deployment,
            status,
            deployment_stack,
            target_release_id,
            current_release,
            had_credential_retry,
            error,
            session,
            execution_claim,
        } = failure;
        let failed_status = failed_status_for_deployment_error(status);
        let backoff = AcquisitionBackoff {
            status: failed_status,
            delay: PHASE_FAILURE_RECHECK_INTERVAL,
            retry_requested: false,
        };
        let unchanged = status == failed_status
            && !deployment.retry_requested
            && !had_credential_retry
            && deployment_record_error(&deployment.error).as_ref() == Some(&error);
        if unchanged {
            warn!(
                deployment_id = %deployment.id,
                status = ?status,
                error_code = %error.code,
                error = %error,
                "Phase still failing with its saved error; backing off"
            );
            return Ok(Some(backoff));
        }
        warn!(
            deployment_id = %deployment.id,
            status = ?status,
            failed_status = ?failed_status,
            error_code = %error.code,
            "Checkpointing failed deployment state"
        );
        let mut failed_state = failed_state_for_phase_error(
            deployment,
            status,
            deployment_stack,
            target_release_id,
            error,
        );
        failed_state.current_release = current_release;
        self.checkpoint_without_step(&deployment.id, session, failed_state, execution_claim)
            .await?;
        Ok(Some(backoff))
    }

    async fn clear_skipped_credential_retry(
        &self,
        deployment: &DeploymentRecord,
        session: &str,
        execution_claim: Option<crate::traits::deployment_store::ExecutionClaim>,
    ) -> Result<(), AlienError> {
        let mut state = state_from_record(deployment, parse_status(&deployment.status), None, None);
        state.error = deployment_record_error(&deployment.error);
        if let Some(metadata) = state.runtime_metadata.as_mut() {
            metadata.credential_retry = None;
        }
        // A metadata-only checkpoint must preserve both release snapshots, including
        // a pending target different from the currently installed release.
        let (target_stack, current_stack) = supplied_release_stacks(deployment);
        for (is_current, id, supplied) in [
            (true, deployment.current_release_id.as_ref(), current_stack),
            (
                false,
                deployment
                    .desired_release_id
                    .as_ref()
                    .or(deployment.current_release_id.as_ref()),
                target_stack,
            ),
        ] {
            let Some(id) = id else { continue };
            let stack = if let Some(stack) = supplied {
                stack
            } else {
                self.release_store
                    .get_release(&Subject::system(), id)
                    .await?
                    .and_then(|release| release.stacks.get(&deployment.platform).cloned())
                    .ok_or_else(|| {
                        AlienError::new(GenericError {
                            message: format!(
                                "Release {id} is unavailable while clearing credential retry state"
                            ),
                        })
                    })?
            };
            let release = Some(ReleaseInfo {
                release_id: Some(id.clone()),
                version: None,
                description: None,
                stack,
                signed: None,
                signer_lists: Vec::new(),
            });
            if is_current {
                state.current_release = release;
            } else {
                state.target_release = release;
            }
        }
        self.checkpoint_without_step(&deployment.id, session, state, execution_claim)
            .await?;
        Ok(())
    }

    async fn checkpoint_without_step(
        &self,
        deployment_id: &str,
        session: &str,
        state: DeploymentState,
        execution_claim: Option<crate::traits::deployment_store::ExecutionClaim>,
    ) -> Result<DeploymentRecord, AlienError> {
        let outcome = self
            .deployment_store
            .reconcile(
                &Subject::system(),
                ReconcileData {
                    deployment_id: deployment_id.to_string(),
                    session: session.to_string(),
                    state,
                    update_heartbeat: false,
                    suggested_delay_ms: None,
                    heartbeats: Vec::new(),
                    observed_inventory_batches: Vec::new(),
                    capabilities: Vec::new(),
                    operator_version: None,
                    execution_claim,
                    operations_report: None,
                },
            )
            .await?;
        let mut record = outcome.record;
        // Credential-retry bookkeeping is saved this way for Running deployments too.
        crate::release_targeting::retarget_if_settled(
            self.deployment_store.as_ref(),
            self.release_store.as_ref(),
            self.release_channels.as_deref(),
            &Subject::system(),
            &mut record,
        )
        .await?;
        Ok(record)
    }
}

/// The stack a runner deploys for the deployment's target release: the one a
/// control plane supplied, else the release's stack for the deployment's
/// platform. `None` when the release has no stack for that platform.
pub(crate) async fn target_release_stack(
    release_store: &dyn ReleaseStore,
    deployment: &DeploymentRecord,
    target_release_id: &str,
) -> Result<Option<Stack>, AlienError> {
    // A control plane that supplies stacks may have added resources to the
    // release's stack for this deployment; deploy what it supplied.
    if let (Some(stack), _) = supplied_release_stacks(deployment) {
        return Ok(Some(stack));
    }
    let release = release_store
        .get_release(&Subject::system(), target_release_id)
        .await?
        .ok_or_else(|| {
            AlienError::new(GenericError {
                message: format!("Release {} not found", target_release_id),
            })
        })?;
    Ok(release.stacks.get(&deployment.platform).cloned())
}

/// What the deployment config is built from, besides the deployment itself.
pub(crate) struct RunnerConfigSources<'a> {
    pub config: &'a ManagerConfig,
    pub credential_resolver: &'a dyn CredentialResolver,
    pub bindings_provider: &'a Option<Arc<dyn BindingsProviderApi>>,
    pub target_bindings_providers: &'a HashMap<Platform, Arc<dyn BindingsProviderApi>>,
    /// Issues the commands key of command receivers built before capability
    /// files. `None` hands such receivers no key.
    pub commands_keys: Option<crate::auth::commands_key::CommandsKeyStores<'a>>,
}

/// What renders a deployment's stack, which decides where its management identity comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManagementRenderer {
    /// This manager's loop, or a runner acquiring from it. Its config is
    /// [`RunnerConfigSources::deployment_config`], which keeps a control plane's supplied
    /// config, management identity included, over anything else.
    Runner,
    /// A target delivered to a pull Operator (sync or air-gapped bundle). It is built without the
    /// supplied config's identity (`build_target_deployment_config`).
    PullTarget,
}

/// What the next operation of a deployment does with its management identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManagementIdentityUse {
    /// The operation renders the stack and creates or updates its resources. Without the
    /// identity the stack renders without its setup-owned 'management' resource, so a
    /// resolution failure fails the operation.
    RendersSetup,
    /// A Running refresh: it observes the prepared stack and renders no setup, but its
    /// executor still reads the identity (the AWS permissions-boundary check), so it gets it as
    /// it always did. A resolution failure is logged and the refresh runs without it, as before.
    Refresh,
    /// Deletion and teardown remove what is installed; no handler they run reads the identity,
    /// so it isn't resolved and a manager that can't render setup can still delete.
    Unused,
}

impl ManagementIdentityUse {
    /// The use for the operation `renderer` runs next for a deployment in `status`. An Operator
    /// that is Running or RefreshFailed turns a delivered target into an update
    /// (`accept_target_release` in alien-operator's sync loop) and keeps its config for later
    /// refreshes, so for a pull target those statuses render setup like any update.
    pub(crate) fn of(renderer: ManagementRenderer, status: DeploymentStatus) -> Self {
        match status {
            DeploymentStatus::Pending
            | DeploymentStatus::PreflightsFailed
            | DeploymentStatus::InitialSetup
            | DeploymentStatus::InitialSetupFailed
            | DeploymentStatus::Provisioning
            | DeploymentStatus::WaitingForMachines
            | DeploymentStatus::WaitingForSecrets
            | DeploymentStatus::ProvisioningFailed
            | DeploymentStatus::UpdatePending
            | DeploymentStatus::Updating
            | DeploymentStatus::UpdateFailed => Self::RendersSetup,
            DeploymentStatus::Running | DeploymentStatus::RefreshFailed => match renderer {
                ManagementRenderer::Runner => Self::Refresh,
                ManagementRenderer::PullTarget => Self::RendersSetup,
            },
            DeploymentStatus::DeletePending
            | DeploymentStatus::Deleting
            | DeploymentStatus::DeleteFailed
            | DeploymentStatus::TeardownRequired
            | DeploymentStatus::TeardownFailed
            | DeploymentStatus::RetentionRequired
            | DeploymentStatus::Retained
            | DeploymentStatus::Deleted
            | DeploymentStatus::Error => Self::Unused,
        }
    }
}

/// The management identity `renderer` renders a deployment's stack with, in the order each
/// renderer has always used:
/// - [`ManagementRenderer::Runner`]: a control plane's supplied deployment config's identity,
///   then the deployment record's, then the credential resolver's;
/// - [`ManagementRenderer::PullTarget`]: the deployment record's, then the resolver's.
///
/// The resolver derives the identity from `platform`'s management binding. How its failure is
/// handled follows [`ManagementIdentityUse`]. A stack with no setup-owned management resource,
/// e.g. an Operator's in an external cluster, renders the same without the identity, so for it a
/// failure is logged and the render goes on without it, as before. Which stacks have one is
/// [`stack_renders_management_identity`], the predicate the RemoteStackManagement mutation uses.
pub(crate) async fn resolve_deployment_management_config(
    credential_resolver: &dyn CredentialResolver,
    deployment: &DeploymentRecord,
    platform: Platform,
    renderer: ManagementRenderer,
) -> Result<Option<ManagementConfig>, AlienError> {
    let supplied = match renderer {
        ManagementRenderer::Runner => deployment
            .deployment_config
            .as_ref()
            .and_then(|config| config.management_config.as_ref()),
        ManagementRenderer::PullTarget => None,
    };
    if let Some(config) = supplied.or(deployment.management_config.as_ref()) {
        return Ok(Some(config.clone()));
    }
    let use_ = ManagementIdentityUse::of(renderer, parse_status(&deployment.status));
    if use_ == ManagementIdentityUse::Unused {
        return Ok(None);
    }
    let resolved = credential_resolver
        .resolve_management_config(platform)
        .await
        .context(GenericError {
            message: format!(
                "Failed to resolve the {platform} management identity for deployment {}",
                deployment.id
            ),
        });
    match resolved {
        Err(error) if use_ == ManagementIdentityUse::Refresh => {
            warn!(
                deployment_id = %deployment.id,
                %error,
                "Refreshing without the management identity; the refresh renders no setup"
            );
            Ok(None)
        }
        Err(error)
            if deployment.stack_settings.as_ref().is_some_and(|settings| {
                !stack_renders_management_identity(
                    deployment.platform,
                    deployment.base_platform,
                    settings,
                    deployment
                        .stack_state
                        .as_ref()
                        .is_some_and(management_identity_installed),
                )
            }) =>
        {
            warn!(
                deployment_id = %deployment.id,
                %error,
                "Rendering without the management identity, which this deployment's stack doesn't use"
            );
            Ok(None)
        }
        resolved => resolved,
    }
}

impl RunnerConfigSources<'_> {
    /// The deployment config a runner applies to this deployment.
    ///
    /// The manager's loop runs with it, and the acquire route returns it to
    /// any other runner (such as `alien deploy`). Both must apply the same
    /// config: when they differ, the second runner to apply rolls every
    /// workload again with a different spec.
    ///
    /// `deployment_stack` is the target release's stack; `None` when the
    /// deployment has none yet, so no resource receives command variables.
    /// `management_config` comes from [`resolve_deployment_management_config`] for
    /// [`ManagementRenderer::Runner`]. `releases_list_extensions` says whether the
    /// deployment's current or target release lists an extension, whose identity's trust
    /// needs the management ExternalId.
    pub(crate) async fn deployment_config(
        &self,
        deployment: &DeploymentRecord,
        deployment_stack: Option<&Stack>,
        management_config: Option<ManagementConfig>,
        releases_list_extensions: bool,
    ) -> Result<DeploymentConfig, AlienError> {
        // A command receiver built before capability files cannot read the
        // capability file, so it starts only with `ALIEN_COMMANDS_TOKEN`. It
        // gets the deployment's commands-only key, never the deployment token.
        let commands_key = match (deployment_stack, &self.commands_keys) {
            (Some(stack), Some(stores)) => {
                let unmarked = receivers_needing_commands_key(deployment, stack);
                if unmarked.is_empty() {
                    None
                } else {
                    crate::auth::commands_key::ensure_with(stores, &deployment.id, &unmarked).await
                }
            }
            _ => None,
        };
        let environment_variables = deployment_environment_variables(
            self.config,
            deployment,
            deployment_stack,
            commands_key.as_deref(),
        )?;
        let monitoring = deployment
            .deployment_config
            .as_ref()
            .and_then(|config| config.monitoring.clone())
            .or_else(|| build_monitoring_config(self.config, deployment));

        let native_image_host = crate::registry_access::derive_native_image_host(
            self.bindings_provider,
            self.target_bindings_providers,
            &deployment.platform,
        )
        .await;

        let gcp_federation_scope = (deployment.base_platform.unwrap_or(deployment.platform)
            == alien_core::Platform::Gcp)
            .then(|| deployment.gcp_federation_scope());
        // Never stored or serialized; a lookup failure fails the step rather than create an
        // extension identity whose trust lacks the ExternalId.
        let management_external_id = if releases_list_extensions {
            self.credential_resolver
                .management_external_id(deployment)
                .await
                .context(GenericError {
                    message: format!(
                        "Failed to look up the management ExternalId of deployment {}, which its extensions' identities trust",
                        deployment.id
                    ),
                })?
        } else {
            None
        };
        let config = if let Some(mut config) = deployment.deployment_config.clone() {
            config.management_external_id = management_external_id;
            // Stored installer configuration cannot choose the broker's authorization namespace.
            config.gcp_federation_scope = gcp_federation_scope;
            config.environment_variables = environment_variables;
            if config.deployment_name.is_none() {
                config.deployment_name = Some(deployment.name.clone());
            }
            if config.management_config.is_none() {
                config.management_config = management_config;
            }
            if config.deployment_token.is_none() {
                config.deployment_token = deployment.deployment_token.clone();
            }
            if config.base_platform.is_none() {
                config.base_platform = deployment.base_platform;
            }
            if config.monitoring.is_none() {
                config.monitoring = monitoring;
            }
            // A control plane that predates gate answers omits inputValues
            // entirely; resolving gates from declared defaults instead of the
            // stored answers would deprovision an enabled resource. Whenever
            // gates exist their answers are materialized at install, so a
            // legitimately supplied map is never empty.
            if config.input_values.is_empty() {
                config.input_values = deployment.input_values.clone();
            }
            // Only the v1 fingerprint is comparable with the release's
            // `setupFingerprints` value; any other version is ignored.
            config.installed_setup_marker = installed_setup_marker(deployment);
            config.manager_url = Some(self.config.base_url());
            config.native_image_host = native_image_host;
            config
        } else {
            let stack_settings = deployment.stack_settings.clone().ok_or_else(|| {
                AlienError::new(GenericError {
                    message: format!("Deployment {} has no stack settings", deployment.id),
                })
            })?;

            DeploymentConfig {
                management_external_id,
                image_registry: None,
                image_pull_secrets: Vec::new(),
                gcp_federation_scope,
                stored_secret_input_ids: None,
                input_values: deployment.input_values.clone(),
                deployment_name: Some(deployment.name.clone()),
                external_bindings: stack_settings.external_bindings.clone().unwrap_or_default(),
                stack_settings,
                management_config,
                environment_variables,
                allow_frozen_changes: false,
                setup_run: false,
                setup_run_id: None,
                deployment_id: None,
                compute_backend: None,
                base_platform: deployment.base_platform,
                label_domain: None,
                observe_label_selector: None,
                observe_all_namespaces: false,
                public_endpoints: None,
                domain_metadata: None,
                monitoring,
                manager_url: Some(self.config.base_url()),
                runtime_identity_audience: None,
                deployment_token: deployment.deployment_token.clone(),
                native_image_host,
                volume_restores: Vec::new(),
                value_slots: Vec::new(),
                deletion_policy: Default::default(),
                release_statements: None,
                signed_config: None,
                installed_setup_marker: installed_setup_marker(deployment),
            }
        };
        Ok(config)
    }
}

/// The opaque marker controllers compare to see that setup changed. The v1 setup fingerprint
/// deliberately leaves out permission grant bodies, so a re-run that adds a grant under the same
/// set ids keeps it; the control plane's recorded permission-set digest covers that. An older
/// control plane sends no digest, and the marker is the fingerprint alone.
pub(crate) fn installed_setup_marker(deployment: &DeploymentRecord) -> Option<String> {
    let fingerprint = match deployment.setup_fingerprint_version {
        Some(1) => deployment.setup_fingerprint.as_deref()?,
        _ => return None,
    };
    Some(match deployment.setup_drift_digest.as_deref() {
        Some(digest) if !digest.is_empty() => format!("{fingerprint}:{digest}"),
        _ => fingerprint.to_string(),
    })
}

/// The deployment's own environment variables plus those its stack inputs map
/// to, resolved against `stack` (the target release's stack). Pull targets
/// deliver this set; inputs that give one workload two values of a variable
/// are an error.
pub(crate) fn resolve_input_environment(
    stack: &alien_core::Stack,
    deployment: &DeploymentRecord,
) -> alien_core::Result<Vec<EnvironmentVariable>> {
    let InputEnvironmentParts {
        mut variables,
        inputs,
        ..
    } = input_environment_parts(stack, deployment);
    let resolved = resolve_each_input(&inputs, deployment)
        .map(|(id, variables)| Ok((id, variables?)))
        .collect::<alien_core::Result<Vec<_>>>()?;
    if let Some(conflict) = input_conflicts(stack, deployment, &resolved).pop() {
        return Err(conflict.error);
    }
    variables.extend(resolved.into_iter().flat_map(|(_, variables)| variables));
    Ok(variables)
}

/// The same set for the push loop, which never fails on it, with a sentence for
/// each input it leaves out. An input that doesn't resolve, or that gives a
/// workload a variable another input also gives it, must not hold a running
/// deployment, so it is skipped.
fn push_input_environment(
    stack: &alien_core::Stack,
    deployment: &DeploymentRecord,
) -> (Vec<EnvironmentVariable>, Vec<String>) {
    let InputEnvironmentParts {
        mut variables,
        inputs,
        mut not_applied,
    } = input_environment_parts(stack, deployment);
    let mut resolved = Vec::new();
    for (id, variables) in resolve_each_input(&inputs, deployment) {
        match variables {
            Ok(variables) => resolved.push((id, variables)),
            Err(error) => {
                warn!(
                    deployment_id = %deployment.id,
                    input_id = %id,
                    %error,
                    "Skipping a stack input whose environment variables don't resolve"
                );
                not_applied.push(error.message);
            }
        }
    }
    // Every input in a conflict is skipped: neither value is more right than
    // the other.
    let mut skipped = vec![false; resolved.len()];
    for conflict in input_conflicts(stack, deployment, &resolved) {
        for position in [conflict.first, conflict.second] {
            skipped[position] = true;
            warn!(
                deployment_id = %deployment.id,
                input_id = %resolved[position].0,
                variable = %conflict.variable,
                "Skipping a stack input that maps a variable another input also maps"
            );
        }
        not_applied.push(conflict.error.message);
    }
    for ((_, input_variables), skipped) in resolved.into_iter().zip(skipped) {
        if !skipped {
            variables.extend(input_variables);
        }
    }
    (variables, not_applied)
}

/// Each input's variables, resolved on its own: the other inputs keep their
/// definitions, so `when` conditions still see them.
fn resolve_each_input<'a>(
    inputs: &'a [alien_core::StackInputDefinition],
    deployment: &'a DeploymentRecord,
) -> impl Iterator<Item = (&'a str, alien_core::Result<Vec<EnvironmentVariable>>)> {
    inputs
        .iter()
        .enumerate()
        .filter(|(_, input)| !input.env.is_empty())
        .map(move |(index, input)| {
            let only_this: Vec<_> = inputs
                .iter()
                .enumerate()
                .map(|(other, definition)| {
                    let mut definition = definition.clone();
                    if other != index {
                        definition.env.clear();
                    }
                    definition
                })
                .collect();
            let variables = alien_core::resolve_stack_input_environment_variables(
                &only_this,
                &deployment.input_values,
                deployment.platform,
            );
            (input.id.as_str(), variables)
        })
}

/// Two inputs that can't both be delivered, by their positions in the resolved list.
struct InputConflict {
    first: usize,
    second: usize,
    variable: String,
    error: AlienError<alien_core::ErrorData>,
}

fn input_conflicts(
    stack: &alien_core::Stack,
    deployment: &DeploymentRecord,
    resolved: &[(&str, Vec<EnvironmentVariable>)],
) -> Vec<InputConflict> {
    let vault_workers = alien_core::vault_backed_workers(stack, deployment.platform);
    let mut conflicts = Vec::new();
    for (first, (first_id, first_variables)) in resolved.iter().enumerate() {
        for (second, (second_id, second_variables)) in resolved.iter().enumerate().skip(first + 1) {
            let found = first_variables.iter().find_map(|one| {
                second_variables.iter().find_map(|other| {
                    environment_conflict(one.into(), other.into(), &vault_workers)
                        .map(|shared| (one.name.clone(), shared))
                })
            });
            if let Some((variable, shared)) = found {
                conflicts.push(InputConflict {
                    first,
                    second,
                    variable: variable.clone(),
                    error: AlienError::new(alien_core::ErrorData::EnvironmentVariableConflict {
                        variable,
                        first: format!("stack input '{first_id}'"),
                        second: format!("stack input '{second_id}'"),
                        shared,
                    }),
                });
            }
        }
    }
    conflicts
}

/// What a push of `stack` leaves out of the deployment's environment, to show on the
/// deployment.
pub(crate) fn inputs_not_applied(
    stack: &alien_core::Stack,
    deployment: &DeploymentRecord,
) -> Option<AlienError> {
    let (_, reasons) = push_input_environment(stack, deployment);
    (!reasons.is_empty()).then(|| {
        AlienError::new(ErrorData::StackInputsNotApplied {
            reason: reasons.join(". "),
        })
        .into_generic()
    })
}

pub(crate) fn is_inputs_not_applied(error: &AlienError) -> bool {
    error.code == "STACK_INPUTS_NOT_APPLIED"
}

/// Whether this step may start showing inputs it doesn't apply. A Running deployment that
/// is only checked keeps the status it has: its owner learns of the inputs with the next
/// update or retry, and the error then stays while it is true and no failure replaces it.
pub(crate) fn shows_inputs_not_applied(deployment: &DeploymentRecord) -> bool {
    deployment.retry_requested
        || !matches!(
            parse_status(&deployment.status),
            DeploymentStatus::Running | DeploymentStatus::RefreshFailed
        )
        || deployment_record_error(&deployment.error)
            .as_ref()
            .is_some_and(is_inputs_not_applied)
}

struct InputEnvironmentParts {
    /// The deployment's own variables.
    variables: Vec<EnvironmentVariable>,
    /// The stack's inputs, without the mappings those variables already carry.
    inputs: Vec<alien_core::StackInputDefinition>,
    /// A sentence for each mapping left out because the deployment's own
    /// variable of that name conflicts with it.
    not_applied: Vec<String>,
}

fn input_environment_parts(
    stack: &alien_core::Stack,
    deployment: &DeploymentRecord,
) -> InputEnvironmentParts {
    let variables: Vec<EnvironmentVariable> = deployment
        .user_environment_variables
        .clone()
        .unwrap_or_default();
    let vault_workers = alien_core::vault_backed_workers(stack, deployment.platform);
    let mut not_applied = Vec::new();
    // Inputs mapped to environment variables resolve against the
    // target release, so a release that adds a mapped input takes
    // effect without re-onboarding. Variables the deployment already
    // carries win: embedders that resolve inputs themselves (into the
    // deployment's variables) keep their values, and those mappings aren't
    // resolved a second time. An input's other mappings still apply, and so
    // does a mapping to workloads the deployment's variable doesn't reach.
    let inputs = stack
        .inputs
        .iter()
        .map(|input| {
            let mut unresolved = input.clone();
            unresolved.env.retain(|mapping| {
                let same_name = || variables.iter().filter(|own| own.name == mapping.name);
                // Together the same-named variables may reach every workload of the mapping.
                let own_targets: Option<Vec<String>> = same_name()
                    .map(|own| own.target_resources.clone())
                    .collect::<Option<Vec<_>>>()
                    .map(|targets| targets.concat());
                if same_name().next().is_some()
                    && targets_cover(&own_targets, &mapping.target_resources)
                {
                    return false;
                }
                let Some(shared) = same_name().find_map(|own| {
                    environment_conflict(own.into(), mapping.delivery(&input.kind), &vault_workers)
                }) else {
                    return true;
                };
                if input.applies(&stack.inputs, &deployment.input_values, deployment.platform)
                    && (input.default.is_some()
                        || deployment
                            .input_values
                            .get(&input.id)
                            .is_some_and(|value| !value.is_null()))
                {
                    not_applied.push(
                        AlienError::new(alien_core::ErrorData::EnvironmentVariableConflict {
                            variable: mapping.name.clone(),
                            first: "the deployment's own variable".to_string(),
                            second: format!("stack input '{}'", input.id),
                            shared,
                        })
                        .message,
                    );
                }
                false
            });
            unresolved
        })
        .collect();
    InputEnvironmentParts {
        variables,
        inputs,
        not_applied,
    }
}

/// The environment variables snapshot injected into the deployment's
/// workloads: `ALIEN_DEPLOYMENT_ID`, `ALIEN_DEPLOYMENT_NAME`, command delivery
/// configuration, and the deployment's own variables.
pub(crate) fn deployment_environment_variables(
    config: &ManagerConfig,
    deployment: &DeploymentRecord,
    deployment_stack: Option<&Stack>,
    commands_key: Option<&str>,
) -> Result<EnvironmentVariablesSnapshot, AlienError> {
    let mut vars: Vec<EnvironmentVariable> = vec![
        EnvironmentVariable {
            name: ENV_ALIEN_DEPLOYMENT_ID.to_string(),
            value: deployment.id.clone(),
            var_type: EnvironmentVariableType::Plain,
            target_resources: None,
        },
        EnvironmentVariable {
            name: ENV_ALIEN_DEPLOYMENT_NAME.to_string(),
            value: deployment.name.clone(),
            var_type: EnvironmentVariableType::Plain,
            target_resources: None,
        },
    ];

    if let Some(deployment_stack) = deployment_stack {
        // Local/Kubernetes Worker push authentication. Cloud-native Worker
        // transports authenticate through their platform instead.
        if matches!(deployment.platform, Platform::Kubernetes | Platform::Local) {
            vars.extend(
                worker_commands_push_env_vars(
                    deployment.deployment_token.as_deref(),
                    deployment_stack,
                )
                .map_err(|e| e.into_generic())?,
            );
        }

        // Container/Daemon command receiver env — injected on EVERY platform.
        // Unlike workers, Containers and Daemons always deliver commands via
        // Pull, regardless of platform, so the receiver contract must reach
        // them everywhere, not just K8s/Local.
        // The Worker-only gate above is deliberately NOT applied here: its
        // justification (cloud *workers* use platform-native push) does not hold
        // for Container/Daemon receivers. The snapshot reaches Container/Daemon env
        // on any platform through the platform-independent per-resource dispatch in
        // `alien-deployment::inject_into_environment` (Container/Daemon downcast).
        // Empty when the stack declares no command-enabled Container/Daemon targets.
        vars.extend(
            commands_receiver_env_vars(
                config.commands_base_url(),
                deployment,
                deployment_stack,
                commands_key,
            )
            .map_err(|e| e.into_generic())?,
        );
    }

    match deployment_stack {
        Some(deployment_stack) => {
            vars.extend(push_input_environment(deployment_stack, deployment).0)
        }
        None => vars.extend(
            deployment
                .user_environment_variables
                .iter()
                .flatten()
                .cloned(),
        ),
    }

    // Keyed fingerprint of the variables, so the infra executor only sees a
    // change when the actual values change and the hash on a workload tells
    // nothing about them.
    let hash = alien_deployment::environment_snapshot_hash(&vars).map_err(|e| e.into_generic())?;

    Ok(EnvironmentVariablesSnapshot {
        variables: vars,
        hash,
        created_at: chrono::Utc::now().to_rfc3339(),
    })
}

/// Where a deployment without a monitoring config sends its logs: back to this manager, unless
/// the deployment turned telemetry off. The platform leaves `monitoring` empty for `off`, so
/// filling it here must honor the same setting.
fn build_monitoring_config(
    config: &ManagerConfig,
    deployment: &DeploymentRecord,
) -> Option<alien_core::OtlpConfig> {
    let telemetry_off = deployment
        .stack_settings
        .as_ref()
        .is_some_and(|settings| settings.telemetry == alien_core::TelemetryMode::Off);
    let otlp_enabled = config.otlp_endpoint.is_some() || config.enable_local_log_ingest();
    let token = deployment.deployment_token.as_ref()?;

    (otlp_enabled && !telemetry_off).then(|| alien_core::OtlpConfig {
        logs_endpoint: format!("{}/v1/logs", config.base_url()),
        logs_auth_header: format!("authorization=Bearer {}", token),
        metrics_endpoint: None,
        metrics_auth_header: None,
        resource_attributes: std::collections::HashMap::new(),
    })
}

/// Builds the scoped token that authenticates Local/Kubernetes command pushes
/// into each command-enabled Worker runtime. Container/Daemon receiver env is
/// wired separately below.
fn worker_commands_push_env_vars(
    deployment_token: Option<&str>,
    deployment_stack: &alien_core::Stack,
) -> Result<Vec<EnvironmentVariable>, alien_error::AlienError<alien_core::ErrorData>> {
    deployment_stack.worker_command_push_env_vars(deployment_token)
}

/// Builds the command *receiver* environment variables (`ALIEN_COMMANDS_URL`,
/// the credential, `ALIEN_COMMANDS_TARGET_RESOURCE_ID`,
/// `ALIEN_COMMANDS_TARGET_RESOURCE_TYPE`), each scoped via `target_resources` to a
/// single command-enabled Container or Daemon. Unlike Worker push auth, this is
/// injected on every platform because Container/Daemon always deliver via Pull.
///
/// A Container or Daemon on a machine with a runtime identity gets no token:
/// the machine writes a short-lived command credential into the files named in
/// its environment. That holds only when `alien build` recorded that the
/// receiver reads the capability file.
///
/// Every other receiver gets `commands_key`, the deployment's commands-only
/// key, in `ALIEN_COMMANDS_TOKEN`: receivers built before capability files, and
/// receivers on Local (`alien dev`), Kubernetes, Azure or a cluster without a
/// runtime identity, where no machine writes the files. With no key the deploy
/// fails with a named cause. No receiver gets the deployment token.
fn commands_receiver_env_vars(
    commands_base_url: String,
    deployment: &DeploymentRecord,
    deployment_stack: &alien_core::Stack,
    commands_key: Option<&str>,
) -> Result<Vec<EnvironmentVariable>, alien_error::AlienError<alien_core::ErrorData>> {
    let needs_key = receivers_needing_commands_key(deployment, deployment_stack);
    deployment_stack.receiver_command_env_vars(&commands_base_url, |resource_id| {
        if needs_key.iter().any(|id| id == resource_id) {
            ReceiverCommandCredential::Token(commands_key.map(str::to_owned))
        } else {
            ReceiverCommandCredential::HostFiles
        }
    })
}

/// The command-enabled Containers and Daemons that do not get the capability
/// file, and so need `ALIEN_COMMANDS_TOKEN`.
fn receivers_needing_commands_key(
    deployment: &DeploymentRecord,
    deployment_stack: &alien_core::Stack,
) -> Vec<String> {
    use alien_core::CommandTargetType;
    let compute_backend = deployment
        .deployment_config
        .as_ref()
        .and_then(|config| config.compute_backend.as_ref());
    deployment_stack
        .command_targets()
        .into_iter()
        .filter(|target| {
            matches!(
                target.resource_type,
                CommandTargetType::Container | CommandTargetType::Daemon
            )
        })
        .map(|target| target.resource_id)
        .filter(|id| {
            !(deployment_stack.command_receiver_reads_capability_file(id)
                && machine_writes_command_credentials(
                    deployment.platform,
                    compute_backend,
                    deployment_stack,
                    id,
                ))
        })
        .collect()
}

/// Whether the machines that run this Container or Daemon hold a runtime
/// identity, and so write its command credential files. A cluster gets one
/// when it is migrated to machine sessions; until then its workloads keep the
/// deployment token. Azure machines cannot open a session yet (horizond has
/// no Azure proof), so Azure Containers keep the token as well.
fn machine_writes_command_credentials(
    platform: Platform,
    compute_backend: Option<&alien_core::ComputeBackend>,
    stack: &Stack,
    resource_id: &str,
) -> bool {
    if !matches!(platform, Platform::Aws | Platform::Gcp | Platform::Machines) {
        return false;
    }
    let Some(alien_core::ComputeBackend::Horizon(backend)) = compute_backend else {
        return false;
    };
    let cluster = stack.resources.get(resource_id).and_then(|entry| {
        entry
            .config
            .downcast_ref::<alien_core::Container>()
            .and_then(|container| container.cluster.clone())
            .or_else(|| {
                entry
                    .config
                    .downcast_ref::<alien_core::Daemon>()
                    .and_then(|daemon| daemon.cluster.clone())
            })
    });
    match cluster {
        Some(cluster) => backend
            .clusters
            .get(&cluster)
            .is_some_and(|cluster| cluster.runtime_identity.is_some()),
        // Without a named cluster, every cluster must qualify.
        None => {
            !backend.clusters.is_empty()
                && backend
                    .clusters
                    .values()
                    .all(|cluster| cluster.runtime_identity.is_some())
        }
    }
}

fn should_wait_for_credential_handoff(
    status: DeploymentStatus,
    deployment: &DeploymentRecord,
) -> bool {
    match status {
        DeploymentStatus::Pending => true,
        DeploymentStatus::InitialSetup => {
            deployment.stack_state.as_ref().map_or(true, |stack_state| {
                !has_remote_stack_management_outputs(stack_state)
            })
        }
        _ => false,
    }
}

fn has_remote_stack_management_outputs(stack_state: &alien_core::StackState) -> bool {
    stack_state.resources.values().any(|resource_state| {
        resource_state.resource_type == "remote-stack-management"
            && resource_state.outputs.as_ref().is_some()
    })
}

/// An AWS delete whose management role the cloud refuses to let Alien assume says so: no step
/// can run, so every retry fails the same way until setup grants the role again or the record
/// is force-deleted. Any other credential failure is returned unchanged. A refusal is never
/// retryable: `classify_credential_error` makes it permanent.
fn explain_lost_management_role(
    deployment: &DeploymentRecord,
    current: &DeploymentState,
    error: AlienError,
) -> AlienError {
    let (Some(stack_state), Some(stack_settings)) = (
        deployment.stack_state.as_ref(),
        deployment.stack_settings.as_ref(),
    ) else {
        return error;
    };
    // Role assumption uses the access configuration these outputs record.
    let Some(role) = stack_state.resources.values().find_map(|resource| {
        resource
            .outputs
            .as_ref()?
            .downcast_ref::<alien_core::RemoteStackManagementOutputs>()
            .map(|outputs| outputs.access_configuration.clone())
    }) else {
        return error;
    };
    if !assuming_role_was_refused(&error, &role) {
        return error;
    }
    let Some(lost) = alien_deployment::delete_access_lost(
        format!("the cloud account refuses to let Alien assume the management role '{role}'"),
        current,
        stack_state,
        stack_settings.setup_management,
        &stack_settings.external_bindings.clone().unwrap_or_default(),
        Some(&deployment.id),
    ) else {
        return error;
    };
    alien_error::ContextError::context(error, lost).into_generic()
}

/// Whether `error` is AssumeRole on `role` refused by AWS: an access denial naming the role,
/// beneath the role assumption that failed.
fn assuming_role_was_refused(error: &AlienError, role: &str) -> bool {
    let field = |error: &AlienError, key: &str| {
        error
            .context
            .as_ref()
            .and_then(|context| context.get(key))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    let mut assuming = false;
    std::iter::successors(Some(error), |error| error.source.as_deref()).any(|error| {
        assuming |= error.code == "AUTHENTICATION_FAILED"
            && field(error, "method").as_deref() == Some("role_assumption");
        assuming
            && error.code == "REMOTE_ACCESS_DENIED"
            && field(error, "resource_name").as_deref() == Some(role)
    })
}

/// Newly granted GCP target-SA permissions can take minutes to propagate after setup.
/// Limit this exception to the first provisioning and the target impersonation hop.
fn is_initial_gcp_iam_propagation(deployment: &DeploymentRecord, error: &AlienError) -> bool {
    if deployment.platform != Platform::Gcp
        || parse_status(&deployment.status) != DeploymentStatus::Provisioning
        || deployment.current_release_id.is_some()
    {
        return false;
    }
    let target_email = deployment.stack_state.as_ref().and_then(|stack| {
        stack
            .resources
            .values()
            .filter(|resource| resource.resource_type == "remote-stack-management")
            .find_map(|resource| {
                resource
                    .outputs
                    .as_ref()?
                    .downcast_ref::<alien_core::RemoteStackManagementOutputs>()
            })
            // The email, under both protocols; a federated access configuration is a descriptor.
            .map(|outputs| outputs.management_resource_id.as_str())
    });
    let Some(target_email) = target_email else {
        return false;
    };
    let target_operation = format!("{target_email}:generateAccessToken");
    let mut handoff = false;
    let mut cause = Some(error);
    while let Some(error) = cause {
        handoff |= error.code == "REMOTE_CREDENTIAL_HANDOFF_FAILED";
        if handoff && error.code == "HTTP_RESPONSE_ERROR" {
            if let Some(context) = error.context.as_ref() {
                let is_target_request = context
                    .get("url")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|url| url::Url::parse(url).ok())
                    .is_some_and(|url| {
                        url.path().rsplit('/').next().is_some_and(|operation| {
                            urlencoding::decode(operation)
                                .is_ok_and(|operation| operation == target_operation)
                        })
                    });
                if context
                    .get("http_status")
                    .and_then(serde_json::Value::as_u64)
                    == Some(403)
                    && is_target_request
                {
                    return true;
                }
            }
        }
        cause = error.source.as_deref();
    }
    false
}

fn credential_error_retry_remaining(
    deployment: &DeploymentRecord,
    error: &AlienError,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<Duration> {
    if parse_status(&deployment.status).is_failed()
        || (!error.retryable && !is_initial_gcp_iam_propagation(deployment, error))
    {
        return None;
    }
    credential_retry_remaining(deployment, now)
}

fn credential_retry_remaining(
    deployment: &DeploymentRecord,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<Duration> {
    let started_at = deployment
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.credential_retry.as_ref())
        .filter(|retry| retry.status == parse_status(&deployment.status))
        .map_or(now, |retry| retry.started_at);
    let elapsed = now
        .signed_duration_since(started_at)
        .to_std()
        .unwrap_or(Duration::ZERO);
    CREDENTIAL_ERROR_GRACE_PERIOD
        .checked_sub(elapsed)
        .filter(|remaining| !remaining.is_zero())
}

pub(crate) fn failed_state_for_phase_error(
    deployment: &DeploymentRecord,
    status: DeploymentStatus,
    deployment_stack: Option<&alien_core::Stack>,
    target_release_id: Option<&str>,
    error: AlienError,
) -> DeploymentState {
    let mut state = DeploymentState {
        status: failed_status_for_deployment_error(status),
        error: Some(error),
        retry_requested: false,
        ..state_from_record(deployment, status, deployment_stack, target_release_id)
    };
    if let Some(metadata) = state.runtime_metadata.as_mut() {
        metadata.credential_retry = None;
    }
    state
}

fn state_from_record(
    deployment: &DeploymentRecord,
    status: DeploymentStatus,
    deployment_stack: Option<&alien_core::Stack>,
    target_release_id: Option<&str>,
) -> DeploymentState {
    DeploymentState {
        status,
        platform: deployment.platform,
        current_release: deployment_stack.and_then(|stack| {
            deployment
                .current_release_id
                .as_ref()
                .map(|id| ReleaseInfo {
                    release_id: Some(id.clone()),
                    version: None,
                    description: None,
                    stack: stack.clone(),
                    signed: None,
                    signer_lists: Vec::new(),
                })
        }),
        target_release: deployment_stack.map(|stack| ReleaseInfo {
            release_id: target_release_id.map(str::to_owned),
            version: None,
            description: None,
            stack: stack.clone(),
            signed: None,
            signer_lists: Vec::new(),
        }),
        stack_state: deployment.stack_state.clone(),
        error: None,
        environment_info: deployment.environment_info.clone(),
        runtime_metadata: deployment.runtime_metadata.clone(),
        retry_requested: deployment.retry_requested,
        protocol_version: deployment.deployment_protocol_version,
    }
}

// Test ownership: Manager-specific behavior tests (status parsing, skip logic,
// active statuses, local bindings caching). Loop contract correctness is tested
// in alien-deployment::loop_contract — not duplicated here.

/// The stacks a control plane supplied for this step: the target (the
/// desired release, or the current one when nothing is desired) and the
/// installed current stack. `None` means read the release instead.
pub(crate) fn supplied_release_stacks(
    deployment: &DeploymentRecord,
) -> (Option<Stack>, Option<Stack>) {
    let Some(stacks) = deployment.supplied_stacks.as_ref() else {
        return (None, None);
    };
    let target = if deployment.desired_release_id.is_some() {
        stacks.desired.clone()
    } else {
        stacks.current.clone()
    };
    (target, stacks.current.clone())
}

#[cfg(test)]
mod tests {
    use super::{
        active_work_statuses, build_monitoring_config, commands_receiver_env_vars,
        credential_error_retry_remaining, deployment_environment_variables,
        get_or_create_local_bindings_provider, has_remote_stack_management_outputs,
        manager_candidate_statuses, needs_provision_capability, parse_status,
        resolve_deployment_management_config, retryable_failed_statuses,
        should_wait_for_credential_handoff, supplied_release_stacks, worker_commands_push_env_vars,
        DeploymentLoop, ManagementIdentityUse,
        ManagementIdentityUse::{Refresh, RendersSetup, Unused},
        ManagementRenderer, ProcessOptions, RunnerConfigSources, CREDENTIAL_ERROR_GRACE_PERIOD,
    };
    use alien_core::{
        Container, ContainerCode, Daemon, DaemonCode, DeploymentConfig, DeploymentState,
        DeploymentStatus, EnvironmentVariable, EnvironmentVariableType,
        EnvironmentVariablesSnapshot, Platform, ReleaseInfo, RemoteStackManagement,
        RemoteStackManagementOutputs, Resource, ResourceLifecycle, ResourceOutputs, ResourceSpec,
        ResourceStatus, SignedStatement, Stack, StackResourceState, StackSettings, StackSigning,
        StackState, Worker, WorkerCode, ENV_ALIEN_COMMANDS_TARGET_RESOURCE_ID,
        ENV_ALIEN_COMMANDS_TARGET_RESOURCE_TYPE, ENV_ALIEN_COMMANDS_TOKEN, ENV_ALIEN_COMMANDS_URL,
        ENV_ALIEN_DEPLOYMENT_ID, ENV_ALIEN_DEPLOYMENT_NAME,
    };
    use alien_deployment::loop_contract::{classify_status, LoopOperation};
    use alien_error::{AlienError, GenericError};
    use alien_local::{ContainerConfig, LocalContainerManager};
    use chrono::Utc;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tempfile::TempDir;

    use crate::auth::Subject;
    use crate::error::ErrorData;
    #[cfg(feature = "sqlite")]
    use crate::stores::sqlite::{
        SqliteDatabase, SqliteDeploymentStore, SqliteReleaseStore, SqliteSigningStore,
    };
    use crate::traits::deployment_store::{
        CreateDeploymentParams, DeploymentFilter, DeploymentRecord, SuppliedStacks,
    };
    use crate::traits::{
        CreateReleaseParams, CredentialResolver, DeploymentStore, ReleaseStore,
        ResolvedCredentials, ServerBindings, SignerListRecord, SigningStore,
    };
    use alien_bindings::providers::{kv::local::LocalKv, storage::local::LocalStorage};
    use alien_commands::{dispatchers::NullCommandDispatcher, InMemoryCommandRegistry};
    use async_trait::async_trait;

    #[test]
    fn setup_marker_follows_the_fingerprint_and_the_recorded_digest() {
        let mut record = deployment_record(DeploymentStatus::Running, None);
        assert_eq!(super::installed_setup_marker(&record), None);

        record.setup_fingerprint = Some("fp".to_string());
        record.setup_fingerprint_version = Some(1);
        // An older control plane records no digest: the fingerprint alone.
        assert_eq!(
            super::installed_setup_marker(&record).as_deref(),
            Some("fp")
        );

        // A re-run under the same fingerprint that records a digest changes the marker.
        record.setup_drift_digest = Some("d1".to_string());
        assert_eq!(
            super::installed_setup_marker(&record).as_deref(),
            Some("fp:d1")
        );
        // The same inputs give the same marker, so nothing retries.
        assert_eq!(
            super::installed_setup_marker(&record),
            super::installed_setup_marker(&record.clone())
        );
        record.setup_drift_digest = Some("d2".to_string());
        assert_eq!(
            super::installed_setup_marker(&record).as_deref(),
            Some("fp:d2")
        );

        // Only the v1 fingerprint is comparable.
        record.setup_fingerprint_version = Some(2);
        assert_eq!(super::installed_setup_marker(&record), None);
    }

    fn deployment_record(
        status: DeploymentStatus,
        stack_state: Option<StackState>,
    ) -> DeploymentRecord {
        DeploymentRecord {
            supplied_stacks: None,
            id: "dep_test".to_string(),
            workspace_id: "default".to_string(),
            project_id: "default".to_string(),
            name: "test".to_string(),
            deployment_group_id: "dg_test".to_string(),
            platform: Platform::Aws,
            deployment_protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
            base_platform: None,
            status: deployment_status_str(status).to_string(),
            stack_settings: Some(StackSettings::default()),
            stack_state,
            environment_info: None,
            runtime_metadata: None,
            current_release_id: None,
            desired_release_id: Some("rel_test".to_string()),
            configuration_revision: None,
            import_source: None,
            setup_method: None,
            setup_metadata: None,
            setup_target: None,
            setup_fingerprint: None,
            setup_drift_digest: None,
            setup_fingerprint_version: None,
            user_environment_variables: None,
            management_config: None,
            deployment_token: None,
            input_values: Default::default(),
            deployment_config: None,
            retry_requested: false,
            locked_by: None,
            locked_at: None,
            created_at: Utc::now(),
            updated_at: None,
            error: None,
        }
    }

    #[derive(Default)]
    struct RuntimeOnlyCredentials {
        visits: Mutex<Vec<String>>,
        fifth_visit_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    }

    #[async_trait]
    impl CredentialResolver for RuntimeOnlyCredentials {
        async fn management_external_id(
            &self,
            _: &DeploymentRecord,
        ) -> Result<Option<alien_core::ManagementExternalId>, AlienError> {
            Ok(None)
        }

        async fn resolve(
            &self,
            _: &DeploymentRecord,
        ) -> Result<alien_core::ClientConfig, AlienError> {
            Ok(alien_core::ClientConfig::Local {
                state_directory: "unused".to_string(),
            })
        }

        async fn resolve_with_capability(
            &self,
            deployment: &DeploymentRecord,
        ) -> Result<ResolvedCredentials, AlienError> {
            let visit_count = {
                let mut visits = self.visits.lock().unwrap();
                visits.push(deployment.id.clone());
                visits.len()
            };
            if visit_count == 5 {
                if let Some((entered, resume)) = &self.fifth_visit_gate {
                    entered.notify_one();
                    resume.notified().await;
                }
            }
            Ok(ResolvedCredentials {
                client_config: self.resolve(deployment).await?,
                has_provision_capability: false,
            })
        }
    }

    /// Credentials that can run every phase, for a test platform deployment.
    struct TestCredentials;

    #[async_trait]
    impl CredentialResolver for TestCredentials {
        async fn management_external_id(
            &self,
            _: &DeploymentRecord,
        ) -> Result<Option<alien_core::ManagementExternalId>, AlienError> {
            Ok(None)
        }

        async fn resolve(
            &self,
            _: &DeploymentRecord,
        ) -> Result<alien_core::ClientConfig, AlienError> {
            Ok(alien_core::ClientConfig::Test)
        }

        async fn resolve_with_capability(
            &self,
            deployment: &DeploymentRecord,
        ) -> Result<ResolvedCredentials, AlienError> {
            Ok(ResolvedCredentials {
                client_config: self.resolve(deployment).await?,
                has_provision_capability: true,
            })
        }
    }

    /// The status and error a push deployment of a release listing `extension` saves after one
    /// tick of a manager whose bundles are `bundles`.
    #[cfg(feature = "sqlite")]
    async fn tick_with_extension(
        extension: alien_core::ExtensionManifest,
        bundles: Option<Arc<crate::extension_bundles::ExtensionBundles>>,
    ) -> (String, String) {
        // A manager's builder sets the key; this loop runs without one.
        alien_deployment::set_ephemeral_secrets_digest_key();
        let temp = tempfile::tempdir().unwrap();
        let db = Arc::new(
            SqliteDatabase::new(temp.path().join("manager.db").to_str().unwrap())
                .await
                .unwrap(),
        );
        let store = Arc::new(SqliteDeploymentStore::new(db.clone()));
        let caller = Subject::system();
        let deployment = store
            .create_deployment(
                &caller,
                CreateDeploymentParams {
                    name: "extended".to_string(),
                    deployment_group_id: "dg_test".to_string(),
                    platform: Platform::Test,
                    deployment_protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
                    base_platform: None,
                    stack_settings: StackSettings {
                        deployment_model: alien_core::DeploymentModel::Push,
                        ..Default::default()
                    },
                    stack_state: None,
                    environment_variables: None,
                    public_subdomain: None,
                    input_values: Default::default(),
                    setup_item: None,
                    deployment_token: None,
                },
            )
            .await
            .unwrap();
        let filter = DeploymentFilter {
            deployment_ids: Some(vec![deployment.id.clone()]),
            ..Default::default()
        };
        let mut item = store
            .acquire(&caller, "manager-session", &filter, 1)
            .await
            .unwrap()
            .remove(0);
        item.deployment.desired_release_id = Some("rel_ext".to_string());
        let mut stack = Stack::new("extended".to_string()).build();
        stack.extensions = vec![extension];
        item.deployment.supplied_stacks = Some(SuppliedStacks {
            desired: Some(stack),
            current: None,
        });
        let bindings = Arc::new(ServerBindings {
            local_queues: Arc::new(alien_local::LocalQueueService::default()),
            kv: Arc::new(LocalKv::new(temp.path().join("kv")).await.unwrap()),
            command_storage: Arc::new(
                LocalStorage::new(temp.path().join("storage").to_string_lossy().to_string())
                    .unwrap(),
            ),
            command_dispatcher: Arc::new(NullCommandDispatcher),
            command_registry: Arc::new(InMemoryCommandRegistry::default()),
            artifact_registry: None,
            bindings_provider: None,
            target_bindings_providers: Default::default(),
            registry_routing_table: Arc::new(
                crate::routes::registry_proxy::RegistryRoutingTable::new(vec![]).unwrap(),
            ),
        });
        DeploymentLoop::new(
            Arc::new(crate::config::ManagerConfig::default()),
            store.clone(),
            Arc::new(SqliteReleaseStore::new(db.clone())),
            Arc::new(TestCredentials),
            bindings,
            None,
        )
        .with_extension_bundles(bundles)
        .process_deployment(
            item.deployment,
            item.execution_claim,
            "manager-session",
            ProcessOptions::deployment_tick(),
        )
        .await;
        let stored = store
            .get_deployment(&caller, &deployment.id)
            .await
            .unwrap()
            .unwrap();
        (
            stored.status,
            stored
                .error
                .map(|error| error.to_string())
                .unwrap_or_default(),
        )
    }

    /// The manager loads a release's extensions before the release's first step: a bundle it
    /// can't load fails the deployment naming the extension, and one it loads runs.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_push_deployment_runs_only_with_its_extensions_loaded() {
        use crate::traits::ExtensionBundleStore;
        use alien_infra::extension_bundle::testing::TestBundle;
        let bundle = TestBundle::new("acme", "1.0.0", &[]);
        let objects = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::providers::StateDirExtensionBundles::new(
            objects.path(),
        ));
        let bundles = Some(Arc::new(crate::extension_bundles::ExtensionBundles::new(
            store.clone(),
        )));
        let message = |(_, error): (String, String)| error;

        let unstored = message(tick_with_extension(bundle.manifest.clone(), None).await);
        let missing = message(tick_with_extension(bundle.manifest.clone(), bundles.clone()).await);
        let mut tampered = bundle.zip.clone();
        *tampered.last_mut().unwrap() ^= 1;
        let hex = bundle.manifest.digest.strip_prefix("sha256:").unwrap();
        store
            .put(&Subject::system(), "default", hex, tampered)
            .await
            .unwrap();
        let refused = message(
            tick_with_extension(
                bundle.manifest.clone(),
                Some(Arc::new(crate::extension_bundles::ExtensionBundles::new(
                    store.clone(),
                ))),
            )
            .await,
        );
        store
            .put(&Subject::system(), "default", hex, bundle.zip.clone())
            .await
            .unwrap();
        let (loaded_status, loaded) = tick_with_extension(
            bundle.manifest.clone(),
            Some(Arc::new(crate::extension_bundles::ExtensionBundles::new(
                store.clone(),
            ))),
        )
        .await;

        assert!(
            unstored.contains("stores no extension bundles"),
            "{unstored}"
        );
        assert!(
            missing.contains("Extension 'acme'") && missing.contains("no such bundle"),
            "{missing}"
        );
        assert!(
            refused.contains("Extension 'acme'") && refused.contains("sha256"),
            "{refused}"
        );
        assert_eq!(loaded_status, "provisioning", "{loaded}");
        assert!(loaded.is_empty(), "{loaded}");
    }

    /// The status and error an AWS deployment of project `prj_a` saves after one tick of a manager
    /// at `manager.test` whose registry is at `registry`, when it moves to `release`.
    #[cfg(feature = "sqlite")]
    async fn tick_with_release(
        registry: &str,
        status: &str,
        release: Stack,
        prepare: impl FnOnce(&mut DeploymentRecord),
    ) -> (String, String) {
        let (status, error, _) = ticks_with_release(registry, &[status], release, prepare).await;
        (status, error)
    }

    /// One tick per status of [`tick_with_release`]'s deployment on one manager, and how many
    /// deployments that manager then remembers as having their release's images.
    #[cfg(feature = "sqlite")]
    async fn ticks_with_release(
        registry: &str,
        statuses: &[&str],
        release: Stack,
        prepare: impl FnOnce(&mut DeploymentRecord),
    ) -> (String, String, usize) {
        use crate::routes::registry_proxy::{RegistryRoute, RegistryRoutingTable};

        // A manager's builder sets the key; this loop runs without one.
        alien_deployment::set_ephemeral_secrets_digest_key();
        let temp = tempfile::tempdir().unwrap();
        let db = Arc::new(
            SqliteDatabase::new(temp.path().join("manager.db").to_str().unwrap())
                .await
                .unwrap(),
        );
        let store = Arc::new(SqliteDeploymentStore::new(db.clone()));
        let caller = Subject::system();
        let deployment = store
            .create_deployment(
                &caller,
                CreateDeploymentParams {
                    name: "pulls".to_string(),
                    deployment_group_id: "dg_test".to_string(),
                    platform: Platform::Aws,
                    deployment_protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
                    base_platform: None,
                    stack_settings: StackSettings {
                        deployment_model: alien_core::DeploymentModel::Push,
                        ..Default::default()
                    },
                    stack_state: None,
                    environment_variables: None,
                    public_subdomain: None,
                    input_values: Default::default(),
                    setup_item: None,
                    deployment_token: None,
                },
            )
            .await
            .unwrap();
        let filter = DeploymentFilter {
            deployment_ids: Some(vec![deployment.id.clone()]),
            ..Default::default()
        };
        let mut item = store
            .acquire(&caller, "manager-session", &filter, 1)
            .await
            .unwrap()
            .remove(0);
        item.deployment.project_id = "prj_a".to_string();
        item.deployment.desired_release_id = Some("rel_new".to_string());
        item.deployment.supplied_stacks = Some(SuppliedStacks {
            desired: Some(release),
            current: None,
        });
        prepare(&mut item.deployment);
        let provider: Arc<dyn alien_bindings::BindingsProviderApi> = Arc::new(
            alien_bindings::BindingsProvider::new(
                alien_core::ClientConfig::Test,
                HashMap::from([(
                    "registry".to_string(),
                    serde_json::to_value(alien_core::bindings::ArtifactRegistryBinding::local(
                        registry.to_string(),
                        None,
                    ))
                    .unwrap(),
                )]),
            )
            .unwrap(),
        );
        let bindings = Arc::new(ServerBindings {
            local_queues: Arc::new(alien_local::LocalQueueService::default()),
            kv: Arc::new(LocalKv::new(temp.path().join("kv")).await.unwrap()),
            command_storage: Arc::new(
                LocalStorage::new(temp.path().join("storage").to_string_lossy().to_string())
                    .unwrap(),
            ),
            command_dispatcher: Arc::new(NullCommandDispatcher),
            command_registry: Arc::new(InMemoryCommandRegistry::default()),
            artifact_registry: None,
            bindings_provider: None,
            target_bindings_providers: Default::default(),
            // `old` is a prefix the registry used before, still read from.
            registry_routing_table: Arc::new(
                RegistryRoutingTable::with_legacy_routes(
                    ["artifacts", "old"]
                        .map(|prefix| RegistryRoute {
                            prefix: prefix.to_string(),
                            platform: Platform::Aws,
                            provider: provider.clone(),
                            binding_name: "registry".to_string(),
                        })
                        .to_vec(),
                    Vec::new(),
                    vec!["old".to_string()],
                )
                .unwrap(),
            ),
        });
        let manager = DeploymentLoop::new(
            Arc::new(crate::config::ManagerConfig {
                base_url: Some("https://manager.test".to_string()),
                ..Default::default()
            }),
            store.clone(),
            Arc::new(SqliteReleaseStore::new(db.clone())),
            Arc::new(TestCredentials),
            bindings,
            None,
        );
        for status in statuses {
            let mut deployment = item.deployment.clone();
            deployment.status = status.to_string();
            manager
                .process_deployment(
                    deployment,
                    item.execution_claim.clone(),
                    "manager-session",
                    ProcessOptions::deployment_tick(),
                )
                .await;
        }
        let remembered = manager
            .releases_in_registry
            .lock()
            .expect("releases_in_registry poisoned")
            .len();
        let stored = store
            .get_deployment(&caller, &deployment.id)
            .await
            .unwrap()
            .unwrap();
        (
            stored.status,
            stored
                .error
                .map(|error| error.to_string())
                .unwrap_or_default(),
            remembered,
        )
    }

    #[cfg(feature = "sqlite")]
    fn release_of_worker(image: &str) -> Stack {
        let worker = Worker::new("api".to_string())
            .code(WorkerCode::Image {
                image: image.to_string(),
            })
            .permissions("execution".to_string())
            .build();
        Stack::new("pulls".to_string())
            .add(worker, ResourceLifecycle::Live)
            .build()
    }

    #[cfg(feature = "sqlite")]
    async fn tick_with_image(registry: &str, status: &str, image: &str) -> (String, String) {
        tick_with_release(registry, status, release_of_worker(image), |_| {}).await
    }

    /// A release whose image is not in this manager's registry is refused before anything is
    /// rolled out, and the error names the CLI version that pushes to every manager. An image the
    /// registry holds, one from elsewhere and one the registry can't answer for are not refused.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_release_is_refused_when_its_image_is_not_in_the_registry() {
        let server = httpmock::MockServer::start_async().await;
        for (repository, tag, status) in [
            ("artifacts-prj_a", "held", 200),
            ("artifacts-prj_a", "gone", 404),
            ("artifacts-prj_a", "broken", 500),
            ("old-prj_a", "held", 200),
            ("old-prj_a", "gone", 404),
        ] {
            server
                .mock_async(|when, then| {
                    when.method("HEAD")
                        .path(format!("/v2/{repository}/manifests/{tag}"));
                    then.status(status);
                })
                .await;
        }
        let another_project = server
            .mock_async(|when, then| {
                when.method("HEAD")
                    .path("/v2/artifacts-prj_b/manifests/gone");
                then.status(404);
            })
            .await;
        let registry = server.address().to_string();
        let refusal = "Release 'rel_new' can't run on this manager because the image of 'api' is not in this manager's registry. Create a new release with `alien release` from alien CLI v3.3.81 or later (`alien upgrade`), which pushes the images to every manager of the project. If it warns that the images did not reach a manager, fix that and release again.";

        // A provisioning deployment whose images were found is remembered, until it moves on.
        let held = || release_of_worker("manager.test/artifacts-prj_a:held");
        for (statuses, remembered) in [
            (&["provisioning"][..], 1),
            (&["provisioning", "update-pending"][..], 0),
        ] {
            let (_, _, count) = ticks_with_release(&registry, statuses, held(), |_| {}).await;
            assert_eq!(count, remembered, "{statuses:?}");
        }

        // An image released under a prefix the registry used before is looked up there.
        let (_, error) =
            tick_with_image(&registry, "update-pending", "manager.test/old-prj_a:gone").await;
        assert!(error.contains(refusal), "{error}");

        for (from, to) in [
            ("pending", "preflights-failed"),
            ("provisioning", "provisioning-failed"),
            ("update-pending", "update-failed"),
        ] {
            let image = "manager.test/artifacts-prj_a:gone";
            let (status, error) = tick_with_image(&registry, from, image).await;
            assert_eq!(status, to, "{from}: {error}");
            assert!(error.contains(refusal), "{from}: {error}");
        }

        for image in [
            "manager.test/artifacts-prj_a:held",
            "manager.test/old-prj_a:held",
            "manager.test/artifacts-prj_a:broken",
            "manager.test/artifacts-prj_b:gone",
            "manager.test/artifacts-prj_a/../artifacts-prj_b:gone",
            "manager.test/artifacts-prj_a@../../artifacts-prj_b/manifests/gone",
            "ghcr.io/acme/api:gone",
            "other.test/artifacts-prj_a:gone",
        ] {
            let (_, error) = tick_with_image(&registry, "update-pending", image).await;
            assert!(!error.contains(refusal), "{image}: {error}");
        }
        assert_eq!(another_project.hits_async().await, 0);

        // A worker the deployment turned off pulls nothing.
        for turned_on in [true, false] {
            let mut release = release_of_worker("manager.test/artifacts-prj_a:gone");
            release.inputs = vec![serde_json::from_value(serde_json::json!({
                "id": "extra",
                "kind": "boolean",
                "providedBy": ["deployer"],
                "required": false,
                "label": "Extra",
                "description": "Whether to run the worker.",
                "default": { "type": "boolean", "value": turned_on },
            }))
            .unwrap()];
            release.resources["api"].enabled_when = Some("extra".to_string());
            let (_, error) = tick_with_release(&registry, "update-pending", release, |_| {}).await;
            assert_eq!(error.contains(refusal), turned_on, "{error}");
        }

        // A release that becomes the target while an older one is being applied doesn't stop that
        // one, and a retry doesn't get around the refusal.
        for (from, applied, retry, refused) in [
            ("updating", "rel_old", false, false),
            ("provisioning", "rel_old", false, false),
            ("provisioning", "rel_new", false, true),
            ("provisioning-failed", "rel_old", true, false),
            ("provisioning-failed", "rel_new", true, true),
            ("preflights-failed", "rel_new", true, true),
            ("update-failed", "rel_new", true, true),
            ("update-failed", "rel_new", false, false),
        ] {
            let release = release_of_worker("manager.test/artifacts-prj_a:gone");
            let (_, error) = tick_with_release(&registry, from, release, |deployment| {
                deployment.retry_requested = retry;
                deployment.runtime_metadata = Some(alien_core::RuntimeMetadata {
                    pending_prepared_release_id: Some(applied.to_string()),
                    ..Default::default()
                });
            })
            .await;
            assert_eq!(
                error.contains(refusal),
                refused,
                "{from} {applied} retry={retry}: {error}"
            );
        }
    }

    /// A sandbox released with a published bundle is refused for the image that bundle was built
    /// from only when its deployment renders the bundle from that image itself.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_published_sandbox_is_refused_only_for_an_image_it_pulls() {
        use alien_core::sandbox_build_role::SANDBOX_BUNDLE_STORAGE_ID;
        use alien_core::{Sandbox, SandboxCode, SandboxEgress, SandboxLifecyclePolicy};

        let server = httpmock::MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method("HEAD")
                    .path("/v2/artifacts-prj_a/manifests/gone");
                then.status(404);
            })
            .await;
        let registry = server.address().to_string();
        let mut with_bundle_storage = StackState::new(Platform::Aws);
        with_bundle_storage.resources.insert(
            SANDBOX_BUNDLE_STORAGE_ID.to_string(),
            StackResourceState::new_pending(
                alien_core::Storage::RESOURCE_TYPE.to_string(),
                alien_core::Resource::new(
                    alien_core::Storage::new(SANDBOX_BUNDLE_STORAGE_ID.to_string()).build(),
                ),
                Some(ResourceLifecycle::Frozen),
                Vec::new(),
            ),
        );
        for (stack_state, lifecycle, refused) in [
            (
                Some(with_bundle_storage.clone()),
                ResourceLifecycle::Live,
                true,
            ),
            (Some(with_bundle_storage), ResourceLifecycle::Frozen, false),
            (None, ResourceLifecycle::Live, false),
        ] {
            let sandbox = Sandbox::new("box".to_string())
                .code(SandboxCode::Image {
                    image: "s3://bundles/box/bundle.zip".to_string(),
                    bundled_from: Some("manager.test/artifacts-prj_a:gone".to_string()),
                })
                .egress(SandboxEgress::None)
                .lifecycle(SandboxLifecyclePolicy::default())
                .build();
            let release = Stack::new("pulls".to_string())
                .add(sandbox, lifecycle)
                .build();
            let (_, error) =
                tick_with_release(&registry, "update-pending", release, |deployment| {
                    deployment.stack_state = stack_state;
                })
                .await;
            assert_eq!(
                error.contains("the image of 'box' is not in this manager's registry"),
                refused,
                "{lifecycle:?}: {error}"
            );
        }
    }

    /// A protected deployment's step gets what its enforcers verify: the target release's
    /// signed statement for its platform, the project's signer lists and its newest signed
    /// config. Without them every protected update fails: management may not write what runs,
    /// and the verifier takes only signed statements.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_protected_step_carries_the_signed_release_signer_lists_and_config() {
        let temp = tempfile::tempdir().unwrap();
        let db = Arc::new(
            SqliteDatabase::new(temp.path().join("manager.db").to_str().unwrap())
                .await
                .unwrap(),
        );
        let releases = Arc::new(SqliteReleaseStore::new(db.clone()));
        let signing = Arc::new(SqliteSigningStore::new(db.clone()));
        let deployments = Arc::new(SqliteDeploymentStore::new(db.clone()));
        let stack: Stack =
            serde_json::from_value(serde_json::json!({"id": "shop", "resources": {}})).unwrap();
        let signed_aws = SignedStatement::new(br#"{"type":"release/v2","platform":"aws"}"#);
        let signed_gcp = SignedStatement::new(br#"{"type":"release/v2","platform":"gcp"}"#);
        let release = releases
            .create_release(
                &Subject::system(),
                CreateReleaseParams {
                    project_id: "default".to_string(),
                    stacks: HashMap::from([
                        (Platform::Aws, stack.clone()),
                        (Platform::Gcp, stack.clone()),
                    ]),
                    signed_stacks: HashMap::from([
                        (Platform::Aws, signed_aws.clone()),
                        (Platform::Gcp, signed_gcp),
                    ]),
                    setup_templates: HashMap::new(),
                    git_commit_sha: None,
                    git_commit_ref: None,
                    git_commit_message: None,
                },
            )
            .await
            .unwrap();
        let lists = [
            SignedStatement::new(br#"{"type":"signer-list/v1","sequence":1}"#),
            SignedStatement::new(br#"{"type":"signer-list/v1","sequence":2}"#),
        ];
        for (version, statement) in lists.iter().enumerate() {
            signing
                .add_signer_list(
                    "default",
                    &SignerListRecord {
                        version: version as u64 + 1,
                        statement: statement.clone(),
                        created_by: "ci".to_string(),
                        created_at: chrono::Utc::now(),
                    },
                )
                .await
                .unwrap();
        }
        let protected = StackSettings {
            signing: Some(StackSigning {
                fingerprint: format!("SHA256:{}", "a".repeat(64)),
                channel: "production".to_string(),
            }),
            ..Default::default()
        };
        let deployment = deployments
            .create_deployment(
                &Subject::system(),
                CreateDeploymentParams {
                    name: "shop".to_string(),
                    deployment_group_id: "dg_test".to_string(),
                    platform: Platform::Aws,
                    deployment_protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
                    base_platform: None,
                    stack_settings: protected.clone(),
                    stack_state: None,
                    environment_variables: None,
                    public_subdomain: None,
                    input_values: Default::default(),
                    setup_item: None,
                    deployment_token: None,
                },
            )
            .await
            .unwrap();
        let older_config = SignedStatement::new(br#"{"type":"config/v1","sequence":2}"#);
        let newest_config = SignedStatement::new(br#"{"type":"config/v1","sequence":3}"#);
        signing
            .add_config_statement(&deployment.id, 2, &older_config)
            .await
            .unwrap();
        signing
            .add_config_statement(&deployment.id, 3, &newest_config)
            .await
            .unwrap();

        let bindings = Arc::new(ServerBindings {
            local_queues: Arc::new(alien_local::LocalQueueService::default()),
            kv: Arc::new(LocalKv::new(temp.path().join("kv")).await.unwrap()),
            command_storage: Arc::new(
                LocalStorage::new(temp.path().join("storage").to_string_lossy().to_string())
                    .unwrap(),
            ),
            command_dispatcher: Arc::new(NullCommandDispatcher),
            command_registry: Arc::new(InMemoryCommandRegistry::default()),
            artifact_registry: None,
            bindings_provider: None,
            target_bindings_providers: Default::default(),
            registry_routing_table: Arc::new(
                crate::routes::registry_proxy::RegistryRoutingTable::new(vec![]).unwrap(),
            ),
        });
        let runner = |signing: Option<Arc<dyn SigningStore>>| {
            DeploymentLoop::new(
                Arc::new(crate::config::ManagerConfig::default()),
                deployments.clone(),
                releases.clone(),
                Arc::new(RuntimeOnlyCredentials::default()),
                bindings.clone(),
                None,
            )
            .with_signing(signing)
        };
        let step_input = |settings: StackSettings| {
            let state = DeploymentState {
                target_release: Some(ReleaseInfo {
                    release_id: Some(release.id.clone()),
                    version: None,
                    description: None,
                    stack: stack.clone(),
                    signed: None,
                    signer_lists: Vec::new(),
                }),
                ..super::state_from_record(&deployment, DeploymentStatus::Updating, None, None)
            };
            let config = DeploymentConfig::builder()
                .stack_settings(settings)
                .environment_variables(EnvironmentVariablesSnapshot {
                    variables: Vec::new(),
                    hash: String::new(),
                    created_at: String::new(),
                })
                .allow_frozen_changes(false)
                .external_bindings(Default::default())
                .build();
            (state, config)
        };

        let (mut state, mut config) = step_input(protected);
        runner(Some(signing.clone()))
            .add_signed_statements(&deployment, &mut state, &mut config)
            .await
            .unwrap();
        let target = state.target_release.unwrap();
        assert_eq!(target.signed, Some(signed_aws), "this platform's statement");
        assert_eq!(
            target.signer_lists,
            lists.to_vec(),
            "every version, oldest first"
        );
        assert_eq!(config.signed_config, Some(newest_config));

        // An unprotected deployment is left as it is, and never reads the signing store.
        let (mut state, mut config) = step_input(StackSettings::default());
        runner(None)
            .add_signed_statements(&deployment, &mut state, &mut config)
            .await
            .unwrap();
        let target = state.target_release.unwrap();
        assert_eq!(target.signed, None);
        assert!(target.signer_lists.is_empty());
        assert_eq!(config.signed_config, None);
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn skipped_bootstrap_preserves_retry_for_cli_acquisition() {
        let temp = tempfile::tempdir().unwrap();
        let db = Arc::new(
            SqliteDatabase::new(temp.path().join("manager.db").to_str().unwrap())
                .await
                .unwrap(),
        );
        let store = Arc::new(SqliteDeploymentStore::new(db.clone()));
        let caller = Subject::system();
        let deployment = store
            .create_deployment(
                &caller,
                CreateDeploymentParams {
                    name: "retry-race".to_string(),
                    deployment_group_id: "dg_test".to_string(),
                    platform: Platform::Aws,
                    deployment_protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
                    base_platform: None,
                    stack_settings: StackSettings {
                        deployment_model: alien_core::DeploymentModel::Push,
                        ..Default::default()
                    },
                    stack_state: None,
                    environment_variables: None,
                    public_subdomain: None,
                    input_values: Default::default(),
                    setup_item: None,
                    deployment_token: None,
                },
            )
            .await
            .unwrap();
        db.execute(&format!(
            "UPDATE deployments SET status = 'preflights-failed' WHERE id = '{}'",
            deployment.id
        ))
        .await
        .unwrap();
        store
            .set_retry_requested(&caller, &deployment.id)
            .await
            .unwrap();
        let filter = DeploymentFilter {
            deployment_ids: Some(vec![deployment.id.clone()]),
            statuses: Some(vec!["preflights-failed".to_string()]),
            deployment_model: Some(alien_core::DeploymentModel::Push),
            ..Default::default()
        };
        let mut acquired = store
            .acquire(&caller, "manager-session", &filter, 1)
            .await
            .unwrap();
        assert_eq!(acquired.len(), 1);
        let mut item = acquired.remove(0);
        assert!(item.deployment.retry_requested);
        let saved_error =
            serde_json::to_value(alien_error::AlienError::new(alien_error::GenericError {
                message: "Saved quota failure".to_string(),
            }))
            .unwrap();
        item.deployment.error = Some(saved_error.clone());
        item.deployment.desired_release_id = Some("rel_test".to_string());
        item.deployment.supplied_stacks = Some(SuppliedStacks {
            desired: Some(
                serde_json::from_value(serde_json::json!({"id": "retry", "resources": {}}))
                    .unwrap(),
            ),
            current: None,
        });
        let bindings = Arc::new(ServerBindings {
            local_queues: Arc::new(alien_local::LocalQueueService::default()),
            kv: Arc::new(LocalKv::new(temp.path().join("kv")).await.unwrap()),
            command_storage: Arc::new(
                LocalStorage::new(temp.path().join("storage").to_string_lossy().to_string())
                    .unwrap(),
            ),
            command_dispatcher: Arc::new(NullCommandDispatcher),
            command_registry: Arc::new(InMemoryCommandRegistry::default()),
            artifact_registry: None,
            bindings_provider: None,
            target_bindings_providers: Default::default(),
            registry_routing_table: Arc::new(
                crate::routes::registry_proxy::RegistryRoutingTable::new(vec![]).unwrap(),
            ),
        });
        let runner = DeploymentLoop::new(
            Arc::new(crate::config::ManagerConfig::default()),
            store.clone(),
            Arc::new(SqliteReleaseStore::new(db.clone())),
            Arc::new(RuntimeOnlyCredentials::default()),
            bindings.clone(),
            None,
        );
        runner
            .process_deployment(
                item.deployment,
                item.execution_claim,
                "manager-session",
                ProcessOptions::deployment_tick(),
            )
            .await;
        let stored = store
            .get_deployment(&caller, &deployment.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, "preflights-failed");
        assert_eq!(stored.error, Some(saved_error));
        assert!(
            stored.retry_requested,
            "skipping setup must not consume the CLI's retry"
        );
        assert!(stored.locked_by.is_none());
        assert!(stored.stack_state.is_none());
        let cli = store
            .acquire(&caller, "cli-session", &filter, 1)
            .await
            .unwrap();
        assert_eq!(
            cli.len(),
            1,
            "CLI must acquire after the incapable manager releases"
        );
        assert!(cli[0].deployment.retry_requested);
        store
            .release(
                &caller,
                &deployment.id,
                "cli-session",
                cli[0].execution_claim.clone(),
            )
            .await
            .unwrap();
        let releases = Arc::new(SqliteReleaseStore::new(db.clone()));
        let release = releases
            .create_release(
                &caller,
                crate::traits::release_store::CreateReleaseParams {
                    project_id: "default".to_string(),
                    stacks: HashMap::from([(
                        Platform::Aws,
                        serde_json::from_value(serde_json::json!({"id":"retry", "resources":{}}))
                            .unwrap(),
                    )]),
                    git_commit_sha: None,
                    git_commit_ref: None,
                    git_commit_message: None,
                    signed_stacks: Default::default(),
                    setup_templates: Default::default(),
                },
            )
            .await
            .unwrap();
        let mut ids = vec![deployment.id.clone()];
        for index in 0..4 {
            let other = store
                .create_deployment(
                    &caller,
                    CreateDeploymentParams {
                        name: format!("retry-race-{index}"),
                        deployment_group_id: "dg_test".to_string(),
                        platform: Platform::Aws,
                        deployment_protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
                        base_platform: None,
                        stack_settings: StackSettings {
                            deployment_model: alien_core::DeploymentModel::Push,
                            ..Default::default()
                        },
                        stack_state: None,
                        environment_variables: None,
                        public_subdomain: None,
                        input_values: Default::default(),
                        setup_item: None,
                        deployment_token: None,
                    },
                )
                .await
                .unwrap();
            ids.push(other.id);
        }
        for id in &ids {
            db.execute(&format!("UPDATE deployments SET status = 'preflights-failed', desired_release_id = '{}' WHERE id = '{}'", release.id, id)).await.unwrap();
            store.set_retry_requested(&caller, id).await.unwrap();
        }
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let credentials = Arc::new(RuntimeOnlyCredentials {
            fifth_visit_gate: Some((entered.clone(), resume.clone())),
            ..Default::default()
        });
        let runner = DeploymentLoop::new(
            Arc::new(crate::config::ManagerConfig::default()),
            store.clone(),
            releases,
            credentials.clone(),
            bindings,
            None,
        );
        let tick = tokio::spawn(async move { runner.tick().await });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("fifth deployment must be reached");
        // The fifth credential lookup stands in for unrelated slow cloud work.
        // Earlier skipped retries must already be available to the CLI.
        let earlier_ids = credentials.visits.lock().unwrap()[..4].to_vec();
        let earlier_filter = DeploymentFilter {
            deployment_ids: Some(earlier_ids),
            statuses: Some(vec!["preflights-failed".to_string()]),
            ..Default::default()
        };
        let earlier = store
            .acquire(&caller, "cli-during-tick", &earlier_filter, 4)
            .await
            .unwrap();
        let earlier_count = earlier.len();
        for item in earlier {
            assert!(item.deployment.retry_requested);
            store
                .set_retry_requested(&caller, &item.deployment.id)
                .await
                .unwrap();
            store
                .release(
                    &caller,
                    &item.deployment.id,
                    "cli-during-tick",
                    item.execution_claim,
                )
                .await
                .unwrap();
        }
        resume.notify_one();
        tick.await.unwrap();
        assert_eq!(
            earlier_count, 4,
            "skipped retries must be acquirable while unrelated work is still blocked"
        );
        let mut visits = credentials.visits.lock().unwrap().clone();
        visits.sort();
        ids.sort();
        assert_eq!(
            visits, ids,
            "each queued retry must be visited once without starving the fifth deployment"
        );
        let filter = DeploymentFilter {
            deployment_ids: Some(ids.clone()),
            statuses: Some(vec!["preflights-failed".to_string()]),
            ..Default::default()
        };
        let cli = store
            .acquire(&caller, "cli-after-tick", &filter, 5)
            .await
            .unwrap();
        assert_eq!(
            cli.len(),
            5,
            "all skipped leases must be returned before tick exits"
        );
        assert!(cli.iter().all(|item| item.deployment.retry_requested));
    }

    /// A manager whose credentials cannot provision a deployment's phase must
    /// not re-acquire it on every tick: each acquisition rewrites the row
    /// (lease, retry checkpoint, release) and nothing can change until a
    /// setup-capable driver acts. Covers an abandoned retry on a failed
    /// preflight and a pending deployment whose CLI never acquired it.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn deferred_deployment_is_not_reacquired_every_tick() {
        for (status, retry) in [("preflights-failed", true), ("pending", false)] {
            let temp = tempfile::tempdir().unwrap();
            let db = Arc::new(
                SqliteDatabase::new(temp.path().join("manager.db").to_str().unwrap())
                    .await
                    .unwrap(),
            );
            let store = Arc::new(SqliteDeploymentStore::new(db.clone()));
            let releases = Arc::new(SqliteReleaseStore::new(db.clone()));
            let caller = Subject::system();
            let release = releases
                .create_release(
                    &caller,
                    crate::traits::release_store::CreateReleaseParams {
                        project_id: "default".to_string(),
                        stacks: HashMap::from([(
                            Platform::Aws,
                            serde_json::from_value(
                                serde_json::json!({"id":"retry", "resources":{}}),
                            )
                            .unwrap(),
                        )]),
                        git_commit_sha: None,
                        git_commit_ref: None,
                        git_commit_message: None,
                        signed_stacks: Default::default(),
                        setup_templates: Default::default(),
                    },
                )
                .await
                .unwrap();
            let deployment = store
                .create_deployment(
                    &caller,
                    CreateDeploymentParams {
                        name: "abandoned".to_string(),
                        deployment_group_id: "dg_test".to_string(),
                        platform: Platform::Aws,
                        deployment_protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
                        base_platform: None,
                        stack_settings: StackSettings {
                            deployment_model: alien_core::DeploymentModel::Push,
                            ..Default::default()
                        },
                        stack_state: None,
                        environment_variables: None,
                        public_subdomain: None,
                        input_values: Default::default(),
                        setup_item: None,
                        deployment_token: None,
                    },
                )
                .await
                .unwrap();
            db.execute(&format!(
                "UPDATE deployments SET status = '{status}', desired_release_id = '{}' WHERE id = '{}'",
                release.id, deployment.id
            ))
            .await
            .unwrap();
            // The retry a CLI requested before it died, or one requested with
            // no CLI around.
            if retry {
                store
                    .set_retry_requested(&caller, &deployment.id)
                    .await
                    .unwrap();
            }
            db.execute("CREATE TABLE row_writes (n INTEGER)")
                .await
                .unwrap();
            db.execute(
                "CREATE TRIGGER count_row_writes AFTER UPDATE ON deployments BEGIN INSERT INTO row_writes VALUES (1); END",
            )
            .await
            .unwrap();
            let row_writes = || async {
                let conn = db.conn().lock().await;
                let mut rows = conn
                    .query("SELECT count(*) FROM row_writes", ())
                    .await
                    .unwrap();
                let row = rows.next().await.unwrap().unwrap();
                row.get::<i64>(0).unwrap()
            };
            let bindings = Arc::new(ServerBindings {
                local_queues: Arc::new(alien_local::LocalQueueService::default()),
                kv: Arc::new(LocalKv::new(temp.path().join("kv")).await.unwrap()),
                command_storage: Arc::new(
                    LocalStorage::new(temp.path().join("storage").to_string_lossy().to_string())
                        .unwrap(),
                ),
                command_dispatcher: Arc::new(NullCommandDispatcher),
                command_registry: Arc::new(InMemoryCommandRegistry::default()),
                artifact_registry: None,
                bindings_provider: None,
                target_bindings_providers: Default::default(),
                registry_routing_table: Arc::new(
                    crate::routes::registry_proxy::RegistryRoutingTable::new(vec![]).unwrap(),
                ),
            });
            let credentials = Arc::new(RuntimeOnlyCredentials::default());
            let runner = DeploymentLoop::new(
                Arc::new(crate::config::ManagerConfig::default()),
                store.clone(),
                releases,
                credentials.clone(),
                bindings,
                None,
            );
            let visits = || credentials.visits.lock().unwrap().len();

            runner.tick().await;
            assert_eq!(visits(), 1, "{status}: the first tick visits it once");
            let writes_after_first_tick = row_writes().await;
            assert!(
                writes_after_first_tick > 0,
                "{status}: the first tick leases it"
            );
            for _ in 0..20 {
                runner.tick().await;
            }
            assert_eq!(
                visits(),
                1,
                "{status}: later ticks must not acquire it again"
            );
            assert_eq!(
                row_writes().await,
                writes_after_first_tick,
                "{status}: later ticks must not write its row"
            );

            let stored = store
                .get_deployment(&caller, &deployment.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored.status, status);
            assert_eq!(stored.retry_requested, retry, "{status}: the retry is kept");
            assert!(stored.locked_by.is_none());

            // A setup-capable CLI still acquires it right away.
            let cli_filter = DeploymentFilter {
                deployment_ids: Some(vec![deployment.id.clone()]),
                statuses: Some(vec![status.to_string()]),
                deployment_model: Some(alien_core::DeploymentModel::Push),
                ..Default::default()
            };
            let cli = store
                .acquire(&caller, "cli-session", &cli_filter, 1)
                .await
                .unwrap();
            assert_eq!(cli.len(), 1, "{status}: the CLI must acquire it");
            assert_eq!(cli[0].deployment.retry_requested, retry);
            store
                .release_unused_acquisition(&caller, &cli[0], "cli-session")
                .await
                .unwrap();

            // Leaving it alone does not hold back other work: a deployment that
            // arrives later is acquired on the next tick.
            let newcomer = store
                .create_deployment(
                    &caller,
                    CreateDeploymentParams {
                        name: "newcomer".to_string(),
                        deployment_group_id: "dg_test".to_string(),
                        platform: Platform::Aws,
                        deployment_protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
                        base_platform: None,
                        stack_settings: StackSettings {
                            deployment_model: alien_core::DeploymentModel::Push,
                            ..Default::default()
                        },
                        stack_state: None,
                        environment_variables: None,
                        public_subdomain: None,
                        input_values: Default::default(),
                        setup_item: None,
                        deployment_token: None,
                    },
                )
                .await
                .unwrap();
            db.execute(&format!(
                "UPDATE deployments SET desired_release_id = '{}' WHERE id = '{}'",
                release.id, newcomer.id
            ))
            .await
            .unwrap();
            let parked_writes = row_writes().await;
            runner.tick().await;
            assert_eq!(
                credentials.visits.lock().unwrap()[1..],
                [newcomer.id.clone()],
                "{status}: the newcomer is acquired and the waiting deployment is not"
            );
            let parked_row = store
                .get_deployment(&caller, &deployment.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(parked_row.status, status);
            assert!(
                row_writes().await > parked_writes,
                "{status}: the newcomer was leased"
            );

            // The wait ends when its status changes (to another status these
            // credentials cannot provision either)...
            let other_status = if status == "pending" {
                "preflights-failed"
            } else {
                "pending"
            };
            db.execute(&format!(
                "UPDATE deployments SET status = '{other_status}', retry_requested = 1 WHERE id = '{}'",
                deployment.id
            ))
            .await
            .unwrap();
            runner.tick().await;
            assert_eq!(visits(), 3, "{status}: a status change ends the wait");
            assert_eq!(credentials.visits.lock().unwrap()[2], deployment.id);
            runner.tick().await;
            assert_eq!(visits(), 3, "{status}: the new status waits again");

            // ...or when the recheck time passes.
            for entry in runner
                .deferred
                .lock()
                .expect("deferred poisoned")
                .values_mut()
            {
                entry.recheck_after = chrono::Utc::now() - chrono::Duration::seconds(1);
            }
            runner.tick().await;
            assert_eq!(visits(), 5, "{status}: expired waits are rechecked");
        }
    }

    /// A deployment that turned telemetry off gets no log endpoint from this manager, as the
    /// platform already does; one that left it on gets this manager's.
    #[test]
    fn telemetry_off_gets_no_log_endpoint_from_the_manager() {
        let config = crate::config::ManagerConfig {
            enable_local_log_ingest: true,
            ..Default::default()
        };
        let deployment_with = |telemetry: alien_core::TelemetryMode| DeploymentRecord {
            deployment_token: Some("dep-token".to_string()),
            stack_settings: Some(StackSettings {
                telemetry,
                ..Default::default()
            }),
            ..deployment_record(DeploymentStatus::Running, None)
        };

        assert!(
            build_monitoring_config(&config, &deployment_with(alien_core::TelemetryMode::Off))
                .is_none()
        );
        let monitoring =
            build_monitoring_config(&config, &deployment_with(alien_core::TelemetryMode::Auto))
                .expect("telemetry left on ships logs to the manager");
        assert_eq!(
            monitoring.logs_endpoint,
            format!("{}/v1/logs", config.base_url())
        );
    }

    fn deployment_status_str(status: DeploymentStatus) -> &'static str {
        match status {
            DeploymentStatus::Pending => "pending",
            DeploymentStatus::PreflightsFailed => "preflights-failed",
            DeploymentStatus::InitialSetup => "initial-setup",
            DeploymentStatus::InitialSetupFailed => "initial-setup-failed",
            DeploymentStatus::Provisioning => "provisioning",
            DeploymentStatus::WaitingForMachines => "waiting-for-machines",
            DeploymentStatus::WaitingForSecrets => "waiting-for-secrets",
            DeploymentStatus::ProvisioningFailed => "provisioning-failed",
            DeploymentStatus::Running => "running",
            DeploymentStatus::RefreshFailed => "refresh-failed",
            DeploymentStatus::UpdatePending => "update-pending",
            DeploymentStatus::Updating => "updating",
            DeploymentStatus::UpdateFailed => "update-failed",
            DeploymentStatus::DeletePending => "delete-pending",
            DeploymentStatus::Deleting => "deleting",
            DeploymentStatus::DeleteFailed => "delete-failed",
            DeploymentStatus::TeardownRequired => "teardown-required",
            DeploymentStatus::TeardownFailed => "teardown-failed",
            DeploymentStatus::RetentionRequired => "retention-required",
            DeploymentStatus::Retained => "retained",
            DeploymentStatus::Deleted => "deleted",
            DeploymentStatus::Error => "error",
        }
    }

    fn stack_state_with_remote_management_outputs(has_outputs: bool) -> StackState {
        let mut state = StackState::with_resource_prefix(Platform::Aws, "test".to_string());
        let builder = StackResourceState::builder()
            .resource_type("remote-stack-management".to_string())
            .status(ResourceStatus::Running)
            .config(Resource::new(RemoteStackManagement {
                id: "remote-stack-management".to_string(),
            }))
            .dependencies(Vec::new());

        let resource_state = if has_outputs {
            builder
                .outputs(ResourceOutputs::new(RemoteStackManagementOutputs {
                    management_resource_id: "arn:aws:iam::123456789012:role/test-management"
                        .to_string(),
                    access_configuration: "arn:aws:iam::123456789012:role/test-management"
                        .to_string(),
                    legacy_remote_bindings_access: None,
                }))
                .build()
        } else {
            builder.build()
        };

        state
            .resources
            .insert("remote-stack-management".to_string(), resource_state);
        state
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn sqlite_store_can_acquire_every_active_work_status() {
        for status in active_work_statuses() {
            assert!(
                SqliteDeploymentStore::WORK_STATUSES.contains(&status.as_str()),
                "The deployment loop polls {status}, so SQLite must acquire it without a retry request"
            );
        }
    }

    #[test]
    fn active_work_statuses_include_new_deployment_phases() {
        let statuses = active_work_statuses();
        assert!(statuses.iter().any(|status| status == "pending"));
        assert!(statuses.iter().any(|status| status == "initial-setup"));
        assert!(statuses.iter().any(|status| status == "provisioning"));
    }

    #[test]
    fn active_work_statuses_include_deletion_phases() {
        let statuses = active_work_statuses();
        assert!(
            statuses.iter().any(|s| s == "delete-pending"),
            "delete-pending must be in active statuses"
        );
        assert!(
            statuses.iter().any(|s| s == "deleting"),
            "deleting must be in active statuses"
        );
    }

    #[test]
    fn active_work_statuses_exclude_terminal_and_failed() {
        let statuses = active_work_statuses();
        for excluded in [
            "running",
            "deleted",
            "initial-setup-failed",
            "provisioning-failed",
            "refresh-failed",
            "update-failed",
            "delete-failed",
        ] {
            assert!(
                !statuses.iter().any(|s| s == excluded),
                "{excluded} should NOT be in active_work_statuses"
            );
        }
    }

    #[test]
    fn retryable_failed_statuses_include_manual_retry_candidates() {
        let statuses = retryable_failed_statuses();
        for included in [
            "preflights-failed",
            "initial-setup-failed",
            "provisioning-failed",
            "refresh-failed",
            "update-failed",
            "delete-failed",
        ] {
            assert!(
                statuses.iter().any(|s| s == included),
                "{included} should be a retryable failed status"
            );
        }
    }

    #[cfg(feature = "sqlite")]
    mod credential_retry_tests {
        use super::*;
        use alien_core::Storage;
        use alien_error::Context;
        use alien_infra::{state_utils::StackResourceStateExt, LocalStorageController};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct Credentials {
            unavailable: AtomicBool,
            visits: AtomicUsize,
            error: AlienError,
            state_directory: String,
            /// When set, the management identity fails to resolve with this error.
            management_error: Mutex<Option<AlienError>>,
            management_visits: AtomicUsize,
        }

        #[async_trait]
        impl CredentialResolver for Credentials {
            async fn management_external_id(
                &self,
                _: &DeploymentRecord,
            ) -> Result<Option<alien_core::ManagementExternalId>, AlienError> {
                Ok(None)
            }

            async fn resolve(
                &self,
                _: &DeploymentRecord,
            ) -> Result<alien_core::ClientConfig, AlienError> {
                self.visits.fetch_add(1, Ordering::SeqCst);
                if self.unavailable.load(Ordering::SeqCst) {
                    Err(self.error.clone())
                } else {
                    Ok(alien_core::ClientConfig::Local {
                        state_directory: self.state_directory.clone(),
                    })
                }
            }

            async fn resolve_management_config(
                &self,
                _: Platform,
            ) -> Result<Option<alien_core::ManagementConfig>, AlienError> {
                self.management_visits.fetch_add(1, Ordering::SeqCst);
                match self.management_error.lock().unwrap().clone() {
                    Some(error) => Err(error),
                    None => Ok(None),
                }
            }
        }

        struct Fixture {
            manager: crate::server::AlienManager,
            db: Arc<SqliteDatabase>,
            credentials: Arc<Credentials>,
            id: String,
            _directory: TempDir,
        }

        impl Fixture {
            async fn new(status: DeploymentStatus, error: AlienError) -> Self {
                Self::new_for_platform(status, error, Platform::Local).await
            }

            async fn new_for_platform(
                status: DeploymentStatus,
                error: AlienError,
                platform: Platform,
            ) -> Self {
                Self::new_with_inputs(status, error, platform, Vec::new()).await
            }

            /// A fixture whose release stack declares `inputs`.
            async fn new_with_inputs(
                status: DeploymentStatus,
                error: AlienError,
                platform: Platform,
                inputs: Vec<alien_core::StackInputDefinition>,
            ) -> Self {
                let release_stack = {
                    let mut stack = Stack::new("test".to_string()).build();
                    stack.inputs = inputs;
                    stack
                };
                let directory = TempDir::new().unwrap();
                let db_path = directory.path().join("manager.db");
                let credentials = Arc::new(Credentials {
                    unavailable: AtomicBool::new(true),
                    visits: AtomicUsize::new(0),
                    error,
                    state_directory: directory.path().to_string_lossy().to_string(),
                    management_error: Mutex::new(None),
                    management_visits: AtomicUsize::new(0),
                });
                let manager = crate::server::AlienManager::builder(crate::config::ManagerConfig {
                    db_path: Some(db_path.clone()),
                    state_dir: Some(directory.path().to_path_buf()),
                    ..Default::default()
                })
                .credential_resolver(credentials.clone())
                .with_standalone_defaults(&crate::standalone_config::ManagerTomlConfig::default())
                .await
                .unwrap()
                .build()
                .await
                .unwrap();
                let db = Arc::new(
                    SqliteDatabase::new(db_path.to_str().unwrap())
                        .await
                        .unwrap(),
                );
                let caller = Subject::system();
                let release = manager
                    .release_store
                    .create_release(
                        &caller,
                        crate::traits::release_store::CreateReleaseParams {
                            project_id: "default".to_string(),
                            stacks: HashMap::from([(platform, release_stack.clone())]),
                            git_commit_sha: None,
                            git_commit_ref: None,
                            git_commit_message: None,
                            signed_stacks: Default::default(),
                            setup_templates: Default::default(),
                        },
                    )
                    .await
                    .unwrap();
                let deployment = manager
                    .deployment_store
                    .create_deployment(
                        &caller,
                        CreateDeploymentParams {
                            name: "credential-retry".to_string(),
                            deployment_group_id: "dg_test".to_string(),
                            platform,
                            deployment_protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
                            base_platform: None,
                            stack_settings: StackSettings {
                                deployment_model: alien_core::DeploymentModel::Push,
                                ..Default::default()
                            },
                            stack_state: Some(StackState::new(platform)),
                            environment_variables: None,
                            public_subdomain: None,
                            input_values: Default::default(),
                            setup_item: None,
                            deployment_token: None,
                        },
                    )
                    .await
                    .unwrap();
                db.execute(&format!(
                    "UPDATE deployments SET status = '{}', current_release_id = '{}', desired_release_id = '{}' WHERE id = '{}'",
                    deployment_status_str(status), release.id, release.id, deployment.id,
                )).await.unwrap();
                let metadata = serde_json::to_string(&alien_core::RuntimeMetadata {
                    prepared_stack: Some(release_stack),
                    ..Default::default()
                })
                .unwrap();
                db.execute(&format!(
                    "UPDATE deployments SET runtime_metadata = '{}'",
                    metadata.replace('\'', "''")
                ))
                .await
                .unwrap();
                db.execute("CREATE TABLE row_writes (n INTEGER)")
                    .await
                    .unwrap();
                db.execute("CREATE TRIGGER count_row_writes AFTER UPDATE ON deployments BEGIN INSERT INTO row_writes VALUES (1); END").await.unwrap();
                Self {
                    manager,
                    db,
                    credentials,
                    id: deployment.id,
                    _directory: directory,
                }
            }

            fn runner(&self) -> DeploymentLoop {
                DeploymentLoop::new(
                    self.manager.config.clone(),
                    self.manager.deployment_store.clone(),
                    self.manager.release_store.clone(),
                    self.credentials.clone(),
                    self.manager.server_bindings.clone(),
                    None,
                )
                .with_value_store(self.manager.values.clone())
            }

            async fn record(&self) -> DeploymentRecord {
                self.manager
                    .deployment_store
                    .get_deployment(&Subject::system(), &self.id)
                    .await
                    .unwrap()
                    .unwrap()
            }

            async fn process(&self, runner: &DeploymentLoop) {
                self.process_with(runner, |_| {}).await
            }

            /// Like `process`, with `change` applied to the record the loop receives.
            async fn process_with(
                &self,
                runner: &DeploymentLoop,
                change: impl FnOnce(&mut DeploymentRecord),
            ) {
                self.process_with_options(runner, change, None).await;
            }

            async fn process_with_options(
                &self,
                runner: &DeploymentLoop,
                change: impl FnOnce(&mut DeploymentRecord),
                options: Option<ProcessOptions>,
            ) {
                let acquired = self
                    .manager
                    .deployment_store
                    .acquire(
                        &Subject::system(),
                        "test-session",
                        &DeploymentFilter {
                            deployment_ids: Some(vec![self.id.clone()]),
                            statuses: Some(vec![self.record().await.status, "running".to_string()]),
                            ..Default::default()
                        },
                        1,
                    )
                    .await
                    .unwrap();
                assert_eq!(acquired.len(), 1);
                let mut item = acquired.into_iter().next().unwrap();
                // Some adapters synthesize record timestamps on every acquisition.
                // Only the deployment state itself is a durable clock for retries.
                item.deployment.created_at = Utc::now();
                item.deployment.updated_at = None;
                change(&mut item.deployment);
                runner
                    .process_deployment(
                        item.deployment,
                        item.execution_claim,
                        "test-session",
                        match options {
                            Some(options) => options,
                            None => ProcessOptions {
                                max_steps: 1,
                                require_heartbeats_enabled: matches!(
                                    self.record().await.status.as_str(),
                                    "running" | "refresh-failed" | "update-failed"
                                ),
                            },
                        },
                    )
                    .await;
            }

            async fn writes(&self) -> i64 {
                let conn = self.db.conn().lock().await;
                let mut rows = conn
                    .query("SELECT count(*) FROM row_writes", ())
                    .await
                    .unwrap();
                rows.next().await.unwrap().unwrap().get::<i64>(0).unwrap()
            }
        }

        fn transient_error() -> AlienError {
            AlienError::new(alien_gcp_clients::ErrorData::HttpResponseError {
                message: "External account token exchange failed with status 503".to_string(),
                url: "http://localhost/token".to_string(),
                http_status: 503,
                http_request_text: None,
                http_response_text: None,
            })
            .into_generic()
        }

        /// An Azure manager missing its management configuration, with working cloud credentials.
        fn without_azure_management(fixture: &Fixture) -> AlienError {
            let error = AlienError::new(GenericError {
                message: "[impersonation.azure] needs AZURE_MANAGEMENT_OIDC_ISSUER in the manager's environment".to_string(),
            });
            fixture
                .credentials
                .unavailable
                .store(false, Ordering::SeqCst);
            *fixture.credentials.management_error.lock().unwrap() = Some(error.clone());
            error
        }

        /// An update that can't render without the management identity ends failed with the
        /// cause saved, and the loop leaves it alone until someone retries.
        #[tokio::test]
        async fn an_unresolvable_management_identity_fails_the_update_with_its_cause() {
            let fixture = Fixture::new_for_platform(
                DeploymentStatus::UpdatePending,
                transient_error(),
                Platform::Azure,
            )
            .await;
            let cause = without_azure_management(&fixture);
            let runner = fixture.runner();

            runner.tick().await;
            let record = fixture.record().await;
            assert_eq!(record.status, "update-failed");
            assert!(!record.retry_requested);
            let saved: AlienError = serde_json::from_value(record.error.expect("saved error"))
                .expect("saved error decodes");
            assert_eq!(
                saved.message,
                format!(
                    "Failed to resolve the azure management identity for deployment {}",
                    fixture.id
                )
            );
            assert_eq!(saved.source.expect("resolver error").message, cause.message);
            assert_eq!(
                fixture.credentials.management_visits.load(Ordering::SeqCst),
                1
            );

            // Not re-picked: no lease writes, no further resolution.
            let writes = fixture.writes().await;
            for _ in 0..5 {
                runner.tick().await;
            }
            assert_eq!(fixture.writes().await, writes);
            assert_eq!(
                fixture.credentials.management_visits.load(Ordering::SeqCst),
                1
            );

            // A retry renders again, and fails again with the same saved cause.
            fixture
                .manager
                .deployment_store
                .set_retry_requested(&Subject::system(), &fixture.id)
                .await
                .unwrap();
            runner.tick().await;
            let record = fixture.record().await;
            assert_eq!(
                fixture.credentials.management_visits.load(Ordering::SeqCst),
                2
            );
            assert_eq!(record.status, "update-failed");
            assert!(!record.retry_requested);
            let saved: AlienError =
                serde_json::from_value(record.error.expect("saved error")).unwrap();
            assert_eq!(saved.source.expect("resolver error").message, cause.message);
        }

        /// A failed update whose machine list is refreshed on the heartbeat must keep the
        /// update's own error when something goes wrong before the refresh can start: no
        /// credentials, no management identity. Nothing is checkpointed, not even a credential
        /// retry window.
        #[tokio::test]
        async fn a_failed_update_keeps_its_error_when_the_membership_refresh_cannot_start() {
            for platform in [Platform::Local, Platform::Azure] {
                let fixture = Fixture::new_for_platform(
                    DeploymentStatus::UpdateFailed,
                    transient_error(),
                    platform,
                )
                .await;
                if platform == Platform::Azure {
                    without_azure_management(&fixture);
                }
                let original = serde_json::to_value(AlienError::new(GenericError {
                    message: "the update failed".to_string(),
                }))
                .unwrap();
                fixture
                    .db
                    .execute(&format!(
                        "UPDATE deployments SET error = '{}'",
                        original.to_string().replace('\'', "''")
                    ))
                    .await
                    .unwrap();
                let before = fixture.record().await;
                let writes = fixture.writes().await;
                let runner = fixture.runner();

                // The record the loop receives carries an open credential retry window, which a
                // checkpoint would write back.
                fixture
                    .process_with(&runner, |record| {
                        record.runtime_metadata.as_mut().unwrap().credential_retry =
                            Some(alien_core::CredentialRetry {
                                started_at: Utc::now(),
                                status: DeploymentStatus::UpdateFailed,
                            });
                    })
                    .await;

                let after = fixture.record().await;
                assert_eq!(after.status, "update-failed", "{platform:?}");
                assert_eq!(after.error, Some(original), "{platform:?}");
                assert!(
                    after.runtime_metadata.unwrap().credential_retry.is_none(),
                    "{platform:?}: no retry window may be written"
                );
                assert_eq!(after.updated_at, before.updated_at, "{platform:?}");
                assert!(
                    fixture.writes().await - writes <= 2,
                    "{platform:?}: only acquire and release may write"
                );
            }
        }

        /// The deployment loop can be handed a failed update with no retry waiting (a control
        /// plane gives any runtime acquire that claim). It does the same machine-list refresh
        /// as the heartbeat: credentials missing means nothing is written, and the update's
        /// own error stays.
        #[tokio::test]
        async fn the_deployment_loop_refreshes_a_failed_update_and_writes_nothing() {
            let fixture = Fixture::new(DeploymentStatus::UpdateFailed, transient_error()).await;
            let original = serde_json::to_value(AlienError::new(GenericError {
                message: "the update failed".to_string(),
            }))
            .unwrap();
            fixture
                .db
                .execute(&format!(
                    "UPDATE deployments SET error = '{}'",
                    original.to_string().replace('\'', "''")
                ))
                .await
                .unwrap();
            let before = fixture.record().await;
            let writes = fixture.writes().await;

            fixture
                .process_with_options(
                    &fixture.runner(),
                    |_| {},
                    Some(ProcessOptions::deployment_tick()),
                )
                .await;

            let after = fixture.record().await;
            assert_eq!(after.status, "update-failed");
            assert_eq!(after.error, Some(original));
            assert_eq!(after.updated_at, before.updated_at);
            assert!(
                fixture.writes().await - writes <= 2,
                "only acquire and release may write"
            );
        }

        fn config_naming_slots(
            slots: Vec<alien_core::ValueSlotRef>,
        ) -> alien_core::DeploymentConfig {
            let mut config = alien_core::DeploymentConfig::builder()
                .deployment_name("credential-retry".to_string())
                .stack_settings(Default::default())
                .input_values(Default::default())
                .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                    variables: Vec::new(),
                    hash: String::new(),
                    created_at: String::new(),
                })
                .allow_frozen_changes(false)
                .external_bindings(Default::default())
                .build();
            config.value_slots = slots;
            config
        }

        /// A value changed on the manager after the sender planned the step is never
        /// run: the update ends failed, saying which slot, without showing either value.
        #[tokio::test]
        async fn a_held_value_changed_after_planning_fails_the_update() {
            alien_deployment::set_ephemeral_secrets_digest_key();
            let fixture = Fixture::new(DeploymentStatus::UpdatePending, transient_error()).await;
            fixture
                .credentials
                .unavailable
                .store(false, Ordering::SeqCst);
            let store = fixture
                .manager
                .values
                .clone()
                .expect("standalone value store");
            let scope = crate::values::ValueScope::deployment(&fixture.id).unwrap();
            let slot: crate::values::ValueSlot = "env:API_TOKEN".parse().unwrap();
            let planned = store
                .put(
                    &scope,
                    &slot,
                    crate::values::ValueKind::Secret,
                    "first-s3cret-A".into(),
                )
                .await
                .unwrap();
            store
                .put(
                    &scope,
                    &slot,
                    crate::values::ValueKind::Secret,
                    "second-s3cret-B".into(),
                )
                .await
                .unwrap();
            let config = config_naming_slots(vec![alien_core::ValueSlotRef {
                slot: "env:API_TOKEN".to_string(),
                kind: alien_core::EnvironmentVariableType::Secret,
                digest: planned.digest,
                env_name: None,
                targets: None,
            }]);

            fixture
                .process_with(&fixture.runner(), |record| {
                    record.deployment_config = Some(config)
                })
                .await;

            let record = fixture.record().await;
            assert_eq!(record.status, "update-failed");
            let saved: AlienError =
                serde_json::from_value(record.error.expect("saved error")).unwrap();
            assert_eq!(saved.code, "DEPLOYMENT_VALUES_CHANGED");
            assert!(saved.message.contains("env:API_TOKEN"), "{}", saved.message);
            let saved_text = serde_json::to_string(&saved).unwrap();
            assert!(!saved_text.contains("s3cret"), "{saved_text}");
        }

        /// A failed update whose machine list is refreshed keeps the update's own error when a
        /// held value changed after planning: the refresh does not start, and nothing is saved.
        #[tokio::test]
        async fn a_failed_update_keeps_its_error_when_a_held_value_cannot_be_loaded() {
            alien_deployment::set_ephemeral_secrets_digest_key();
            let fixture = Fixture::new(DeploymentStatus::UpdateFailed, transient_error()).await;
            fixture
                .credentials
                .unavailable
                .store(false, Ordering::SeqCst);
            let original = serde_json::to_value(AlienError::new(GenericError {
                message: "the update failed".to_string(),
            }))
            .unwrap();
            fixture
                .db
                .execute(&format!(
                    "UPDATE deployments SET error = '{}'",
                    original.to_string().replace('\'', "''")
                ))
                .await
                .unwrap();
            let store = fixture
                .manager
                .values
                .clone()
                .expect("standalone value store");
            let scope = crate::values::ValueScope::deployment(&fixture.id).unwrap();
            let slot: crate::values::ValueSlot = "env:API_TOKEN".parse().unwrap();
            let planned = store
                .put(
                    &scope,
                    &slot,
                    crate::values::ValueKind::Secret,
                    "first".into(),
                )
                .await
                .unwrap();
            store
                .put(
                    &scope,
                    &slot,
                    crate::values::ValueKind::Secret,
                    "second".into(),
                )
                .await
                .unwrap();
            let config = config_naming_slots(vec![alien_core::ValueSlotRef {
                slot: "env:API_TOKEN".to_string(),
                kind: alien_core::EnvironmentVariableType::Secret,
                digest: planned.digest,
                env_name: None,
                targets: None,
            }]);
            let before = fixture.record().await;

            fixture
                .process_with(&fixture.runner(), |record| {
                    record.deployment_config = Some(config)
                })
                .await;

            let after = fixture.record().await;
            assert_eq!(after.status, "update-failed");
            assert_eq!(after.error, Some(original));
            assert_eq!(after.updated_at, before.updated_at);
        }

        /// A held value that still matches its digest does not stop the step.
        #[tokio::test]
        async fn a_held_value_that_matches_its_digest_does_not_stop_the_update() {
            alien_deployment::set_ephemeral_secrets_digest_key();
            let fixture = Fixture::new(DeploymentStatus::UpdatePending, transient_error()).await;
            fixture
                .credentials
                .unavailable
                .store(false, Ordering::SeqCst);
            let store = fixture
                .manager
                .values
                .clone()
                .expect("standalone value store");
            let scope = crate::values::ValueScope::deployment(&fixture.id).unwrap();
            let planned = store
                .put(
                    &scope,
                    &"env:API_TOKEN".parse().unwrap(),
                    crate::values::ValueKind::Secret,
                    "s3cret".into(),
                )
                .await
                .unwrap();
            let config = config_naming_slots(vec![alien_core::ValueSlotRef {
                slot: "env:API_TOKEN".to_string(),
                kind: alien_core::EnvironmentVariableType::Secret,
                digest: planned.digest,
                env_name: None,
                targets: None,
            }]);

            fixture
                .process_with(&fixture.runner(), |record| {
                    record.deployment_config = Some(config)
                })
                .await;

            let record = fixture.record().await;
            assert_ne!(record.status, "update-failed", "{:?}", record.error);
            assert!(record.error.is_none(), "{:?}", record.error);
        }

        fn generated_signing_key(length: u32) -> alien_core::StackInputDefinition {
            alien_core::StackInputDefinition {
                id: "signingKey".to_string(),
                kind: alien_core::StackInputKind::Secret,
                when: None,
                provided_by: vec![alien_core::StackInputProvider::Developer],
                required: true,
                label: "Signing key".to_string(),
                description: "Key the service signs internal tokens with.".to_string(),
                placeholder: None,
                default: None,
                platforms: None,
                validation: None,
                generate: Some(alien_core::StackInputGenerate { length }),
                env: vec![],
            }
        }

        /// The first step generates a secret input on the manager and keeps it there:
        /// nothing the control plane stores holds the value, and a later step reuses it.
        #[tokio::test]
        async fn a_generated_secret_input_is_made_once_and_stays_on_the_manager() {
            alien_deployment::set_ephemeral_secrets_digest_key();
            let fixture = Fixture::new_with_inputs(
                DeploymentStatus::UpdatePending,
                transient_error(),
                Platform::Local,
                vec![generated_signing_key(48)],
            )
            .await;
            fixture
                .credentials
                .unavailable
                .store(false, Ordering::SeqCst);
            let store = fixture
                .manager
                .values
                .clone()
                .expect("standalone value store");
            let scope = crate::values::ValueScope::deployment(&fixture.id).unwrap();
            let slot: crate::values::ValueSlot = "input:signingKey".parse().unwrap();
            assert!(store.get(&scope, &slot).await.unwrap().is_none());

            fixture.process(&fixture.runner()).await;

            let first = store
                .get(&scope, &slot)
                .await
                .unwrap()
                .expect("the first step generates the input");
            assert_eq!(first.kind, crate::values::ValueKind::Secret);
            let value: String =
                serde_json::from_str(&first.value).expect("stored as a JSON string");
            assert_eq!(value.len(), 48);
            assert!(value.bytes().all(|byte| byte.is_ascii_alphanumeric()));
            let record = fixture.record().await;
            assert_ne!(record.status, "update-failed", "{:?}", record.error);
            let control_plane_view = serde_json::to_string(&record).unwrap();
            assert!(
                !control_plane_view.contains(&value),
                "the deployment record the control plane keeps holds the value"
            );

            fixture.process(&fixture.runner()).await;

            let second = store.get(&scope, &slot).await.unwrap().unwrap();
            assert_eq!(second.value, first.value, "a later step keeps the value");
            assert_eq!(second.updated_at, first.updated_at);
            let control_plane_view = serde_json::to_string(&fixture.record().await).unwrap();
            assert!(!control_plane_view.contains(&value));
        }

        /// Deletion removes what is installed and never renders setup, so it needs no
        /// management identity.
        #[tokio::test]
        async fn an_azure_deployment_deletes_without_its_management_identity() {
            let fixture = Fixture::new_for_platform(
                DeploymentStatus::DeletePending,
                transient_error(),
                Platform::Azure,
            )
            .await;
            without_azure_management(&fixture);

            fixture.runner().tick().await;

            assert!(
                fixture
                    .manager
                    .deployment_store
                    .get_deployment(&Subject::system(), &fixture.id)
                    .await
                    .unwrap()
                    .is_none(),
                "the deleted deployment's record is removed"
            );
            assert_eq!(
                fixture.credentials.management_visits.load(Ordering::SeqCst),
                0
            );
        }

        #[tokio::test]
        async fn unsupported_exclusions_preserve_batches_without_reacquiring_deferred_work() {
            for status in [
                DeploymentStatus::UpdatePending,
                DeploymentStatus::Provisioning,
            ] {
                let fixture = Fixture::new(status, transient_error()).await;
                let record = fixture.record().await;
                let records = Arc::new(Mutex::new(
                    (0..8)
                        .map(|index| {
                            let mut record = record.clone();
                            record.id = format!("candidate-{index}");
                            (record.id.clone(), record)
                        })
                        .collect::<HashMap<_, _>>(),
                ));
                let mut store = crate::traits::deployment_store::MockDeploymentStore::new();
                store
                    .expect_supports_acquire_exclusions()
                    .return_const(false);
                let available = records.clone();
                store
                    .expect_acquire()
                    .times(2)
                    .returning(move |_, _, filter, limit| {
                        assert!(filter.excluded_deployment_ids.is_empty());
                        Ok(available
                            .lock()
                            .unwrap()
                            .values()
                            .filter(|record| {
                                filter
                                    .deployment_ids
                                    .as_ref()
                                    .is_none_or(|ids| ids.contains(&record.id))
                            })
                            .take(limit as usize)
                            .map(
                                |record| crate::traits::deployment_store::AcquiredDeployment {
                                    deployment: record.clone(),
                                    execution_claim: None,
                                },
                            )
                            .collect())
                    });
                let listed = records.clone();
                store
                    .expect_list_deployment_ids()
                    .times(1)
                    .returning(move |_, _| Ok(listed.lock().unwrap().keys().cloned().collect()));
                let saved = records.clone();
                store.expect_reconcile().times(8).returning(move |_, data| {
                    let mut records = saved.lock().unwrap();
                    let record = records.get_mut(&data.deployment_id).unwrap();
                    record.runtime_metadata = data.state.runtime_metadata;
                    Ok(crate::traits::deployment_store::ReconcileOutcome {
                        record: record.clone(),
                        target_operations_bundle_set: None,
                        target_dynamic_containers: None,
                        target_operator_image: None,
                    })
                });
                store
                    .expect_get_deployment()
                    .returning(move |_, id| Ok(records.lock().unwrap().get(id).cloned()));
                store
                    .expect_release()
                    .times(8)
                    .returning(|_, _, _, _| Ok(()));
                let store = Arc::new(store);
                let mut runner = fixture.runner();
                runner.deployment_store = store.clone();
                runner.tick().await;
                assert_eq!(fixture.credentials.visits.load(Ordering::SeqCst), 8);
            }
        }

        fn defer_pending(runner: &DeploymentLoop) {
            runner.deferred.lock().unwrap().insert(
                "deferred-pending".to_string(),
                super::super::DeferredDeployment {
                    status: DeploymentStatus::Pending,
                    updated_at: None,
                    retry_requested: false,
                    recheck_after: Utc::now() + chrono::Duration::minutes(5),
                },
            );
        }

        /// A store that decodes whole records fails its list when one record holds stack
        /// state the current types reject. The candidate snapshot needs only IDs, so the
        /// other candidates must still be acquired and processed.
        #[tokio::test]
        async fn undecodable_candidate_does_not_stop_other_deployments() {
            let fixture = Fixture::new(DeploymentStatus::UpdatePending, transient_error()).await;
            let good = fixture.record().await;
            let good_id = good.id.clone();
            let mut store = crate::traits::deployment_store::MockDeploymentStore::new();
            store
                .expect_supports_acquire_exclusions()
                .return_const(false);
            store.expect_list_deployments().returning(|_, _| {
                Err(AlienError::new(alien_error::GenericError {
                    message: "JSON deserialize failed: unknown field `ingress`".to_string(),
                }))
            });
            let listed = vec![
                "deferred-pending".to_string(),
                "undecodable".to_string(),
                good_id.clone(),
            ];
            store
                .expect_list_deployment_ids()
                .times(1)
                .returning(move |_, _| Ok(listed.clone()));
            let acquirable = Mutex::new(Some(good.clone()));
            store.expect_acquire().returning(move |_, _, filter, _| {
                let ids = filter
                    .deployment_ids
                    .as_ref()
                    .expect("acquisition is narrowed to the candidate snapshot");
                assert!(!ids.contains(&"deferred-pending".to_string()));
                // A store releases a record it cannot decode instead of returning it, so only
                // the decodable candidate comes back, once.
                Ok(acquirable
                    .lock()
                    .unwrap()
                    .take()
                    .filter(|record| ids.contains(&record.id))
                    .map(
                        |record| crate::traits::deployment_store::AcquiredDeployment {
                            deployment: record,
                            execution_claim: None,
                        },
                    )
                    .into_iter()
                    .collect())
            });
            let saved = Arc::new(Mutex::new(good));
            let reconciled = saved.clone();
            store.expect_reconcile().times(1).returning(move |_, data| {
                let mut record = reconciled.lock().unwrap();
                assert_eq!(data.deployment_id, record.id);
                record.runtime_metadata = data.state.runtime_metadata;
                Ok(crate::traits::deployment_store::ReconcileOutcome {
                    record: record.clone(),
                    target_operations_bundle_set: None,
                    target_dynamic_containers: None,
                    target_operator_image: None,
                })
            });
            // The deferred deployment is unchanged, so it stays in backoff.
            store.expect_get_deployment().returning(move |_, id| {
                let mut record = saved.lock().unwrap().clone();
                if id == "deferred-pending" {
                    record.id = id.to_string();
                    record.status = "pending".to_string();
                    record.updated_at = None;
                    record.retry_requested = false;
                }
                Ok(Some(record).filter(|record| record.id == id))
            });
            store
                .expect_release()
                .times(1)
                .returning(|_, _, _, _| Ok(()));
            let mut runner = fixture.runner();
            runner.deployment_store = Arc::new(store);
            defer_pending(&runner);

            runner.tick().await;

            assert_eq!(
                fixture.credentials.visits.load(Ordering::SeqCst),
                1,
                "the decodable candidate is processed"
            );
        }

        #[tokio::test]
        async fn unrelated_backoff_does_not_snapshot_unsupported_deployment_candidates() {
            let fixture = Fixture::new(DeploymentStatus::UpdatePending, transient_error()).await;
            let mut runner = fixture.runner();
            defer_pending(&runner);
            let mut store = crate::traits::deployment_store::MockDeploymentStore::new();
            store
                .expect_supports_acquire_exclusions()
                .return_const(false);
            store.expect_list_deployments().times(0);
            runner.deployment_store = Arc::new(store);
            let mut filter = DeploymentFilter {
                statuses: Some(vec!["update-pending".to_string()]),
                ..Default::default()
            };
            assert!(runner
                .exclude_deferred(&Subject::system(), &mut filter, true)
                .await
                .unwrap());
            assert!(filter.deployment_ids.is_none());
        }

        #[tokio::test]
        async fn unsupported_heartbeats_reach_all_candidates_beyond_the_listing_cap() {
            let fixture = Fixture::new(DeploymentStatus::Running, transient_error()).await;
            let record = fixture.record().await;
            let records = Arc::new(Mutex::new(
                (0..150)
                    .map(|index| {
                        let mut record = record.clone();
                        record.id = format!("candidate-{index:03}");
                        (record.id.clone(), record)
                    })
                    .collect::<std::collections::BTreeMap<_, _>>(),
            ));
            let queue = Arc::new(Mutex::new(
                records.lock().unwrap().keys().cloned().collect::<Vec<_>>(),
            ));
            let listed_count = Arc::new(AtomicUsize::new(0));
            let released = Arc::new(Mutex::new(std::collections::HashSet::new()));
            let mut store = crate::traits::deployment_store::MockDeploymentStore::new();
            store
                .expect_supports_acquire_exclusions()
                .return_const(false);
            let available = records.clone();
            store
                .expect_acquire()
                .returning(move |_, _, filter, limit| {
                    let mut queue = queue.lock().unwrap();
                    let ids: Vec<_> = queue
                        .iter()
                        .filter(|id| {
                            filter
                                .deployment_ids
                                .as_ref()
                                .is_none_or(|ids| ids.contains(id))
                        })
                        .take(limit as usize)
                        .cloned()
                        .collect();
                    queue.retain(|id| !ids.contains(id));
                    let available = available.lock().unwrap();
                    Ok(ids
                        .into_iter()
                        .map(|id| crate::traits::deployment_store::AcquiredDeployment {
                            deployment: available[&id].clone(),
                            execution_claim: None,
                        })
                        .collect())
                });
            let listed = records.clone();
            let calls = listed_count.clone();
            store.expect_list_deployments().returning(move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(listed.lock().unwrap().values().take(100).cloned().collect())
            });
            let saved = records.clone();
            store.expect_reconcile().returning(move |_, data| {
                let mut records = saved.lock().unwrap();
                let record = records.get_mut(&data.deployment_id).unwrap();
                record.runtime_metadata = data.state.runtime_metadata;
                Ok(crate::traits::deployment_store::ReconcileOutcome {
                    record: record.clone(),
                    target_operations_bundle_set: None,
                    target_dynamic_containers: None,
                    target_operator_image: None,
                })
            });
            store
                .expect_get_deployment()
                .returning(move |_, id| Ok(records.lock().unwrap().get(id).cloned()));
            let completed = released.clone();
            store.expect_release().returning(move |_, id, _, _| {
                completed.lock().unwrap().insert(id.to_string());
                Ok(())
            });
            let store = Arc::new(store);
            let mut runner = fixture.runner();
            runner.deployment_store = store.clone();
            // A CLI-owned pending deployment parked by the deployment loop must
            // not make heartbeats enumerate a capped list of running deployments.
            defer_pending(&runner);
            let heartbeat = crate::loops::heartbeat::HeartbeatLoop::new(
                fixture.manager.config.clone(),
                store,
                Arc::new(runner),
            );
            heartbeat.tick().await;
            assert_eq!(
                released.lock().unwrap().len(),
                100,
                "preserve the existing per-tick budget"
            );
            heartbeat.tick().await;
            assert_eq!(
                released.lock().unwrap().len(),
                150,
                "newer candidates must also receive heartbeats"
            );
            assert_eq!(fixture.credentials.visits.load(Ordering::SeqCst), 150);
            assert_eq!(
                listed_count.load(Ordering::SeqCst),
                0,
                "unsupported heartbeat stores retain direct acquisition"
            );
        }

        /// The management role of `stack_state_with_remote_management_outputs`, with a worker
        /// whose delete failed and one already deleted.
        fn stack_left_by_a_failed_delete() -> StackState {
            let mut stack = stack_state_with_remote_management_outputs(true);
            stack
                .resources
                .get_mut("remote-stack-management")
                .expect("the management resource")
                .lifecycle = Some(ResourceLifecycle::Frozen);
            for (id, status) in [
                ("api", ResourceStatus::DeleteFailed),
                ("gone", ResourceStatus::Deleted),
            ] {
                let worker = Worker::new(id.to_string())
                    .code(WorkerCode::Image {
                        image: "api:1".to_string(),
                    })
                    .permissions("execution".to_string())
                    .build();
                stack.resources.insert(
                    id.to_string(),
                    StackResourceState::builder()
                        .resource_type("worker".to_string())
                        .status(status)
                        .lifecycle(ResourceLifecycle::Live)
                        .config(Resource::new(worker))
                        .dependencies(Vec::new())
                        .build(),
                );
            }
            stack
        }

        /// STS text that names the manager's own principal.
        const PRINCIPAL: &str =
            "User: arn:aws:sts::111111111111:assumed-role/manager/session is not authorized";

        /// `error` with `key` set to `value` in the context of each layer whose code is `code`.
        fn rewritten(mut error: AlienError, code: &str, key: &str, value: &str) -> AlienError {
            let mut layer = Some(&mut error);
            while let Some(current) = layer {
                if current.code == code {
                    current
                        .context
                        .as_mut()
                        .and_then(serde_json::Value::as_object_mut)
                        .expect("the layer has a context")
                        .insert(key.to_string(), value.into());
                }
                layer = current.source.as_deref_mut();
            }
            error
        }

        /// The error the manager's credential resolution returns when STS answers AssumeRole on
        /// the deployment's management role with `status`, the AWS error `code` and `message`,
        /// through the resolver the manager uses.
        async fn management_role_assumption_failure(
            stack: &StackState,
            status: u16,
            code: &str,
            message: &str,
        ) -> AlienError {
            let server = httpmock::MockServer::start_async().await;
            let sts = server
                .mock_async(|when, then| {
                    when.method(httpmock::Method::POST);
                    then.status(status).body(format!(
                        "<ErrorResponse><Error><Type>Sender</Type><Code>{code}</Code>\
                         <Message>{message}</Message></Error></ErrorResponse>"
                    ));
                })
                .await;
            let base = alien_core::ClientConfig::Aws(Box::new(alien_core::AwsClientConfig {
                account_id: "111111111111".to_string(),
                region: "us-east-1".to_string(),
                credentials: alien_core::AwsCredentials::AccessKeys {
                    access_key_id: "AKIDEXAMPLE".to_string(),
                    secret_access_key: "secret".to_string(),
                    session_token: None,
                },
                service_overrides: Some(alien_core::AwsServiceOverrides {
                    endpoints: HashMap::from([("sts".to_string(), server.base_url())]),
                }),
            }));
            let error = alien_infra::RemoteAccessResolver::new(HashMap::new())
                .resolve(base, stack, None, None)
                .await
                .context(ErrorData::RemoteCredentialHandoffFailed {
                    deployment_id: "dep_test".to_string(),
                    platform: Platform::Aws,
                })
                .unwrap_err()
                .into_generic();
            // The AWS client retries a transient answer itself before giving up.
            assert!(sts.hits_async().await > 0, "STS was asked");
            crate::providers::credential_errors::classify_credential_error(error)
        }

        /// A delete that AWS no longer lets assume the management role, as when the setup was
        /// removed before the delete finished, fails saying so: the role, what may be left and
        /// the command that removes the record. Other phases, transient answers, and failures
        /// that are not the account refusing this role keep the credential error.
        #[tokio::test]
        async fn a_delete_refused_the_management_role_says_what_is_left() {
            let stack = stack_left_by_a_failed_delete();
            let denied =
                management_role_assumption_failure(&stack, 403, "AccessDenied", PRINCIPAL).await;
            assert!(!denied.retryable, "a denied AssumeRole is permanent");
            let unavailable = management_role_assumption_failure(
                &stack,
                503,
                "ServiceUnavailable",
                "Service unavailable",
            )
            .await;
            let throttled =
                management_role_assumption_failure(&stack, 400, "Throttling", "Rate exceeded")
                    .await;
            for transient in [&unavailable, &throttled] {
                assert!(transient.retryable, "{transient:?}");
            }
            // Permanent, but not the account refusing the role: a malformed request, and STS
            // rejecting the manager's own credentials.
            let invalid =
                management_role_assumption_failure(&stack, 400, "ValidationError", PRINCIPAL).await;
            let own_credentials =
                management_role_assumption_failure(&stack, 403, "InvalidClientTokenId", PRINCIPAL)
                    .await;
            for permanent in [&invalid, &own_credentials] {
                assert!(!permanent.retryable, "{permanent:?}");
            }
            // A refusal of another role, and a refusal that is not the role assumption.
            let other_role = rewritten(
                denied.clone(),
                "REMOTE_ACCESS_DENIED",
                "resource_name",
                "arn:aws:iam::123456789012:role/other",
            );
            let not_assuming =
                rewritten(denied.clone(), "AUTHENTICATION_FAILED", "method", "other");
            for (error, status, retry_requested, failed_status, code, keeps_raw_answer) in [
                (
                    &denied,
                    DeploymentStatus::DeletePending,
                    false,
                    "delete-failed",
                    "DELETE_ACCESS_LOST",
                    false,
                ),
                (
                    &denied,
                    DeploymentStatus::DeleteFailed,
                    true,
                    "delete-failed",
                    "DELETE_ACCESS_LOST",
                    false,
                ),
                (
                    &denied,
                    DeploymentStatus::UpdatePending,
                    false,
                    "update-failed",
                    "REMOTE_CREDENTIAL_HANDOFF_FAILED",
                    false,
                ),
                (
                    &unavailable,
                    DeploymentStatus::DeleteFailed,
                    true,
                    "delete-failed",
                    "REMOTE_CREDENTIAL_HANDOFF_FAILED",
                    false,
                ),
                (
                    &throttled,
                    DeploymentStatus::DeleteFailed,
                    true,
                    "delete-failed",
                    "REMOTE_CREDENTIAL_HANDOFF_FAILED",
                    false,
                ),
                // An unrecognized STS code keeps STS's message and body, for diagnosis.
                (
                    &invalid,
                    DeploymentStatus::DeleteFailed,
                    true,
                    "delete-failed",
                    "REMOTE_CREDENTIAL_HANDOFF_FAILED",
                    true,
                ),
                (
                    &own_credentials,
                    DeploymentStatus::DeletePending,
                    false,
                    "delete-failed",
                    "REMOTE_CREDENTIAL_HANDOFF_FAILED",
                    false,
                ),
                (
                    &other_role,
                    DeploymentStatus::DeletePending,
                    false,
                    "delete-failed",
                    "REMOTE_CREDENTIAL_HANDOFF_FAILED",
                    false,
                ),
                (
                    &not_assuming,
                    DeploymentStatus::DeletePending,
                    false,
                    "delete-failed",
                    "REMOTE_CREDENTIAL_HANDOFF_FAILED",
                    false,
                ),
            ] {
                let fixture = Fixture::new_for_platform(status, error.clone(), Platform::Aws).await;
                let encoded = serde_json::to_string(&stack).unwrap().replace('\'', "''");
                fixture
                    .db
                    .execute(&format!(
                        "UPDATE deployments SET stack_state = '{encoded}', retry_requested = {}",
                        i32::from(retry_requested)
                    ))
                    .await
                    .unwrap();

                fixture.process(&fixture.runner()).await;

                let record = fixture.record().await;
                assert_eq!(record.status, failed_status, "{status:?}");
                assert!(!record.retry_requested, "{status:?}");
                let saved = record.error.expect("saved error");
                // STS's raw answer names the manager's own principal.
                assert_eq!(
                    saved.to_string().contains("assumed-role"),
                    keeps_raw_answer,
                    "{status:?}: {saved}"
                );
                let saved: AlienError = serde_json::from_value(saved).expect("saved error decodes");
                assert_eq!(saved.code, code, "{status:?}: {saved:?}");
                if code != "DELETE_ACCESS_LOST" {
                    continue;
                }
                assert!(!saved.retryable);
                assert_eq!(
                    saved.message,
                    format!(
                        "Cannot finish deleting the deployment: the cloud account refuses to let \
                         Alien assume the management role \
                         'arn:aws:iam::123456789012:role/test-management'. This usually means \
                         the installation's setup was removed before the delete finished. If \
                         the setup is still installed, rerun it and retry the delete. Otherwise \
                         these resources may be left in the cloud account: 'api' (worker) (look \
                         for cloud objects named with the prefix 'test'). Leave in place what \
                         the deletion policy keeps: nothing. Delete the rest there, then run \
                         `alien deployments delete {} --force <deployment-name>` to remove the \
                         deployment's record",
                        fixture.id
                    )
                );
                assert_eq!(
                    saved.source.expect("the credential error is kept").code,
                    "REMOTE_CREDENTIAL_HANDOFF_FAILED"
                );
            }
        }

        #[tokio::test]
        async fn first_gcp_provisioning_waits_for_target_iam_but_other_phases_fail_fast() {
            let error = gcp_target_iam_denial().await;
            for (status, installed) in [
                (DeploymentStatus::Provisioning, false),
                (DeploymentStatus::Provisioning, true),
                (DeploymentStatus::UpdatePending, false),
                (DeploymentStatus::Running, true),
            ] {
                let fixture = Fixture::new_for_platform(status, error.clone(), Platform::Gcp).await;
                let stack = gcp_stack_with_target_identity();
                let encoded = serde_json::to_string(&stack).unwrap().replace('\'', "''");
                fixture
                    .db
                    .execute(&format!(
                        "UPDATE deployments SET stack_state = '{encoded}'{}",
                        if installed {
                            ""
                        } else {
                            ", current_release_id = NULL"
                        }
                    ))
                    .await
                    .unwrap();
                fixture.process(&fixture.runner()).await;
                if status == DeploymentStatus::Provisioning && !installed {
                    assert_eq!(fixture.record().await.status, "provisioning");
                    for minutes in [8, 11] {
                        let mut metadata = fixture.record().await.runtime_metadata.unwrap();
                        metadata.credential_retry.as_mut().unwrap().started_at =
                            Utc::now() - chrono::Duration::minutes(minutes);
                        let encoded = serde_json::to_string(&metadata)
                            .unwrap()
                            .replace('\'', "''");
                        fixture
                            .db
                            .execute(&format!(
                                "UPDATE deployments SET runtime_metadata = '{encoded}'"
                            ))
                            .await
                            .unwrap();
                        fixture.process(&fixture.runner()).await;
                        assert_eq!(
                            fixture.record().await.status,
                            if minutes == 8 {
                                "provisioning"
                            } else {
                                "provisioning-failed"
                            }
                        );
                    }
                } else {
                    assert!(parse_status(&fixture.record().await.status).is_failed());
                }
                assert_eq!(
                    fixture.record().await.error.unwrap(),
                    serde_json::to_value(&error).unwrap()
                );
            }
        }

        #[tokio::test]
        async fn azure_token_endpoint_failures_reach_the_real_loop() {
            use alien_azure_clients::AzureClientConfigExt;
            let server = httpmock::MockServer::start_async().await;
            let mut config = alien_core::AzureClientConfig {
                subscription_id: "synthetic-subscription".to_string(),
                tenant_id: "synthetic-tenant".to_string(),
                region: None,
                service_overrides: None,
                credentials: alien_core::AzureCredentials::ManagedIdentity {
                    client_id: "synthetic-client".to_string(),
                    identity_endpoint: server.url("/token"),
                    identity_header: "synthetic-header".to_string(),
                },
            };
            for (status, retryable) in [
                (400, false),
                (401, false),
                (403, false),
                (429, true),
                (503, true),
                (0, true),
            ] {
                let response = server
                    .mock_async(|when, then| {
                        when.method(httpmock::Method::GET).path("/token");
                        then.status(if status == 0 { 503 } else { status })
                            .json_body(serde_json::json!({"error": "synthetic rejection"}));
                    })
                    .await;
                if status == 0 {
                    config.credentials = alien_core::AzureCredentials::ManagedIdentity {
                        client_id: "synthetic-client".to_string(),
                        identity_endpoint: "http://127.0.0.1:0/token".to_string(),
                        identity_header: "synthetic-header".to_string(),
                    };
                }
                let error = config.get_bearer_token().await.unwrap_err().into_generic();
                assert_eq!(error.code, "AUTHENTICATION_ERROR");
                let fixture = Fixture::new_for_platform(
                    DeploymentStatus::UpdatePending,
                    error.clone(),
                    Platform::Azure,
                )
                .await;
                fixture.process(&fixture.runner()).await;
                let record = fixture.record().await;
                assert_eq!(
                    record.status,
                    if retryable {
                        "update-pending"
                    } else {
                        "update-failed"
                    },
                    "HTTP {status}: {error}"
                );
                assert_eq!(
                    record.runtime_metadata.unwrap().credential_retry.is_some(),
                    retryable
                );
                if status != 0 {
                    response.assert_hits_async(1).await;
                }
                response.delete_async().await;
            }
        }

        /// A control plane ends a heartbeat's execution claim on the first
        /// checkpoint that settles it (Running or RefreshFailed) and refuses any
        /// later checkpoint under that claim. Recovering from a credential retry
        /// must therefore persist the cleared window in that one checkpoint.
        #[tokio::test]
        async fn credential_recovery_checkpoints_a_heartbeat_claim_once() {
            for (status, options, steps) in [
                (
                    DeploymentStatus::Running,
                    ProcessOptions::heartbeat_tick(),
                    true,
                ),
                (
                    DeploymentStatus::RefreshFailed,
                    ProcessOptions::heartbeat_tick(),
                    true,
                ),
                (
                    DeploymentStatus::Running,
                    ProcessOptions::deployment_tick(),
                    false,
                ),
            ] {
                let fixture = Fixture::new(status, transient_error()).await;
                fixture
                    .credentials
                    .unavailable
                    .store(false, Ordering::SeqCst);
                let mut record = fixture.record().await;
                record.runtime_metadata.as_mut().unwrap().credential_retry =
                    Some(alien_core::CredentialRetry {
                        started_at: Utc::now() - chrono::Duration::minutes(1),
                        status,
                    });
                let claim = crate::traits::deployment_store::ExecutionClaim {
                    operation_id: "operation_test".to_string(),
                    attempt_id: "attempt_test".to_string(),
                };
                let accepted = Arc::new(Mutex::new(Vec::<
                    crate::traits::deployment_store::ReconcileData,
                >::new()));
                let refused = Arc::new(AtomicUsize::new(0));
                let claim_live = Arc::new(AtomicBool::new(true));
                let mut store = crate::traits::deployment_store::MockDeploymentStore::new();
                let returned = record.clone();
                let (saved, rejected, live) =
                    (accepted.clone(), refused.clone(), claim_live.clone());
                store.expect_reconcile().returning(move |_, data| {
                    assert_eq!(
                        data.execution_claim
                            .as_ref()
                            .map(|claim| claim.attempt_id.as_str()),
                        Some("attempt_test")
                    );
                    if !live.load(Ordering::SeqCst) {
                        rejected.fetch_add(1, Ordering::SeqCst);
                        let mut error = AlienError::new(alien_error::GenericError {
                            message: "The execution attempt is no longer live.".to_string(),
                        });
                        error.code = "DEPLOYMENT_UPDATE_CLAIM_LOST".to_string();
                        error.retryable = false;
                        return Err(error);
                    }
                    if matches!(
                        data.state.status,
                        DeploymentStatus::Running | DeploymentStatus::RefreshFailed
                    ) {
                        live.store(false, Ordering::SeqCst);
                    }
                    let mut record = returned.clone();
                    record.status = deployment_status_str(data.state.status).to_string();
                    record.runtime_metadata = data.state.runtime_metadata.clone();
                    saved.lock().unwrap().push(data);
                    Ok(crate::traits::deployment_store::ReconcileOutcome {
                        record,
                        target_operations_bundle_set: None,
                        target_dynamic_containers: None,
                        target_operator_image: None,
                    })
                });
                let mut runner = fixture.runner();
                runner.deployment_store = Arc::new(store);

                let result = runner
                    .process_deployment_inner(record, Some(claim), "test-session", options)
                    .await;

                assert!(
                    result.is_ok(),
                    "{status:?} recovery failed: {:?}",
                    result.err()
                );
                assert_eq!(
                    refused.load(Ordering::SeqCst),
                    0,
                    "{status:?}: a checkpoint reused a claim the control plane had ended"
                );
                let accepted = accepted.lock().unwrap();
                assert_eq!(accepted.len(), 1, "{status:?}: one checkpoint per claim");
                let checkpoint = &accepted[0];
                assert!(checkpoint
                    .state
                    .runtime_metadata
                    .as_ref()
                    .unwrap()
                    .credential_retry
                    .is_none());
                assert_eq!(
                    checkpoint.update_heartbeat, steps,
                    "{status:?}: the checkpoint must be the step's own when a step runs"
                );
                assert!(
                    !claim_live.load(Ordering::SeqCst),
                    "{status:?}: the single checkpoint must settle the claim"
                );
            }
        }

        #[tokio::test]
        async fn credential_checkpoints_preserve_distinct_release_stacks() {
            for retryable in [true, false] {
                let error = if retryable {
                    transient_error()
                } else {
                    AlienError::new(alien_error::GenericError {
                        message: "missing credentials".to_string(),
                    })
                };
                let fixture = Fixture::new(DeploymentStatus::UpdatePending, error).await;
                let mut record = fixture.record().await;
                let installed = stack_with_workers(&["installed"]);
                let target = stack_with_workers(&["replacement"]);
                record.supplied_stacks = Some(SuppliedStacks {
                    current: Some(installed.clone()),
                    desired: Some(target.clone()),
                });
                record.current_release_id = Some("old-release".to_string());
                record.desired_release_id = Some("new-release".to_string());
                let mut returned = record.clone();
                let mut store = crate::traits::deployment_store::MockDeploymentStore::new();
                store
                    .expect_reconcile()
                    .times(1)
                    .return_once(move |_, data| {
                        let current = data.state.current_release.as_ref().unwrap();
                        let desired = data.state.target_release.as_ref().unwrap();
                        assert_eq!(current.release_id.as_deref(), Some("old-release"));
                        assert_eq!(desired.release_id.as_deref(), Some("new-release"));
                        assert_eq!(current.stack, installed);
                        assert_eq!(desired.stack, target);
                        assert_eq!(
                            data.state.status,
                            if retryable {
                                DeploymentStatus::UpdatePending
                            } else {
                                DeploymentStatus::UpdateFailed
                            }
                        );
                        returned.runtime_metadata = data.state.runtime_metadata;
                        Ok(crate::traits::deployment_store::ReconcileOutcome {
                            record: returned,
                            target_operations_bundle_set: None,
                            target_dynamic_containers: None,
                            target_operator_image: None,
                        })
                    });
                let mut runner = fixture.runner();
                runner.deployment_store = Arc::new(store);
                runner
                    .process_deployment_inner(
                        record,
                        None,
                        "test-session",
                        ProcessOptions::deployment_tick(),
                    )
                    .await
                    .unwrap();
            }
        }

        /// A protected install that is running or being deleted needs the signed release it
        /// runs, not only the one being deployed: its machines are checked, replaced and deleted
        /// only through the verifier, against that release.
        #[tokio::test]
        async fn a_protected_installs_running_release_carries_its_signed_statement() {
            for status in [
                DeploymentStatus::Running,
                DeploymentStatus::Deleting,
                DeploymentStatus::DeletePending,
            ] {
                let fixture = Fixture::new(status, transient_error()).await;
                fixture
                    .credentials
                    .unavailable
                    .store(false, Ordering::SeqCst);
                let signed = SignedStatement::new(br#"{"type":"release/v2","platform":"local"}"#);
                let release = fixture
                    .manager
                    .release_store
                    .create_release(
                        &Subject::system(),
                        crate::traits::release_store::CreateReleaseParams {
                            project_id: "default".to_string(),
                            stacks: HashMap::from([(
                                Platform::Local,
                                Stack::new("test".to_string()).build(),
                            )]),
                            git_commit_sha: None,
                            git_commit_ref: None,
                            git_commit_message: None,
                            signed_stacks: HashMap::from([(Platform::Local, signed.clone())]),
                            setup_templates: Default::default(),
                        },
                    )
                    .await
                    .unwrap();
                let signer_list = SignedStatement::new(br#"{"type":"signer-list/v1"}"#);
                let signing = Arc::new(SqliteSigningStore::new(fixture.db.clone()));
                signing
                    .add_signer_list(
                        "default",
                        &SignerListRecord {
                            version: 1,
                            statement: signer_list.clone(),
                            created_by: "ci".to_string(),
                            created_at: chrono::Utc::now(),
                        },
                    )
                    .await
                    .unwrap();
                let protected = serde_json::to_string(&StackSettings {
                    deployment_model: alien_core::DeploymentModel::Push,
                    signing: Some(StackSigning {
                        fingerprint: format!("SHA256:{}", "a".repeat(64)),
                        channel: "production".to_string(),
                    }),
                    ..Default::default()
                })
                .unwrap();
                fixture
                    .db
                    .execute(&format!(
                        "UPDATE deployments SET stack_settings = '{protected}', current_release_id = '{0}', desired_release_id = '{0}' WHERE id = '{1}'",
                        release.id, fixture.id
                    ))
                    .await
                    .unwrap();

                let record = fixture.record().await;
                let mut returned = record.clone();
                let seen = Arc::new(Mutex::new(Vec::new()));
                let recorded = seen.clone();
                let mut store = crate::traits::deployment_store::MockDeploymentStore::new();
                store
                    .expect_reconcile()
                    .times(1..)
                    .returning(move |_, data| {
                        recorded
                            .lock()
                            .unwrap()
                            .push(data.state.current_release.clone());
                        returned.runtime_metadata = data.state.runtime_metadata;
                        Ok(crate::traits::deployment_store::ReconcileOutcome {
                            record: returned.clone(),
                            target_operations_bundle_set: None,
                            target_dynamic_containers: None,
                            target_operator_image: None,
                        })
                    });
                store.expect_delete_deployment().returning(|_, _| Ok(()));
                let mut runner = fixture.runner().with_signing(Some(signing));
                runner.deployment_store = Arc::new(store);
                runner
                    .process_deployment_inner(
                        record,
                        None,
                        "test-session",
                        ProcessOptions::heartbeat_tick(),
                    )
                    .await
                    .unwrap();

                let seen = seen.lock().unwrap();
                assert!(!seen.is_empty(), "{status:?}: the step is checkpointed");
                for current in seen.iter() {
                    let current = current.as_ref().expect("the running release is carried");
                    assert_eq!(current.release_id.as_deref(), Some(release.id.as_str()));
                    assert_eq!(current.signed, Some(signed.clone()), "{status:?}");
                    assert_eq!(
                        current.signer_lists,
                        vec![signer_list.clone()],
                        "{status:?}"
                    );
                }
            }
        }

        async fn retries_then_recovers(status: DeploymentStatus) {
            let fixture = Fixture::new(status, transient_error()).await;
            let before = fixture.record().await;
            fixture.process(&fixture.runner()).await;
            let waiting = fixture.record().await;
            assert_eq!(
                waiting.status, before.status,
                "transient errors must retain the operation"
            );
            assert!(waiting.error.is_none());
            let retry = waiting
                .runtime_metadata
                .as_ref()
                .unwrap()
                .credential_retry
                .as_ref()
                .unwrap();
            assert_eq!(retry.status, status);
            assert!(retry.started_at <= Utc::now());
            let writes = fixture.writes().await;
            fixture.process(&fixture.runner()).await;
            let still_waiting = fixture.record().await;
            assert_eq!(still_waiting.runtime_metadata, waiting.runtime_metadata);
            assert_eq!(still_waiting.updated_at, waiting.updated_at);
            assert_eq!(
                fixture.writes().await - writes,
                2,
                "another replica only acquires and releases"
            );
            assert!(waiting.locked_by.is_none());
            fixture
                .credentials
                .unavailable
                .store(false, Ordering::SeqCst);
            // A new loop instance models a manager restart or another replica.
            fixture.process(&fixture.runner()).await;
            let recovered = fixture.record().await;
            assert!(
                recovered.error.is_none(),
                "recovery error: {:?}",
                recovered.error
            );
            assert!(!parse_status(&recovered.status).is_failed());
            assert_ne!(
                recovered.updated_at, before.updated_at,
                "resolved credentials must reach the runner checkpoint"
            );
            assert!(recovered
                .runtime_metadata
                .unwrap()
                .credential_retry
                .is_none());
            assert_eq!(fixture.credentials.visits.load(Ordering::SeqCst), 3);
        }

        #[tokio::test]
        async fn update_pending_retries_then_recovers() {
            retries_then_recovers(DeploymentStatus::UpdatePending).await;
        }
        #[tokio::test]
        async fn erase_after_retention_does_not_require_a_release_reference() {
            for status in [
                DeploymentStatus::DeletePending,
                DeploymentStatus::Deleting,
                DeploymentStatus::DeleteFailed,
            ] {
                let fixture = Fixture::new(status, transient_error()).await;
                fixture
                    .credentials
                    .unavailable
                    .store(false, Ordering::SeqCst);
                let storage_path = fixture
                    ._directory
                    .path()
                    .join(&fixture.id)
                    .join("storage/data");
                tokio::fs::create_dir_all(&storage_path).await.unwrap();
                let object = storage_path.join("retained.txt");
                tokio::fs::write(&object, b"retained object").await.unwrap();
                let controller: LocalStorageController =
                    serde_json::from_value(serde_json::json!({
                        "state": "ready", "storagePath": storage_path,
                    }))
                    .unwrap();
                let mut resource = StackResourceState::builder()
                    .resource_type("storage".into())
                    .status(ResourceStatus::Running)
                    .config(Resource::new(Storage::new("data".into()).build()))
                    .lifecycle(ResourceLifecycle::Frozen)
                    .dependencies(vec![])
                    .build();
                resource
                    .set_internal_controller(Some(Box::new(controller)))
                    .unwrap();
                let mut saved = fixture.record().await.stack_state.unwrap();
                saved.resources.insert("data".into(), resource);
                let encoded = serde_json::to_string(&saved).unwrap().replace('\'', "''");
                fixture
                    .db
                    .execute(&format!("UPDATE deployments SET stack_state = '{encoded}'"))
                    .await
                    .unwrap();
                fixture.db.execute("UPDATE deployments SET current_release_id = NULL, desired_release_id = NULL, retry_requested = 1, runtime_metadata = json_set(runtime_metadata, '$.deletionPolicy', 'erase')").await.unwrap();
                assert_eq!(tokio::fs::read(&object).await.unwrap(), b"retained object");
                let runner = fixture.runner();
                for _ in 0..4 {
                    runner.tick().await;
                    if fixture
                        .manager
                        .deployment_store
                        .get_deployment(&Subject::system(), &fixture.id)
                        .await
                        .unwrap()
                        .is_none()
                    {
                        assert!(
                            !storage_path.exists(),
                            "record must not disappear before its saved storage controller erases data"
                        );
                    }
                }
                assert!(
                    !object.exists(),
                    "retained object must be erased ({status:?})"
                );
                assert!(
                    !storage_path.exists(),
                    "storage directory must be erased ({status:?})"
                );
                assert!(
                    fixture
                        .manager
                        .deployment_store
                        .get_deployment(&Subject::system(), &fixture.id)
                        .await
                        .unwrap()
                        .is_none(),
                    "saved deletion must finish even after retention cleared releases ({status:?})"
                );
                assert!(fixture.credentials.visits.load(Ordering::SeqCst) > 0);
            }
        }

        #[tokio::test]
        async fn delete_pending_retries_then_recovers() {
            retries_then_recovers(DeploymentStatus::DeletePending).await;
        }
        #[tokio::test]
        async fn provisioning_retries_then_recovers() {
            retries_then_recovers(DeploymentStatus::Provisioning).await;
        }
        #[tokio::test]
        async fn running_retries_then_recovers() {
            retries_then_recovers(DeploymentStatus::Running).await;
        }

        #[tokio::test]
        async fn permanent_error_fails_immediately_with_real_error() {
            let error = AlienError::new(alien_gcp_clients::ErrorData::InvalidClientConfig {
                message: "management credentials are missing".to_string(),
                errors: None,
            })
            .into_generic();
            assert!(!error.retryable);
            for status in [
                DeploymentStatus::UpdatePending,
                DeploymentStatus::DeletePending,
                DeploymentStatus::Provisioning,
                DeploymentStatus::Running,
            ] {
                let fixture = Fixture::new(status, error.clone()).await;
                fixture.process(&fixture.runner()).await;
                let record = fixture.record().await;
                assert_eq!(
                    parse_status(&record.status),
                    alien_deployment::runner::failed_status_for_deployment_error(status)
                );
                assert_eq!(record.error.unwrap(), serde_json::to_value(&error).unwrap());
            }
        }

        /// The metadata proxy not knowing a freshly started manager yet (HTTP 404 on the IMDSv2
        /// token request) must keep an in-progress update in Updating, not fail it. The error is
        /// produced by the real AWS loader against a mock metadata server.
        async fn metadata_token_error() -> AlienError {
            use alien_error::ContextError;
            use alien_infra::ClientConfigExt;
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let mut buffer = [0u8; 2048];
                    let _ = stream.read(&mut buffer).await;
                    let _ = stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")
                        .await;
                }
            });
            let env = std::collections::HashMap::from([
                ("AWS_REGION".to_string(), "us-east-1".to_string()),
                ("AWS_EC2_METADATA_SERVICE_ENDPOINT".to_string(), endpoint),
                (
                    "AWS_SHARED_CREDENTIALS_FILE".to_string(),
                    "/nonexistent/credentials".to_string(),
                ),
                (
                    "AWS_CONFIG_FILE".to_string(),
                    "/nonexistent/config".to_string(),
                ),
            ]);
            // The same call the environment credential provider makes, including the
            // INVALID_CLIENT_CONFIG wrapper it adds around the loader's error.
            let error = alien_core::ClientConfig::from_env(Platform::Aws, &env)
                .await
                .unwrap_err()
                .into_generic();
            error
                .context(crate::error::ErrorData::CredentialMaterializationFailed {
                    platform: Platform::Aws,
                    purpose: "test metadata token failure".to_string(),
                })
                .into_generic()
        }

        #[tokio::test]
        async fn metadata_token_failure_keeps_updating_then_fails_after_grace_period() {
            let fixture =
                Fixture::new(DeploymentStatus::Updating, metadata_token_error().await).await;
            fixture.process(&fixture.runner()).await;
            let waiting = fixture.record().await;
            assert_eq!(waiting.status, "updating");
            assert!(waiting.error.is_none());
            let retry = waiting
                .runtime_metadata
                .as_ref()
                .unwrap()
                .credential_retry
                .as_ref()
                .expect("a retry window starts");
            assert_eq!(retry.status, DeploymentStatus::Updating);

            // Another tick inside the window retries without failing or restarting the window.
            fixture.process(&fixture.runner()).await;
            let still_waiting = fixture.record().await;
            assert_eq!(still_waiting.status, "updating");
            assert!(still_waiting.error.is_none());
            assert_eq!(still_waiting.runtime_metadata, waiting.runtime_metadata);
            assert_eq!(fixture.credentials.visits.load(Ordering::SeqCst), 2);
        }

        #[tokio::test]
        async fn metadata_token_failure_past_grace_period_fails_the_update() {
            let fixture =
                Fixture::new(DeploymentStatus::Updating, metadata_token_error().await).await;
            fixture.process(&fixture.runner()).await;
            assert_eq!(fixture.record().await.status, "updating");
            let mut metadata = fixture.record().await.runtime_metadata.unwrap();
            metadata.credential_retry.as_mut().unwrap().started_at =
                Utc::now() - chrono::Duration::minutes(11);
            let serialized = serde_json::to_string(&metadata)
                .unwrap()
                .replace('\'', "''");
            fixture
                .db
                .execute(&format!(
                    "UPDATE deployments SET runtime_metadata = '{serialized}'"
                ))
                .await
                .unwrap();
            fixture.process(&fixture.runner()).await;
            let record = fixture.record().await;
            assert_eq!(record.status, "update-failed");
            assert!(record.error.is_some());
        }

        #[tokio::test]
        async fn expired_transient_error_fails_with_real_error_after_restart() {
            let error = transient_error();
            let fixture = Fixture::new(DeploymentStatus::UpdatePending, error.clone()).await;
            fixture.process(&fixture.runner()).await;
            assert_eq!(fixture.record().await.status, "update-pending");
            let mut metadata = fixture.record().await.runtime_metadata.unwrap();
            metadata.credential_retry.as_mut().unwrap().started_at =
                Utc::now() - chrono::Duration::minutes(11);
            let serialized = serde_json::to_string(&metadata)
                .unwrap()
                .replace('\'', "''");
            fixture
                .db
                .execute(&format!(
                    "UPDATE deployments SET runtime_metadata = '{serialized}'"
                ))
                .await
                .unwrap();
            fixture.process(&fixture.runner()).await;
            let record = fixture.record().await;
            assert_eq!(record.status, "update-failed");
            assert!(record.runtime_metadata.unwrap().credential_retry.is_none());
            assert_eq!(record.error.unwrap(), serde_json::to_value(error).unwrap());
        }

        #[test]
        fn legacy_runtime_metadata_has_no_credential_retry_window() {
            let legacy: alien_core::RuntimeMetadata = serde_json::from_str("{}").unwrap();
            assert!(legacy.credential_retry.is_none());
            assert!(serde_json::to_value(&legacy)
                .unwrap()
                .get("credentialRetry")
                .is_none());
        }

        #[tokio::test]
        async fn changed_status_starts_a_new_credential_retry_window() {
            let fixture = Fixture::new(DeploymentStatus::UpdatePending, transient_error()).await;
            fixture.process(&fixture.runner()).await;
            let mut metadata = fixture.record().await.runtime_metadata.unwrap();
            let old = Utc::now() - chrono::Duration::minutes(11);
            metadata.credential_retry.as_mut().unwrap().started_at = old;
            let serialized = serde_json::to_string(&metadata)
                .unwrap()
                .replace('\'', "''");
            fixture.db.execute(&format!("UPDATE deployments SET status = 'delete-pending', runtime_metadata = '{serialized}'")).await.unwrap();
            fixture.process(&fixture.runner()).await;
            let record = fixture.record().await;
            assert_eq!(record.status, "delete-pending");
            let retry = record.runtime_metadata.unwrap().credential_retry.unwrap();
            assert_eq!(retry.status, DeploymentStatus::DeletePending);
            assert!(retry.started_at > old);
        }

        #[tokio::test]
        async fn credential_failure_backs_off_heartbeat_acquisition_without_writes() {
            let error = AlienError::new(alien_gcp_clients::ErrorData::InvalidClientConfig {
                message: "management credentials are missing".to_string(),
                errors: None,
            })
            .into_generic();
            let fixture = Fixture::new(DeploymentStatus::Running, error).await;
            let runner = Arc::new(fixture.runner());
            let heartbeat = crate::loops::heartbeat::HeartbeatLoop::new(
                fixture.manager.config.clone(),
                fixture.manager.deployment_store.clone(),
                runner.clone(),
            );
            heartbeat.tick().await;
            assert_eq!(fixture.record().await.status, "refresh-failed");
            assert_eq!(fixture.credentials.visits.load(Ordering::SeqCst), 1);
            let writes = fixture.writes().await;
            for _ in 0..20 {
                runner.tick().await;
                heartbeat.tick().await;
            }
            assert_eq!(
                fixture.writes().await,
                writes,
                "backoff must avoid even lease writes"
            );
            assert_eq!(fixture.credentials.visits.load(Ordering::SeqCst), 1);

            // A periodic recheck acquires/releases, but does not repeat the failure checkpoint.
            for entry in runner.deferred.lock().unwrap().values_mut() {
                entry.recheck_after = Utc::now() - chrono::Duration::seconds(1);
            }
            let before = fixture.record().await;
            heartbeat.tick().await;
            assert_eq!(fixture.credentials.visits.load(Ordering::SeqCst), 2);
            assert_eq!(fixture.record().await.updated_at, before.updated_at);
            let after_recheck = fixture.writes().await;
            assert_eq!(
                after_recheck - writes,
                2,
                "only acquire and release may write"
            );
            heartbeat.tick().await;
            assert_eq!(fixture.writes().await, after_recheck);

            // An explicit retry ends the backoff, including when the status stays failed.
            fixture
                .manager
                .deployment_store
                .set_retry_requested(&Subject::system(), &fixture.id)
                .await
                .unwrap();
            heartbeat.tick().await;
            assert_eq!(fixture.credentials.visits.load(Ordering::SeqCst), 3);
        }

        async fn incompatible_retry_metadata_store_fails_safely(trigger: &str) {
            let error = transient_error();
            let fixture = Fixture::new(DeploymentStatus::UpdatePending, error.clone()).await;
            fixture.db.execute(trigger).await.unwrap();
            let runner = fixture.runner();
            runner.tick().await;
            let record = fixture.record().await;
            assert_eq!(record.status, "update-failed");
            assert_eq!(record.error, Some(serde_json::to_value(error).unwrap()));
            assert!(record.runtime_metadata.unwrap().credential_retry.is_none());
            let writes = fixture.writes().await;
            runner.tick().await;
            assert_eq!(fixture.writes().await, writes);
        }

        #[tokio::test]
        async fn rejected_retry_metadata_falls_back_to_credential_failure() {
            incompatible_retry_metadata_store_fails_safely(
                "CREATE TRIGGER reject_retry BEFORE UPDATE OF runtime_metadata ON deployments WHEN json_extract(NEW.runtime_metadata, '$.credentialRetry') IS NOT NULL BEGIN SELECT RAISE(ABORT, 'unsupported credential retry field'); END"
            ).await;
        }

        #[tokio::test]
        async fn stripped_retry_metadata_falls_back_to_credential_failure() {
            incompatible_retry_metadata_store_fails_safely(
                "CREATE TRIGGER strip_retry AFTER UPDATE OF runtime_metadata ON deployments WHEN json_extract(NEW.runtime_metadata, '$.credentialRetry') IS NOT NULL BEGIN UPDATE deployments SET runtime_metadata = json_remove(NEW.runtime_metadata, '$.credentialRetry') WHERE id = NEW.id; END"
            ).await;
        }

        #[tokio::test]
        async fn skipped_credentials_clear_an_old_retry_window() {
            for pull in [true, false] {
                let fixture = Fixture::new(DeploymentStatus::Running, transient_error()).await;
                fixture
                    .db
                    .execute("UPDATE deployments SET desired_release_id = NULL")
                    .await
                    .unwrap();
                let before = fixture.record().await;
                let mut metadata = before.runtime_metadata.clone().unwrap();
                metadata.credential_retry = Some(alien_core::CredentialRetry {
                    started_at: Utc::now() - chrono::Duration::minutes(11),
                    status: DeploymentStatus::Running,
                });
                let mut settings = before.stack_settings.clone().unwrap();
                if pull {
                    settings.deployment_model = alien_core::DeploymentModel::Pull;
                } else {
                    settings.heartbeats = alien_core::HeartbeatsMode::Off;
                }
                fixture
                    .db
                    .execute(&format!(
                        "UPDATE deployments SET runtime_metadata = '{}', stack_settings = '{}'",
                        serde_json::to_string(&metadata)
                            .unwrap()
                            .replace('\'', "''"),
                        serde_json::to_string(&settings).unwrap()
                    ))
                    .await
                    .unwrap();
                fixture.process(&fixture.runner()).await;
                let cleared = fixture.record().await;
                assert!(cleared.runtime_metadata.unwrap().credential_retry.is_none());
                assert_eq!(cleared.status, "running");
                assert_eq!(cleared.current_release_id, before.current_release_id);
                assert_eq!(cleared.desired_release_id, before.desired_release_id);
                assert_eq!(fixture.credentials.visits.load(Ordering::SeqCst), 0);
                fixture
                    .db
                    .execute(&format!(
                        "UPDATE deployments SET stack_settings = '{}'",
                        serde_json::to_string(&before.stack_settings).unwrap()
                    ))
                    .await
                    .unwrap();
                fixture.process(&fixture.runner()).await;
                assert_eq!(fixture.record().await.status, "running");
                assert!(
                    fixture
                        .record()
                        .await
                        .runtime_metadata
                        .unwrap()
                        .credential_retry
                        .unwrap()
                        .started_at
                        > metadata.credential_retry.unwrap().started_at
                );
            }
        }

        #[tokio::test]
        async fn capped_list_does_not_limit_heartbeat_acquisition() {
            let fixture = Fixture::new(
                DeploymentStatus::Running,
                AlienError::new(alien_error::GenericError {
                    message: "missing credentials".to_string(),
                }),
            )
            .await;
            let runner = fixture.runner();
            fixture.process(&runner).await;
            fixture.db.execute(&format!("WITH RECURSIVE numbers(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM numbers WHERE n < 150) INSERT INTO deployments (id, name, deployment_group_id, platform, deployment_protocol_version, status, stack_settings, retry_requested, created_at, input_values) SELECT 'candidate-' || n, 'candidate-' || n, deployment_group_id, platform, deployment_protocol_version, 'running', stack_settings, 0, created_at, input_values FROM numbers CROSS JOIN deployments WHERE id = '{}'", fixture.id)).await.unwrap();
            let caller = Subject::system();
            let mut filter = DeploymentFilter {
                statuses: Some(vec!["running".to_string(), "refresh-failed".to_string()]),
                limit: Some(100),
                ..Default::default()
            };
            assert_eq!(
                fixture
                    .manager
                    .deployment_store
                    .list_deployments(&caller, &filter)
                    .await
                    .unwrap()
                    .len(),
                100
            );
            runner
                .exclude_deferred(&caller, &mut filter, true)
                .await
                .unwrap();
            let acquired = fixture
                .manager
                .deployment_store
                .acquire(&caller, "beyond-page", &filter, 200)
                .await
                .unwrap();
            assert_eq!(
                acquired.len(),
                150,
                "a capped listing must not constrain acquisition"
            );
            assert!(acquired.iter().all(|item| item.deployment.id != fixture.id));
            assert!(acquired
                .iter()
                .any(|item| item.deployment.id == "candidate-150"));
        }

        #[tokio::test]
        async fn delete_requested_during_failure_checkpoint_bypasses_backoff() {
            let fixture = Fixture::new(
                DeploymentStatus::Running,
                AlienError::new(alien_error::GenericError {
                    message: "missing credentials".to_string(),
                }),
            )
            .await;
            let runner = fixture.runner();
            fixture.db.execute("CREATE TRIGGER delete_after_failure AFTER UPDATE OF status ON deployments WHEN OLD.status = 'running' AND NEW.status = 'refresh-failed' BEGIN UPDATE deployments SET status = 'delete-pending' WHERE id = NEW.id; END").await.unwrap();
            fixture.process(&runner).await;
            assert_eq!(fixture.record().await.status, "delete-pending");
            runner.tick().await;
            assert_eq!(fixture.credentials.visits.load(Ordering::SeqCst), 2);
            assert_eq!(fixture.record().await.status, "delete-failed");
        }

        #[tokio::test]
        async fn retry_requested_during_failure_checkpoint_bypasses_backoff() {
            let error = AlienError::new(alien_gcp_clients::ErrorData::InvalidClientConfig {
                message: "management credentials are missing".to_string(),
                errors: None,
            })
            .into_generic();
            let fixture = Fixture::new(DeploymentStatus::Running, error).await;
            let runner = Arc::new(fixture.runner());
            let heartbeat = crate::loops::heartbeat::HeartbeatLoop::new(
                fixture.manager.config.clone(),
                fixture.manager.deployment_store.clone(),
                runner,
            );
            // Deterministically request a retry after the failure is persisted but
            // before process_deployment rereads the record to cache its revision.
            fixture.db.execute("CREATE TRIGGER retry_after_failure AFTER UPDATE OF status ON deployments WHEN OLD.status = 'running' AND NEW.status = 'refresh-failed' BEGIN UPDATE deployments SET retry_requested = 1 WHERE id = NEW.id; END").await.unwrap();
            heartbeat.tick().await;
            heartbeat.tick().await;
            assert_eq!(fixture.credentials.visits.load(Ordering::SeqCst), 2);
            assert!(!fixture.record().await.retry_requested);
        }

        #[tokio::test]
        async fn transient_credentials_are_attempted_once_per_tick_and_keep_deadline() {
            let fixture = Fixture::new(DeploymentStatus::UpdatePending, transient_error()).await;
            let runner = fixture.runner();
            runner.tick().await;
            let waiting = fixture.record().await;
            assert_eq!(fixture.credentials.visits.load(Ordering::SeqCst), 1);
            let writes = fixture.writes().await;
            runner.tick().await;
            assert_eq!(fixture.credentials.visits.load(Ordering::SeqCst), 1);
            assert_eq!(fixture.writes().await, writes);
            assert_eq!(fixture.record().await.updated_at, waiting.updated_at);
            // Another replica may retry, but must use the original persisted deadline.
            fixture.runner().tick().await;
            assert_eq!(fixture.credentials.visits.load(Ordering::SeqCst), 2);
            assert_eq!(fixture.record().await.updated_at, waiting.updated_at);
        }

        #[tokio::test]
        async fn identical_refresh_failure_does_not_checkpoint_again() {
            let error = transient_error();
            let fixture = Fixture::new(DeploymentStatus::RefreshFailed, error.clone()).await;
            let serialized = serde_json::to_string(&error).unwrap().replace('\'', "''");
            let old = (Utc::now() - chrono::Duration::minutes(11)).to_rfc3339();
            fixture
                .db
                .execute(&format!(
                    "UPDATE deployments SET error = '{serialized}', updated_at = '{old}'"
                ))
                .await
                .unwrap();
            let before = fixture.record().await;
            let writes_before = fixture.writes().await;
            fixture
                .runner()
                .process_deployment_inner(
                    before.clone(),
                    None,
                    "test-session",
                    ProcessOptions::heartbeat_tick(),
                )
                .await
                .unwrap();
            assert_eq!(
                fixture.writes().await,
                writes_before,
                "an unchanged failure must not be checkpointed"
            );
            assert_eq!(fixture.record().await.updated_at, before.updated_at);
        }
    }

    #[test]
    fn credential_failure_waits_during_expected_handoff_windows() {
        let pending = deployment_record(DeploymentStatus::Pending, None);
        assert!(should_wait_for_credential_handoff(
            DeploymentStatus::Pending,
            &pending
        ));

        let initial_setup_without_stack = deployment_record(DeploymentStatus::InitialSetup, None);
        assert!(should_wait_for_credential_handoff(
            DeploymentStatus::InitialSetup,
            &initial_setup_without_stack
        ));

        let initial_setup_without_outputs = deployment_record(
            DeploymentStatus::InitialSetup,
            Some(stack_state_with_remote_management_outputs(false)),
        );
        assert!(should_wait_for_credential_handoff(
            DeploymentStatus::InitialSetup,
            &initial_setup_without_outputs
        ));
    }

    #[test]
    fn credential_failure_marks_manager_owned_phases_failed() {
        let initial_setup_with_outputs = deployment_record(
            DeploymentStatus::InitialSetup,
            Some(stack_state_with_remote_management_outputs(true)),
        );
        assert!(!should_wait_for_credential_handoff(
            DeploymentStatus::InitialSetup,
            &initial_setup_with_outputs
        ));

        for status in [
            DeploymentStatus::Provisioning,
            DeploymentStatus::Running,
            DeploymentStatus::UpdatePending,
            DeploymentStatus::Updating,
            DeploymentStatus::DeletePending,
            DeploymentStatus::Deleting,
        ] {
            let deployment = deployment_record(status, Some(StackState::new(Platform::Aws)));
            assert!(
                !should_wait_for_credential_handoff(status, &deployment),
                "{status:?} should be classified as manager-owned"
            );
        }
    }

    fn gcp_stack_with_target_identity() -> StackState {
        let mut stack = stack_state_with_remote_management_outputs(true);
        stack.platform = Platform::Gcp;
        stack
            .resources
            .get_mut("remote-stack-management")
            .unwrap()
            .outputs = Some(ResourceOutputs::new(RemoteStackManagementOutputs {
            management_resource_id: "target@example.invalid".to_string(),
            access_configuration: "target@example.invalid".to_string(),
            legacy_remote_bindings_access: None,
        }));
        stack
    }

    async fn gcp_target_iam_denial() -> AlienError {
        use alien_error::Context;
        let server = httpmock::MockServer::start_async().await;
        let response = server.mock_async(|when, then| {
            when.method(httpmock::Method::POST);
            then.status(403).json_body(serde_json::json!({"error": {"code": 403, "message": "synthetic target IAM propagation"}}));
        }).await;
        let config = alien_core::ClientConfig::Gcp(Box::new(alien_core::GcpClientConfig {
            project_id: "synthetic-project".to_string(),
            region: "us-central1".to_string(),
            project_number: None,
            credentials: alien_core::GcpCredentials::AccessToken {
                token: "synthetic-token".to_string(),
                quota_project_id: None,
            },
            service_overrides: Some(alien_core::GcpServiceOverrides {
                endpoints: HashMap::from([("iamcredentials".to_string(), server.base_url())]),
            }),
        }));
        use alien_gcp_clients::iam::{GenerateAccessTokenRequest, IamApi, IamClient};
        let error = IamClient::new(reqwest::Client::new(), config.gcp_config().unwrap().clone())
            .generate_access_token(
                "target@example.invalid".to_string(),
                GenerateAccessTokenRequest::builder()
                    .scope(vec![
                        "https://www.googleapis.com/auth/cloud-platform".to_string()
                    ])
                    .build(),
            )
            .await
            .context(ErrorData::RemoteCredentialHandoffFailed {
                deployment_id: "dep_test".to_string(),
                platform: Platform::Gcp,
            })
            .unwrap_err()
            .into_generic();
        assert!(response.hits_async().await > 0);
        crate::providers::credential_errors::classify_credential_error(error)
    }

    #[tokio::test]
    async fn gcp_provisioning_retries_target_credential_handoff_during_grace_period() {
        let now = Utc::now();
        let mut deployment = deployment_record(
            DeploymentStatus::Provisioning,
            Some(gcp_stack_with_target_identity()),
        );
        deployment.platform = Platform::Gcp;
        deployment.runtime_metadata = Some(alien_core::RuntimeMetadata {
            credential_retry: Some(alien_core::CredentialRetry {
                started_at: now - chrono::Duration::minutes(2),
                status: DeploymentStatus::Provisioning,
            }),
            ..Default::default()
        });
        let error = gcp_target_iam_denial().await;
        assert!(
            !error.retryable,
            "only the first provisioning gets propagation grace"
        );

        let remaining = credential_error_retry_remaining(&deployment, &error, now)
            .expect("fresh GCP handoff failure should remain retryable");

        assert_eq!(
            remaining,
            CREDENTIAL_ERROR_GRACE_PERIOD - Duration::from_secs(2 * 60)
        );

        deployment
            .stack_state
            .as_mut()
            .unwrap()
            .resources
            .get_mut("remote-stack-management")
            .unwrap()
            .outputs = Some(ResourceOutputs::new(RemoteStackManagementOutputs {
            management_resource_id: "other@example.invalid".to_string(),
            access_configuration: "other@example.invalid".to_string(),
            legacy_remote_bindings_access: None,
        }));
        assert!(
            credential_error_retry_remaining(&deployment, &error, now).is_none(),
            "only the freshly granted target identity gets propagation grace"
        );
    }

    /// A federated deployment stores its federation descriptor as the access configuration; the
    /// freshly granted target identity is still the management email.
    #[tokio::test]
    async fn federated_gcp_provisioning_retries_target_credential_handoff_during_grace_period() {
        let now = Utc::now();
        let mut stack = gcp_stack_with_target_identity();
        stack
            .resources
            .get_mut("remote-stack-management")
            .unwrap()
            .outputs = Some(ResourceOutputs::new(RemoteStackManagementOutputs {
            management_resource_id: "target@example.invalid".to_string(),
            access_configuration: serde_json::json!({
                "assertionAudience": "urn:deployment-access:v1:0123456789abcdef",
                "poolId": "deployment-0123456789abcdef0123",
                "projectNumber": "123456789012",
                "providerId": "manager",
                "serviceAccountEmail": "target@example.invalid",
                "trust": {
                    "issuer": "https://issuer.example.com",
                    "subject": "system:serviceaccount:platform:manager"
                }
            })
            .to_string(),
            legacy_remote_bindings_access: None,
        }));
        let mut deployment = deployment_record(DeploymentStatus::Provisioning, Some(stack));
        deployment.platform = Platform::Gcp;
        deployment.runtime_metadata = Some(alien_core::RuntimeMetadata {
            credential_retry: Some(alien_core::CredentialRetry {
                started_at: now - chrono::Duration::minutes(2),
                status: DeploymentStatus::Provisioning,
            }),
            ..Default::default()
        });
        let error = gcp_target_iam_denial().await;

        assert_eq!(
            credential_error_retry_remaining(&deployment, &error, now),
            Some(CREDENTIAL_ERROR_GRACE_PERIOD - Duration::from_secs(2 * 60)),
            "the freshly granted target identity gets propagation grace"
        );
    }

    #[tokio::test]
    async fn gcp_provisioning_handoff_becomes_hard_failure_after_grace_period() {
        let now = Utc::now();
        let mut deployment = deployment_record(
            DeploymentStatus::Provisioning,
            Some(gcp_stack_with_target_identity()),
        );
        deployment.platform = Platform::Gcp;
        deployment.runtime_metadata = Some(alien_core::RuntimeMetadata {
            credential_retry: Some(alien_core::CredentialRetry {
                started_at: now
                    - chrono::Duration::from_std(CREDENTIAL_ERROR_GRACE_PERIOD).unwrap(),
                status: DeploymentStatus::Provisioning,
            }),
            ..Default::default()
        });
        let error = gcp_target_iam_denial().await;
        assert!(
            !error.retryable,
            "only the first provisioning gets propagation grace"
        );

        assert_eq!(
            credential_error_retry_remaining(&deployment, &error, now,),
            None,
            "handoff retry must be bounded"
        );

        let failed = super::failed_state_for_phase_error(
            &deployment,
            DeploymentStatus::Provisioning,
            None,
            Some("release"),
            error,
        );
        assert_eq!(failed.status, DeploymentStatus::ProvisioningFailed);
        assert_eq!(
            failed.error.expect("hard failure should retain error").code,
            "REMOTE_CREDENTIAL_HANDOFF_FAILED"
        );
    }

    #[test]
    fn provisioning_does_not_retry_unrelated_credential_failures() {
        let now = Utc::now();
        let mut deployment = deployment_record(
            DeploymentStatus::Provisioning,
            Some(stack_state_with_remote_management_outputs(true)),
        );
        deployment.platform = Platform::Gcp;
        deployment.updated_at = Some(now);
        let error = AlienError::new(alien_error::GenericError {
            message: "management binding is missing".to_string(),
        });

        assert_eq!(
            credential_error_retry_remaining(&deployment, &error, now,),
            None
        );
    }

    #[test]
    fn remote_stack_management_output_detection_is_explicit() {
        assert!(!has_remote_stack_management_outputs(
            &stack_state_with_remote_management_outputs(false)
        ));
        assert!(has_remote_stack_management_outputs(
            &stack_state_with_remote_management_outputs(true)
        ));
    }

    #[test]
    fn manager_candidate_statuses_are_active_plus_retryable_failed() {
        let active = active_work_statuses();
        let retryable = retryable_failed_statuses();
        let candidates = manager_candidate_statuses();

        for status in active.iter().chain(retryable.iter()) {
            assert!(
                candidates.iter().any(|candidate| candidate == status),
                "{status} should be a manager acquisition candidate"
            );
        }
    }

    #[test]
    fn parse_status_roundtrips_all_known_statuses() {
        let cases = [
            ("pending", DeploymentStatus::Pending),
            ("preflights-failed", DeploymentStatus::PreflightsFailed),
            ("initial-setup", DeploymentStatus::InitialSetup),
            ("initial-setup-failed", DeploymentStatus::InitialSetupFailed),
            ("provisioning", DeploymentStatus::Provisioning),
            ("provisioning-failed", DeploymentStatus::ProvisioningFailed),
            ("running", DeploymentStatus::Running),
            ("refresh-failed", DeploymentStatus::RefreshFailed),
            ("update-pending", DeploymentStatus::UpdatePending),
            ("updating", DeploymentStatus::Updating),
            ("update-failed", DeploymentStatus::UpdateFailed),
            ("delete-pending", DeploymentStatus::DeletePending),
            ("deleting", DeploymentStatus::Deleting),
            ("delete-failed", DeploymentStatus::DeleteFailed),
            ("deleted", DeploymentStatus::Deleted),
            ("error", DeploymentStatus::Error),
        ];

        for (input, expected) in cases {
            assert_eq!(
                parse_status(input),
                expected,
                "parse_status({input:?}) mismatch"
            );
        }
    }

    #[test]
    fn only_bootstrap_statuses_need_provision_capability() {
        assert!(needs_provision_capability(DeploymentStatus::Pending));
        assert!(needs_provision_capability(
            DeploymentStatus::PreflightsFailed
        ));

        for status in [
            DeploymentStatus::InitialSetup,
            DeploymentStatus::Provisioning,
            DeploymentStatus::UpdatePending,
            DeploymentStatus::Updating,
            DeploymentStatus::DeletePending,
            DeploymentStatus::Deleting,
            DeploymentStatus::DeleteFailed,
        ] {
            assert!(
                !needs_provision_capability(status),
                "{status:?} should run with management credentials"
            );
        }
    }

    #[test]
    fn manager_skip_logic_matches_contract() {
        let skipped_for_push = [
            DeploymentStatus::Pending,
            DeploymentStatus::InitialSetup,
            DeploymentStatus::DeletePending,
            DeploymentStatus::Deleting,
            DeploymentStatus::DeleteFailed,
        ];

        for status in skipped_for_push {
            let deploy_result = classify_status(&status, LoopOperation::Deploy);
            let delete_result = classify_status(&status, LoopOperation::Delete);

            if status == DeploymentStatus::DeleteFailed {
                assert!(
                    deploy_result.is_some(),
                    "DeleteFailed should be terminal in contract"
                );
            } else {
                let _ = (deploy_result, delete_result);
            }
        }
    }

    fn stack_with_workers(worker_ids: &[&str]) -> Stack {
        worker_ids
            .iter()
            .fold(Stack::new("supplied".to_string()), |stack, id| {
                stack.add(
                    Worker::new((*id).to_string())
                        .code(WorkerCode::Image {
                            image: "worker:latest".to_string(),
                        })
                        .permissions("execution".to_string())
                        .build(),
                    ResourceLifecycle::Live,
                )
            })
            .build()
    }

    fn resource_ids(stack: &Stack) -> Vec<String> {
        let mut ids: Vec<String> = stack.resources().map(|(id, _)| id.clone()).collect();
        ids.sort();
        ids
    }

    #[test]
    fn supplied_stacks_can_add_resources_within_one_release() {
        // Same release installed and desired; the control plane adds a
        // resource to the target only. Both stacks must be kept apart so the
        // update creates the new resource.
        let installed = stack_with_workers(&["app"]);
        let desired = stack_with_workers(&["app", "extra"]);
        let mut record = deployment_record(DeploymentStatus::UpdatePending, None);
        record.current_release_id = Some("rel_test".to_string());
        record.supplied_stacks = Some(SuppliedStacks {
            current: Some(installed.clone()),
            desired: Some(desired.clone()),
        });

        let (target, current) = supplied_release_stacks(&record);

        assert_eq!(
            resource_ids(&target.expect("target supplied")),
            vec!["app", "extra"]
        );
        assert_eq!(
            resource_ids(&current.expect("current supplied")),
            vec!["app"]
        );
    }

    #[test]
    fn supplied_current_stack_is_the_target_when_nothing_is_desired() {
        let installed = stack_with_workers(&["app", "extra"]);
        let mut record = deployment_record(DeploymentStatus::Running, None);
        record.current_release_id = Some("rel_test".to_string());
        record.desired_release_id = None;
        record.supplied_stacks = Some(SuppliedStacks {
            current: Some(installed.clone()),
            desired: None,
        });

        let (target, _) = supplied_release_stacks(&record);

        assert_eq!(
            resource_ids(&target.expect("current used as target")),
            vec!["app", "extra"]
        );
    }

    #[test]
    fn records_without_supplied_stacks_read_the_release() {
        let record = deployment_record(DeploymentStatus::UpdatePending, None);
        let (target, current) = supplied_release_stacks(&record);
        assert!(target.is_none());
        assert!(current.is_none());
    }

    #[cfg(feature = "sqlite")]
    struct NoRuntimeCredentials;

    #[cfg(feature = "sqlite")]
    #[async_trait::async_trait]
    impl crate::traits::CredentialResolver for NoRuntimeCredentials {
        async fn management_external_id(
            &self,
            _: &DeploymentRecord,
        ) -> Result<Option<alien_core::ManagementExternalId>, AlienError> {
            Ok(None)
        }

        async fn resolve(
            &self,
            _: &DeploymentRecord,
        ) -> Result<alien_core::ClientConfig, AlienError> {
            panic!("a rejected first install must not resolve runtime credentials");
        }
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn credential_free_destroy_removes_sqlite_deployment() {
        let directory = TempDir::new().unwrap();
        let manager = crate::server::AlienManager::builder(crate::config::ManagerConfig {
            db_path: Some(directory.path().join("manager.db")),
            state_dir: Some(directory.path().to_path_buf()),
            ..Default::default()
        })
        .credential_resolver(std::sync::Arc::new(NoRuntimeCredentials))
        .with_standalone_defaults(&crate::standalone_config::ManagerTomlConfig::default())
        .await
        .unwrap()
        .build()
        .await
        .unwrap();
        let subject = crate::auth::Subject::system();
        let group = manager
            .deployment_store
            .create_deployment_group(
                &subject,
                crate::traits::CreateDeploymentGroupParams {
                    name: "rejected-installs".to_string(),
                    max_deployments: 10,
                    setup: Default::default(),
                },
            )
            .await
            .unwrap();
        let processor = super::DeploymentLoop::new(
            manager.config.clone(),
            manager.deployment_store.clone(),
            manager.release_store.clone(),
            manager.credential_resolver.clone(),
            manager.server_bindings.clone(),
            None,
        );
        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            let created = manager
                .deployment_store
                .create_with_state(
                    &subject,
                    crate::traits::CreateImportedDeploymentParams {
                        name: format!("rejected-{platform}"),
                        deployment_group_id: group.id.clone(),
                        platform,
                        deployment_protocol_version:
                            alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                        base_platform: None,
                        stack_settings: StackSettings::default(),
                        stack_state: StackState::new(platform),
                        environment_info: None,
                        runtime_metadata: Default::default(),
                        status: "delete-pending".to_string(),
                        current_release_id: None,
                        desired_release_id: Some("rejected-release".to_string()),
                        import_source: None,
                        setup_metadata: None,
                        setup_target: "test".to_string(),
                        setup_fingerprint: format!("test-{platform}"),
                        setup_fingerprint_version: 1,
                        deployment_token: None,
                        management_config: None,
                        input_values: Default::default(),
                    },
                )
                .await
                .unwrap();
            let mut acquired = manager
                .deployment_store
                .acquire(
                    &subject,
                    "destroy-test",
                    &crate::traits::DeploymentFilter {
                        statuses: Some(vec!["delete-pending".to_string()]),
                        ..Default::default()
                    },
                    1,
                )
                .await
                .unwrap();
            assert_eq!(acquired.len(), 1);
            let mut acquired = acquired.remove(0);
            assert_eq!(acquired.deployment.id, created.id);
            acquired.deployment.supplied_stacks = Some(SuppliedStacks {
                current: None,
                desired: Some(Stack::new("rejected-stack".to_string()).build()),
            });
            processor
                .process_deployment_inner(
                    acquired.deployment,
                    acquired.execution_claim,
                    "destroy-test",
                    super::ProcessOptions::deployment_tick(),
                )
                .await
                .expect("destroy without management credentials");
            assert!(
                manager
                    .deployment_store
                    .get_deployment(&subject, &created.id)
                    .await
                    .unwrap()
                    .is_none(),
                "{platform}: deleted record must be removed"
            );
        }
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn new_release_waits_for_the_prepared_local_startup_to_converge() {
        let directory = TempDir::new().unwrap();
        let manager = crate::server::AlienManager::builder(crate::config::ManagerConfig {
            db_path: Some(directory.path().join("manager.db")),
            state_dir: Some(directory.path().to_path_buf()),
            ..Default::default()
        })
        .credential_resolver(Arc::new(
            crate::providers::local_credentials::LocalCredentialResolver::new(
                directory.path().to_path_buf(),
            ),
        ))
        .with_standalone_defaults(&crate::standalone_config::ManagerTomlConfig::default())
        .await
        .unwrap()
        .build()
        .await
        .unwrap();
        let subject = crate::auth::Subject::system();
        let group = manager
            .deployment_store
            .create_deployment_group(
                &subject,
                crate::traits::CreateDeploymentGroupParams {
                    name: "local".to_string(),
                    max_deployments: 10,
                    setup: Default::default(),
                },
            )
            .await
            .unwrap();
        let mut releases = Vec::new();
        for added in [false, true] {
            let builder = Stack::new("startup".to_string()).add(
                alien_core::Storage::new("retained".to_string()).build(),
                ResourceLifecycle::Frozen,
            );
            let stack = if added {
                builder
                    .add(
                        alien_core::Storage::new("added".to_string()).build(),
                        ResourceLifecycle::Frozen,
                    )
                    .build()
            } else {
                builder.build()
            };
            releases.push(
                manager
                    .release_store
                    .create_release(
                        &subject,
                        crate::traits::CreateReleaseParams {
                            project_id: "default".to_string(),
                            stacks: HashMap::from([(Platform::Local, stack)]),
                            git_commit_sha: None,
                            git_commit_ref: None,
                            git_commit_message: None,
                            signed_stacks: Default::default(),
                            setup_templates: Default::default(),
                        },
                    )
                    .await
                    .unwrap()
                    .id,
            );
        }
        let deployment = manager
            .deployment_store
            .create_deployment(
                &subject,
                crate::traits::CreateDeploymentParams {
                    name: "startup".to_string(),
                    deployment_group_id: group.id,
                    platform: Platform::Local,
                    deployment_protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
                    base_platform: None,
                    stack_settings: StackSettings::default(),
                    stack_state: None,
                    environment_variables: None,
                    public_subdomain: None,
                    input_values: Default::default(),
                    setup_item: None,
                    deployment_token: None,
                },
            )
            .await
            .unwrap();
        manager
            .deployment_store
            .set_deployment_desired_release(&subject, &deployment.id, &releases[0])
            .await
            .unwrap();
        let runner = DeploymentLoop::new(
            manager.config.clone(),
            manager.deployment_store.clone(),
            manager.release_store.clone(),
            manager.credential_resolver.clone(),
            manager.server_bindings.clone(),
            None,
        );
        let record = manager
            .deployment_store
            .get_deployment(&subject, &deployment.id)
            .await
            .unwrap()
            .unwrap();
        runner
            .process_deployment_inner(
                record,
                None,
                "startup",
                ProcessOptions {
                    max_steps: 1,
                    require_heartbeats_enabled: false,
                },
            )
            .await
            .unwrap();
        let prepared = manager
            .deployment_store
            .get_deployment(&subject, &deployment.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(prepared.status, "initial-setup");
        // A publication races the retry's commit: desired changes after preparation.
        manager
            .deployment_store
            .set_deployment_desired_release(&subject, &deployment.id, &releases[1])
            .await
            .unwrap();
        let data = directory.path().join(&deployment.id).join("storage");
        let mut saw_old_release = false;
        for _ in 0..40 {
            let record = manager
                .deployment_store
                .get_deployment(&subject, &deployment.id)
                .await
                .unwrap()
                .unwrap();
            if record.current_release_id.as_deref() == Some(releases[0].as_str())
                && !saw_old_release
            {
                assert!(
                    !data.join("added").exists(),
                    "the old operation must not claim the new stack"
                );
                assert_eq!(record.status, "update-pending");
                std::fs::write(data.join("retained/value"), "keep me").unwrap();
                saw_old_release = true;
            }
            if record.status == "running"
                && record.current_release_id.as_deref() == Some(releases[1].as_str())
            {
                assert!(saw_old_release);
                assert!(data.join("added").is_dir());
                assert_eq!(
                    std::fs::read_to_string(data.join("retained/value")).unwrap(),
                    "keep me"
                );
                runner.shutdown_local_runtimes().await.unwrap();
                return;
            }
            runner
                .process_deployment_inner(
                    record,
                    None,
                    "startup",
                    ProcessOptions {
                        max_steps: 1,
                        require_heartbeats_enabled: false,
                    },
                )
                .await
                .unwrap();
        }
        panic!("the prepared release and its queued successor must converge");
    }

    /// Only `alien dev` ties container lifetime to the manager. A standalone manager
    /// restart must leave a saved deployment's container running.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    #[ignore = "requires Docker and registry access"]
    async fn only_dev_managers_stop_saved_local_containers_on_shutdown() {
        for stop_containers in [false, true] {
            let directory = TempDir::new().unwrap();
            let manager = crate::server::AlienManager::builder(crate::config::ManagerConfig {
                db_path: Some(directory.path().join("manager.db")),
                state_dir: Some(directory.path().to_path_buf()),
                stop_local_containers_on_shutdown: stop_containers,
                ..Default::default()
            })
            .credential_resolver(Arc::new(
                crate::providers::local_credentials::LocalCredentialResolver::new(
                    directory.path().to_path_buf(),
                ),
            ))
            .with_standalone_defaults(&crate::standalone_config::ManagerTomlConfig::default())
            .await
            .unwrap()
            .build()
            .await
            .unwrap();
            let subject = Subject::system();
            let group = manager
                .deployment_store
                .create_deployment_group(
                    &subject,
                    crate::traits::CreateDeploymentGroupParams {
                        name: "local".to_string(),
                        max_deployments: 10,
                        setup: Default::default(),
                    },
                )
                .await
                .unwrap();
            let deployment = manager
                .deployment_store
                .create_deployment(
                    &subject,
                    CreateDeploymentParams {
                        name: "saved".to_string(),
                        deployment_group_id: group.id,
                        platform: Platform::Local,
                        deployment_protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
                        base_platform: None,
                        stack_settings: StackSettings::default(),
                        stack_state: None,
                        environment_variables: None,
                        public_subdomain: None,
                        input_values: Default::default(),
                        setup_item: None,
                        deployment_token: None,
                    },
                )
                .await
                .unwrap();
            // A container recorded by an earlier session; this process never loaded it.
            let containers =
                LocalContainerManager::new(directory.path().join(&deployment.id)).unwrap();
            let id = format!("shutdown-gate-{}-{stop_containers}", std::process::id());
            containers
                .start_container(
                    &id,
                    ContainerConfig {
                        image: "busybox:1.37.0".to_string(),
                        command: Some(vec!["sleep".to_string(), "300".to_string()]),
                        ports: vec![],
                        public_endpoint: None,
                        health_check_port: None,
                        env_vars: HashMap::new(),
                        stateful: false,
                        ordinal: None,
                        volume_mount: None,
                        volume_size: None,
                        bind_mounts: vec![],
                        proxy_token: None,
                    },
                )
                .await
                .unwrap();
            let runner = DeploymentLoop::new(
                manager.config.clone(),
                manager.deployment_store.clone(),
                manager.release_store.clone(),
                manager.credential_resolver.clone(),
                manager.server_bindings.clone(),
                None,
            );

            let result = runner.shutdown_local_runtimes().await;
            let running = containers.is_running(&id).await;
            containers.delete_container(&id).await.unwrap();

            result.unwrap();
            assert_eq!(
                running, !stop_containers,
                "stop_local_containers_on_shutdown={stop_containers}"
            );
        }
    }

    #[tokio::test]
    async fn local_bindings_provider_is_reused_per_deployment() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Mutex::new(HashMap::new());

        let provider_a =
            get_or_create_local_bindings_provider(&cache, temp_dir.path(), "dep_test").unwrap();
        let provider_b =
            get_or_create_local_bindings_provider(&cache, temp_dir.path(), "dep_test").unwrap();

        assert!(std::sync::Arc::ptr_eq(&provider_a, &provider_b));

        provider_a.shutdown().await;
    }

    #[tokio::test]
    async fn local_bindings_provider_different_per_deployment() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Mutex::new(HashMap::new());

        let provider_a =
            get_or_create_local_bindings_provider(&cache, temp_dir.path(), "dep_a").unwrap();
        let provider_b =
            get_or_create_local_bindings_provider(&cache, temp_dir.path(), "dep_b").unwrap();

        assert!(
            !std::sync::Arc::ptr_eq(&provider_a, &provider_b),
            "Different deployment IDs should get different providers"
        );

        provider_a.shutdown().await;
        provider_b.shutdown().await;
    }

    #[test]
    fn worker_commands_push_env_vars_scopes_token_per_command_enabled_worker() {
        let worker_a = Worker::new("worker-a".to_string())
            .code(WorkerCode::Image {
                image: "worker:latest".to_string(),
            })
            .permissions("execution".to_string())
            .commands_enabled(true)
            .build();
        let worker_b = Worker::new("worker-b".to_string())
            .code(WorkerCode::Image {
                image: "worker:latest".to_string(),
            })
            .permissions("execution".to_string())
            .commands_enabled(true)
            .build();
        // Commands-disabled Worker must not expose a command push endpoint.
        let worker_off = Worker::new("worker-off".to_string())
            .code(WorkerCode::Image {
                image: "worker:latest".to_string(),
            })
            .permissions("execution".to_string())
            .build();
        let stack = Stack::new("manager-command-target-stack".to_string())
            .add(worker_a, ResourceLifecycle::Live)
            .add(worker_b, ResourceLifecycle::Live)
            .add(worker_off, ResourceLifecycle::Live)
            .build();

        let vars =
            worker_commands_push_env_vars(Some("ax_dep_test"), &stack).expect("token present");

        // Nothing deployment-wide; nothing scoped to the disabled worker.
        assert!(vars.iter().all(|v| {
            v.target_resources == Some(vec!["worker-a".to_string()])
                || v.target_resources == Some(vec!["worker-b".to_string()])
        }));

        // One secret token per command-enabled worker.
        for worker_id in ["worker-a", "worker-b"] {
            let scoped: Vec<_> = vars
                .iter()
                .filter(|v| v.target_resources == Some(vec![worker_id.to_string()]))
                .collect();
            assert_eq!(scoped.len(), 1, "expected one token for {worker_id}");
            assert!(scoped.iter().any(
                |v| v.name == alien_core::ENV_ALIEN_COMMANDS_TOKEN && v.value == "ax_dep_test"
            ));
        }
    }

    fn command_container(id: &str, commands_enabled: bool) -> Container {
        let builder = Container::new(id.to_string())
            .code(ContainerCode::Image {
                image: "container:latest".to_string(),
            })
            .cpu(ResourceSpec {
                min: "0.5".to_string(),
                desired: "1".to_string(),
            })
            .memory(ResourceSpec {
                min: "512Mi".to_string(),
                desired: "1Gi".to_string(),
            })
            .port(8080)
            .permissions("container-execution".to_string());
        if commands_enabled {
            builder.commands_enabled(true).build()
        } else {
            builder.build()
        }
    }

    struct UnresolvableManagementIdentity;

    #[async_trait]
    impl CredentialResolver for UnresolvableManagementIdentity {
        async fn management_external_id(
            &self,
            _: &DeploymentRecord,
        ) -> Result<Option<alien_core::ManagementExternalId>, AlienError> {
            Ok(None)
        }

        async fn resolve(
            &self,
            _: &DeploymentRecord,
        ) -> Result<alien_core::ClientConfig, AlienError> {
            Ok(alien_core::ClientConfig::Test)
        }

        async fn resolve_management_config(
            &self,
            _: alien_core::Platform,
        ) -> Result<Option<alien_core::ManagementConfig>, AlienError> {
            Err(AlienError::new(GenericError {
                message: "AZURE_MANAGEMENT_OIDC_ISSUER is not set".to_string(),
            }))
        }
    }

    struct IssuesExternalId;

    #[async_trait]
    impl CredentialResolver for IssuesExternalId {
        async fn resolve(
            &self,
            _: &DeploymentRecord,
        ) -> Result<alien_core::ClientConfig, AlienError> {
            Ok(alien_core::ClientConfig::Test)
        }

        async fn management_external_id(
            &self,
            _: &DeploymentRecord,
        ) -> Result<Option<alien_core::ManagementExternalId>, AlienError> {
            Ok(Some(
                alien_core::ManagementExternalId::new("0123456789abcdef0123456789ABCDEF").unwrap(),
            ))
        }
    }

    /// A setup the manager runs, as in automatic setup, creates the extension identities, so it
    /// writes the ExternalId the control plane issued into their trust, as a setup the installer
    /// runs does. The value stays off the config any other runner gets.
    #[tokio::test]
    async fn the_runner_config_carries_the_issued_external_id_and_never_serializes_it() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        let manager_config = crate::config::ManagerConfig {
            base_url: Some("https://manager.example.test".to_string()),
            ..Default::default()
        };
        let mut deployment = deployment_record(DeploymentStatus::Pending, None);
        deployment.stack_settings = Some(StackSettings::default());
        for supplied in [false, true] {
            if supplied {
                deployment.deployment_config = Some(
                    DeploymentConfig::builder()
                        .stack_settings(StackSettings::default())
                        .environment_variables(EnvironmentVariablesSnapshot {
                            variables: vec![],
                            hash: "h".to_string(),
                            created_at: "2026-01-01T00:00:00Z".to_string(),
                        })
                        .allow_frozen_changes(false)
                        .external_bindings(Default::default())
                        .build(),
                );
            }
            let config = RunnerConfigSources {
                config: &manager_config,
                credential_resolver: &IssuesExternalId,
                bindings_provider: &None,
                target_bindings_providers: &HashMap::new(),
                commands_keys: None,
            }
            .deployment_config(&deployment, None, None, true)
            .await
            .expect("runner config");
            assert_eq!(
                config.management_external_id.as_ref().map(|id| id.expose()),
                Some("0123456789abcdef0123456789ABCDEF"),
                "supplied config: {supplied}"
            );
            assert!(!serde_json::to_string(&config)
                .unwrap()
                .contains("0123456789abcdef0123456789ABCDEF"));
        }
    }

    struct ExternalIdLookupFails;

    #[async_trait]
    impl CredentialResolver for ExternalIdLookupFails {
        async fn resolve(
            &self,
            _: &DeploymentRecord,
        ) -> Result<alien_core::ClientConfig, AlienError> {
            Ok(alien_core::ClientConfig::Test)
        }

        async fn management_external_id(
            &self,
            _: &DeploymentRecord,
        ) -> Result<Option<alien_core::ManagementExternalId>, AlienError> {
            Err(AlienError::new(GenericError {
                message: "the control plane did not answer".to_string(),
            }))
        }
    }

    /// Only a deployment whose releases list an extension looks up the ExternalId: a plain
    /// stack's config still builds when the lookup would fail, and an extension's fails
    /// naming the lookup.
    #[tokio::test]
    async fn only_a_deployment_with_extensions_looks_up_the_external_id() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        let manager_config = crate::config::ManagerConfig {
            base_url: Some("https://manager.example.test".to_string()),
            ..Default::default()
        };
        let mut deployment = deployment_record(DeploymentStatus::Pending, None);
        deployment.stack_settings = Some(StackSettings::default());
        let sources = RunnerConfigSources {
            config: &manager_config,
            credential_resolver: &ExternalIdLookupFails,
            bindings_provider: &None,
            target_bindings_providers: &HashMap::new(),
            commands_keys: None,
        };
        let stack = Stack::new("plain".to_string()).build();

        let plain = sources
            .deployment_config(&deployment, Some(&stack), None, false)
            .await
            .expect("a plain stack's config");
        assert!(plain.management_external_id.is_none());

        let error = sources
            .deployment_config(&deployment, Some(&stack), None, true)
            .await
            .expect_err("the lookup fails");
        assert!(error.message.contains("ExternalId"), "{}", error.message);
        assert_eq!(
            error.source.as_ref().map(|cause| cause.message.as_str()),
            Some("the control plane did not answer")
        );
    }

    struct ResolvedManagementIdentity;

    #[async_trait]
    impl CredentialResolver for ResolvedManagementIdentity {
        async fn management_external_id(
            &self,
            _: &DeploymentRecord,
        ) -> Result<Option<alien_core::ManagementExternalId>, AlienError> {
            Ok(None)
        }

        async fn resolve(
            &self,
            _: &DeploymentRecord,
        ) -> Result<alien_core::ClientConfig, AlienError> {
            Ok(alien_core::ClientConfig::Test)
        }

        async fn resolve_management_config(
            &self,
            _: alien_core::Platform,
        ) -> Result<Option<alien_core::ManagementConfig>, AlienError> {
            Ok(Some(alien_core::ManagementConfig::Azure(
                alien_core::AzureManagementConfig {
                    managing_tenant_id: "resolved-tenant".to_string(),
                    oidc_issuer: "https://resolved.example.com".to_string(),
                    oidc_subject: "manager".to_string(),
                },
            )))
        }
    }

    /// Rendering without the management identity would drop the setup-owned 'management'
    /// resource, so a failure to resolve it stops a setup render instead of rendering without it.
    /// A Running refresh gets the identity as before (its executor reads it), and runs without it
    /// when it doesn't resolve. Deletion and teardown never read it. A pull Operator turns any
    /// target it receives while Running into an update, so a pull target always renders setup.
    #[tokio::test]
    async fn the_management_identity_is_required_only_to_render_setup() {
        for (status, runner, pull_target) in [
            (DeploymentStatus::Pending, RendersSetup, RendersSetup),
            (
                DeploymentStatus::PreflightsFailed,
                RendersSetup,
                RendersSetup,
            ),
            (DeploymentStatus::InitialSetup, RendersSetup, RendersSetup),
            (
                DeploymentStatus::InitialSetupFailed,
                RendersSetup,
                RendersSetup,
            ),
            (DeploymentStatus::Provisioning, RendersSetup, RendersSetup),
            (
                DeploymentStatus::WaitingForMachines,
                RendersSetup,
                RendersSetup,
            ),
            (
                DeploymentStatus::WaitingForSecrets,
                RendersSetup,
                RendersSetup,
            ),
            (
                DeploymentStatus::ProvisioningFailed,
                RendersSetup,
                RendersSetup,
            ),
            (DeploymentStatus::UpdatePending, RendersSetup, RendersSetup),
            (DeploymentStatus::Updating, RendersSetup, RendersSetup),
            (DeploymentStatus::UpdateFailed, RendersSetup, RendersSetup),
            (DeploymentStatus::Running, Refresh, RendersSetup),
            (DeploymentStatus::RefreshFailed, Refresh, RendersSetup),
            (DeploymentStatus::DeletePending, Unused, Unused),
            (DeploymentStatus::Deleting, Unused, Unused),
            (DeploymentStatus::DeleteFailed, Unused, Unused),
            (DeploymentStatus::TeardownRequired, Unused, Unused),
            (DeploymentStatus::TeardownFailed, Unused, Unused),
            (DeploymentStatus::RetentionRequired, Unused, Unused),
            (DeploymentStatus::Retained, Unused, Unused),
            (DeploymentStatus::Deleted, Unused, Unused),
            (DeploymentStatus::Error, Unused, Unused),
        ] {
            assert_eq!(
                ManagementIdentityUse::of(ManagementRenderer::Runner, status),
                runner,
                "{status:?}"
            );
            assert_eq!(
                ManagementIdentityUse::of(ManagementRenderer::PullTarget, status),
                pull_target,
                "{status:?}"
            );
        }

        for (renderer, status, use_) in [
            (
                ManagementRenderer::Runner,
                DeploymentStatus::UpdatePending,
                RendersSetup,
            ),
            (
                ManagementRenderer::Runner,
                DeploymentStatus::Running,
                Refresh,
            ),
            (
                ManagementRenderer::Runner,
                DeploymentStatus::DeletePending,
                Unused,
            ),
            (
                ManagementRenderer::PullTarget,
                DeploymentStatus::Running,
                RendersSetup,
            ),
            (
                ManagementRenderer::PullTarget,
                DeploymentStatus::DeletePending,
                Unused,
            ),
        ] {
            let deployment = deployment_record(status, None);
            let resolved = resolve_deployment_management_config(
                &ResolvedManagementIdentity,
                &deployment,
                deployment.platform,
                renderer,
            )
            .await
            .expect("resolves");
            assert_eq!(
                resolved.map(
                    |config| serde_json::to_value(config).unwrap()["managingTenantId"].clone()
                ),
                (use_ != Unused).then(|| serde_json::json!("resolved-tenant")),
                "{renderer:?} {status:?}"
            );

            let resolved = resolve_deployment_management_config(
                &UnresolvableManagementIdentity,
                &deployment,
                deployment.platform,
                renderer,
            )
            .await;
            if use_ == RendersSetup {
                let error = resolved.expect_err("a setup render needs the management identity");
                assert_eq!(
                    error.message,
                    format!(
                        "Failed to resolve the {} management identity for deployment {}",
                        deployment.platform, deployment.id
                    )
                );
                assert_eq!(
                    error.source.as_ref().expect("resolver error").message,
                    "AZURE_MANAGEMENT_OIDC_ISSUER is not set"
                );
            } else {
                assert!(
                    resolved.expect("not fatal").is_none(),
                    "{renderer:?} {status:?} runs without the identity"
                );
            }
        }

        // A control plane's per-deployment identity wins; the resolver isn't consulted.
        let recorded = alien_core::ManagementConfig::Azure(alien_core::AzureManagementConfig {
            managing_tenant_id: "managing-tenant".to_string(),
            oidc_issuer: "https://issuer.example.com".to_string(),
            oidc_subject: "manager".to_string(),
        });
        let mut deployment = deployment_record(DeploymentStatus::UpdatePending, None);
        deployment.management_config = Some(recorded.clone());
        for renderer in [ManagementRenderer::Runner, ManagementRenderer::PullTarget] {
            let resolved = resolve_deployment_management_config(
                &UnresolvableManagementIdentity,
                &deployment,
                deployment.platform,
                renderer,
            )
            .await
            .expect("the recorded identity needs no resolver");
            assert_eq!(
                serde_json::to_value(resolved).unwrap(),
                serde_json::to_value(Some(&recorded)).unwrap(),
                "{renderer:?}"
            );
        }
    }

    /// A control plane that supplies the deployment's config can carry the management identity
    /// in it, and each renderer keeps the order it has always used. A runner renders with the
    /// supplied identity ahead of the record's, so a manager whose own resolution fails still
    /// renders the update, without calling the resolver. A pull target is built without the
    /// supplied identity: it uses the record's, else resolves.
    #[tokio::test]
    async fn a_supplied_management_identity_renders_without_the_resolver() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        let identity = |tenant: &str| {
            alien_core::ManagementConfig::Azure(alien_core::AzureManagementConfig {
                managing_tenant_id: tenant.to_string(),
                oidc_issuer: "https://control-plane.example.com".to_string(),
                oidc_subject: "control-plane".to_string(),
            })
        };
        let mut deployment = deployment_record(DeploymentStatus::UpdatePending, None);
        deployment.deployment_config = Some(
            DeploymentConfig::builder()
                .stack_settings(StackSettings::default())
                .management_config(identity("supplied-tenant"))
                .environment_variables(EnvironmentVariablesSnapshot {
                    variables: Vec::new(),
                    hash: String::new(),
                    created_at: String::new(),
                })
                .allow_frozen_changes(false)
                .external_bindings(Default::default())
                .build(),
        );
        let manager_config = crate::config::ManagerConfig::default();
        let sources = RunnerConfigSources {
            config: &manager_config,
            credential_resolver: &UnresolvableManagementIdentity,
            bindings_provider: &None,
            target_bindings_providers: &HashMap::new(),
            commands_keys: None,
        };
        let tenant = |config: Option<alien_core::ManagementConfig>| {
            config.map(|config| serde_json::to_value(config).unwrap()["managingTenantId"].clone())
        };

        // The runner renders with the supplied identity; the resolver isn't called.
        let management_config = resolve_deployment_management_config(
            &UnresolvableManagementIdentity,
            &deployment,
            deployment.platform,
            ManagementRenderer::Runner,
        )
        .await
        .expect("the supplied identity needs no resolver");
        let config = sources
            .deployment_config(&deployment, None, management_config, false)
            .await
            .expect("runner config");
        assert_eq!(
            tenant(config.management_config),
            Some(serde_json::json!("supplied-tenant"))
        );
        // A pull target doesn't carry the supplied identity, so it resolves, and fails.
        let error = resolve_deployment_management_config(
            &UnresolvableManagementIdentity,
            &deployment,
            deployment.platform,
            ManagementRenderer::PullTarget,
        )
        .await
        .expect_err("a pull update needs the identity");
        assert_eq!(
            error.source.expect("resolver error").message,
            "AZURE_MANAGEMENT_OIDC_ISSUER is not set"
        );

        // With the record's identity too, the runner still takes the supplied one and the
        // pull target the record's.
        deployment.management_config = Some(identity("recorded-tenant"));
        for (renderer, expected) in [
            (ManagementRenderer::Runner, "supplied-tenant"),
            (ManagementRenderer::PullTarget, "recorded-tenant"),
        ] {
            let resolved = resolve_deployment_management_config(
                &UnresolvableManagementIdentity,
                &deployment,
                deployment.platform,
                renderer,
            )
            .await
            .expect("no resolver call");
            assert_eq!(
                tenant(resolved),
                Some(serde_json::json!(expected)),
                "{renderer:?}"
            );
        }
        let management_config = resolve_deployment_management_config(
            &UnresolvableManagementIdentity,
            &deployment,
            deployment.platform,
            ManagementRenderer::Runner,
        )
        .await
        .expect("no resolver call");
        let config = sources
            .deployment_config(&deployment, None, management_config, false)
            .await
            .expect("runner config");
        assert_eq!(
            tenant(config.management_config),
            Some(serde_json::json!("supplied-tenant"))
        );
    }

    /// Stack inputs that map to environment variables reach pushed workloads,
    /// as they reach pull targets: a generated secret input lands in the
    /// snapshot for the resources its mapping targets.
    #[test]
    fn push_snapshot_includes_input_environment_mappings() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        let input = serde_json::from_value(serde_json::json!({
            "id": "databasePassword", "kind": "secret", "providedBy": ["developer"],
            "required": true, "label": "Database password", "description": "Generated",
            "generate": {"length": 32},
            "env": [{"name": "DATABASE_PASSWORD", "targetResources": ["api"]}]
        }))
        .unwrap();
        let stack = Stack::new("inputs-stack".to_string())
            .inputs(vec![input])
            .build();
        let mut deployment = deployment_record(DeploymentStatus::Provisioning, None);
        deployment.input_values.insert(
            "databasePassword".to_string(),
            serde_json::json!("generated-value"),
        );

        let snapshot = deployment_environment_variables(
            &crate::config::ManagerConfig::default(),
            &deployment,
            Some(&stack),
            None,
        )
        .expect("snapshot");

        let variable = snapshot
            .variables
            .iter()
            .find(|variable| variable.name == "DATABASE_PASSWORD")
            .expect("the input's mapping is in the snapshot");
        assert_eq!(variable.value, "generated-value");
        assert_eq!(variable.var_type, EnvironmentVariableType::Secret);
        assert_eq!(variable.target_resources, Some(vec!["api".to_string()]));
    }

    fn plain_input(id: &str, variable: &str) -> alien_core::StackInputDefinition {
        serde_json::from_value(serde_json::json!({
            "id": id, "kind": "string", "providedBy": ["deployer"], "required": false,
            "label": id, "description": id, "env": [{"name": variable}]
        }))
        .unwrap()
    }

    fn user_variable(name: &str, value: &str) -> EnvironmentVariable {
        EnvironmentVariable {
            name: name.to_string(),
            value: value.to_string(),
            var_type: EnvironmentVariableType::Plain,
            target_resources: None,
        }
    }

    /// An embedder that resolves inputs itself puts every mapped variable in
    /// the deployment's own variables. Its snapshot is the one a push built
    /// before inputs resolved here (no stack inputs considered), hash
    /// included, so a manager upgrade changes no workload.
    #[test]
    fn push_snapshot_is_unchanged_when_the_deployment_carries_every_mapped_variable() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        let stack = Stack::new("inputs-stack".to_string())
            .inputs(vec![
                plain_input("region", "APP_REGION"),
                plain_input("tier", "APP_TIER"),
            ])
            .build();
        let mut deployment = deployment_record(DeploymentStatus::Running, None);
        deployment.user_environment_variables = Some(vec![
            user_variable("APP_TIER", "resolved-by-embedder"),
            user_variable("OTHER", "x"),
            user_variable("APP_REGION", "eu"),
        ]);
        // A stored answer that differs from the carried variable doesn't win.
        deployment
            .input_values
            .insert("tier".to_string(), serde_json::json!("stored-answer"));
        let config = crate::config::ManagerConfig::default();

        let with_inputs =
            deployment_environment_variables(&config, &deployment, Some(&stack), None).unwrap();
        // The old push path: the deployment's identity, then its own variables
        // as carried, hashed name=value per line.
        let mut expected = vec![
            user_variable(ENV_ALIEN_DEPLOYMENT_ID, &deployment.id),
            user_variable(ENV_ALIEN_DEPLOYMENT_NAME, &deployment.name),
        ];
        expected.extend(deployment.user_environment_variables.clone().unwrap());
        assert_eq!(with_inputs.variables, expected);
        assert_eq!(
            with_inputs.hash,
            alien_deployment::environment_snapshot_hash(&expected).unwrap()
        );
    }

    /// Skipping one input leaves the others as the strict resolver has them:
    /// an input that maps one name twice is skipped on its own, and an input
    /// gated by another input's answer still sees that answer.
    #[test]
    fn push_snapshot_skips_only_the_input_that_does_not_resolve() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        let mut twice = plain_input("twice", "TWICE");
        twice.env.push(twice.env[0].clone());
        let enabled = alien_core::StackInputDefinition::deployer_boolean(
            "enabled",
            "Enabled",
            "Gates the next input",
            Some(false),
        );
        let mut gated = plain_input("gated", "GATED");
        gated.when = Some(alien_core::StackInputCondition {
            input: "enabled".to_string(),
            equals: true,
        });
        let stack = Stack::new("inputs-stack".to_string())
            .inputs(vec![twice, enabled, gated])
            .build();
        let mut deployment = deployment_record(DeploymentStatus::Running, None);
        for (id, value) in [
            ("twice", serde_json::json!("x")),
            ("enabled", serde_json::json!(true)),
            ("gated", serde_json::json!("on")),
        ] {
            deployment.input_values.insert(id.to_string(), value);
        }

        let snapshot = deployment_environment_variables(
            &crate::config::ManagerConfig::default(),
            &deployment,
            Some(&stack),
            None,
        )
        .unwrap();

        assert!(!snapshot.variables.iter().any(|v| v.name == "TWICE"));
        let gated = snapshot
            .variables
            .iter()
            .find(|v| v.name == "GATED")
            .expect("the gate's answer still applies");
        assert_eq!(gated.value, "on");
    }

    fn mapped_input(
        id: &str,
        kind: &str,
        mappings: &[(&str, Option<&[&str]>)],
    ) -> alien_core::StackInputDefinition {
        let env: Vec<_> = mappings
            .iter()
            .map(|(name, targets)| match targets {
                Some(targets) => serde_json::json!({"name": name, "targetResources": targets}),
                None => serde_json::json!({"name": name}),
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "id": id, "kind": kind, "providedBy": ["deployer"], "required": false,
            "label": id, "description": id, "env": env
        }))
        .unwrap()
    }

    fn deployment_with_inputs(values: &[(&str, &str)]) -> DeploymentRecord {
        let mut deployment = deployment_record(DeploymentStatus::Running, None);
        for (id, value) in values {
            deployment
                .input_values
                .insert(id.to_string(), serde_json::json!(value));
        }
        deployment
    }

    fn push_variables(stack: &Stack, deployment: &DeploymentRecord) -> Vec<EnvironmentVariable> {
        deployment_environment_variables(
            &crate::config::ManagerConfig::default(),
            deployment,
            Some(stack),
            None,
        )
        .expect("a push snapshot never fails on inputs")
        .variables
    }

    /// The values `workload` gets for `name`, as `inject_into_environment` filters them.
    fn values_for(variables: &[EnvironmentVariable], workload: &str, name: &str) -> Vec<String> {
        variables
            .iter()
            .filter(|variable| variable.name == name)
            .filter(|variable| {
                alien_core::environment_variable_applies(&variable.target_resources, workload)
            })
            .map(|variable| variable.value.clone())
            .collect()
    }

    /// Two inputs may give one variable name to different workloads: each
    /// workload gets its own value, and the inputs' other mappings apply too.
    #[test]
    fn each_workload_gets_its_own_value_of_a_variable_two_inputs_map() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        for kind in ["secret", "string"] {
            let stack = Stack::new("inputs-stack".to_string())
                .inputs(vec![
                    mapped_input("collectorKey", kind, &[("API_KEY", Some(&["collector"]))]),
                    mapped_input(
                        "webKey",
                        kind,
                        &[
                            ("API_KEY", Some(&["web"])),
                            ("UPSTREAM_KEY", Some(&["collector"])),
                        ],
                    ),
                ])
                .build();
            let deployment =
                deployment_with_inputs(&[("collectorKey", "for-collector"), ("webKey", "for-web")]);

            let push = push_variables(&stack, &deployment);
            let pull = super::resolve_input_environment(&stack, &deployment)
                .expect("the targets don't overlap");
            for variables in [&push, &pull] {
                assert_eq!(
                    values_for(variables, "collector", "API_KEY"),
                    ["for-collector"]
                );
                assert_eq!(values_for(variables, "web", "API_KEY"), ["for-web"]);
                assert_eq!(
                    values_for(variables, "collector", "UPSTREAM_KEY"),
                    ["for-web"]
                );
                assert!(values_for(variables, "web", "UPSTREAM_KEY").is_empty());
                assert!(values_for(variables, "other", "API_KEY").is_empty());
            }
        }
    }

    /// The deployment's own variable keeps its workloads; a mapping of the
    /// same name on other workloads still applies.
    #[test]
    fn an_own_variable_replaces_only_the_mappings_on_its_workloads() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        let stack = Stack::new("inputs-stack".to_string())
            .inputs(vec![
                mapped_input(
                    "collectorKey",
                    "string",
                    &[("API_KEY", Some(&["collector"]))],
                ),
                mapped_input("webKey", "string", &[("API_KEY", Some(&["web"]))]),
            ])
            .build();
        let mut deployment =
            deployment_with_inputs(&[("collectorKey", "for-collector"), ("webKey", "for-web")]);
        deployment.user_environment_variables = Some(vec![EnvironmentVariable {
            target_resources: Some(vec!["web".to_string()]),
            ..user_variable("API_KEY", "own")
        }]);

        let push = push_variables(&stack, &deployment);
        let pull = super::resolve_input_environment(&stack, &deployment).unwrap();
        for variables in [&push, &pull] {
            assert_eq!(values_for(variables, "web", "API_KEY"), ["own"]);
            assert_eq!(
                values_for(variables, "collector", "API_KEY"),
                ["for-collector"]
            );
        }

        // Two own variables that together reach every workload of a mapping replace it.
        let own = |target: &str| EnvironmentVariable {
            target_resources: Some(vec![target.to_string()]),
            ..user_variable("API_KEY", "own")
        };
        let both = Stack::new("inputs-stack".to_string())
            .inputs(vec![mapped_input(
                "webKey",
                "string",
                &[("API_KEY", Some(&["web", "collector"]))],
            )])
            .build();
        deployment.user_environment_variables = Some(vec![own("web"), own("collector")]);
        assert_eq!(super::inputs_not_applied(&both, &deployment), None);
        deployment.user_environment_variables = Some(vec![own("web")]);
        assert!(super::inputs_not_applied(&both, &deployment).is_some());
    }

    /// Inputs that give one workload two values of a variable fail a pull
    /// target, but never a push: both inputs are skipped (neither value wins)
    /// and every other input still resolves.
    #[test]
    fn push_snapshot_skips_inputs_that_map_one_variable_to_one_workload_twice() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        for (primary, secondary) in [
            (None, None),
            (None, Some(&["api"][..])),
            (Some(&["api"][..]), Some(&["web", "ap*"][..])),
        ] {
            let stack = Stack::new("inputs-stack".to_string())
                .inputs(vec![
                    mapped_input("primary", "string", &[("SHARED", primary)]),
                    mapped_input(
                        "secondary",
                        "string",
                        &[("SHARED", secondary), ("SECOND", None)],
                    ),
                    plain_input("region", "APP_REGION"),
                ])
                .build();
            let deployment =
                deployment_with_inputs(&[("primary", "a"), ("secondary", "b"), ("region", "eu")]);

            assert!(
                super::resolve_input_environment(&stack, &deployment).is_err(),
                "the strict resolver refuses this stack"
            );
            let variables = push_variables(&stack, &deployment);

            assert!(!variables.iter().any(|v| v.name == "SHARED"));
            assert!(
                !variables.iter().any(|v| v.name == "SECOND"),
                "a running workload must not change because of a conflict"
            );
            assert_eq!(values_for(&variables, "api", "APP_REGION"), ["eu"]);
        }
    }

    /// A control plane's config carries its own copy of the deployment's
    /// variables. The runner config replaces it with the manager's snapshot:
    /// the identity and command variables plus the deployment's own.
    #[tokio::test]
    async fn runner_config_replaces_control_plane_snapshot_with_manager_variables() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        let daemon = Daemon::new("debug-daemon".to_string())
            .code(DaemonCode::Image {
                image: "daemon:latest".to_string(),
            })
            .permissions("daemon-execution".to_string())
            .commands_enabled(true)
            .build();
        let stack = Stack::new("manager-platform-config-stack".to_string())
            .add(daemon, ResourceLifecycle::Live)
            .build();
        let user_variable = EnvironmentVariable {
            name: "LOG_LEVEL".to_string(),
            value: "debug".to_string(),
            var_type: EnvironmentVariableType::Plain,
            target_resources: None,
        };
        let provided_config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![user_variable.clone()],
                hash: "control-plane-snapshot".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
            })
            .allow_frozen_changes(false)
            .external_bindings(Default::default())
            .build();
        let mut deployment = deployment_record(DeploymentStatus::UpdatePending, None);
        deployment.deployment_token = Some("ax_dep_test".to_string());
        deployment.user_environment_variables = Some(vec![user_variable.clone()]);
        deployment.deployment_config = Some(provided_config);

        let state_dir = TempDir::new().expect("temp dir");
        let manager_config = crate::config::ManagerConfig {
            base_url: Some("https://manager.example.test".to_string()),
            response_signing_key: b"runner-config-signing-key".to_vec(),
            ..Default::default()
        };
        let credential_resolver = crate::providers::local_credentials::LocalCredentialResolver::new(
            state_dir.path().to_path_buf(),
        );
        let token_store = token_store_in(state_dir.path()).await;
        let log_buffer = crate::dev::LogBuffer::new();
        let config = RunnerConfigSources {
            config: &manager_config,
            credential_resolver: &credential_resolver,
            bindings_provider: &None,
            target_bindings_providers: &HashMap::new(),
            commands_keys: Some(crate::auth::commands_key::CommandsKeyStores {
                signing_key: &manager_config.response_signing_key,
                token_store: token_store.as_ref(),
                log_buffer: &log_buffer,
            }),
        }
        .deployment_config(&deployment, Some(&stack), None, false)
        .await
        .expect("runner config");
        // The daemon was built before capability files: it gets the commands
        // key, not the deployment token.
        let commands_key = receiver_environment(&config, "debug-daemon")
            .remove(ENV_ALIEN_COMMANDS_TOKEN)
            .expect("commands key");
        assert!(commands_key.starts_with("ax_cmds_"), "{commands_key}");

        let scoped = Some(vec!["debug-daemon".to_string()]);
        let variable =
            |name: &str, value: &str, var_type, target_resources: &Option<Vec<String>>| {
                EnvironmentVariable {
                    name: name.to_string(),
                    value: value.to_string(),
                    var_type,
                    target_resources: target_resources.clone(),
                }
            };
        assert_eq!(
            config.environment_variables.variables,
            vec![
                variable(
                    ENV_ALIEN_DEPLOYMENT_ID,
                    "dep_test",
                    EnvironmentVariableType::Plain,
                    &None
                ),
                variable(
                    ENV_ALIEN_DEPLOYMENT_NAME,
                    "test",
                    EnvironmentVariableType::Plain,
                    &None
                ),
                variable(
                    ENV_ALIEN_COMMANDS_URL,
                    "https://manager.example.test/v1",
                    EnvironmentVariableType::Plain,
                    &scoped,
                ),
                variable(
                    ENV_ALIEN_COMMANDS_TOKEN,
                    &commands_key,
                    EnvironmentVariableType::Secret,
                    &scoped,
                ),
                variable(
                    ENV_ALIEN_COMMANDS_TARGET_RESOURCE_TYPE,
                    "daemon",
                    EnvironmentVariableType::Plain,
                    &scoped,
                ),
                variable(
                    ENV_ALIEN_COMMANDS_TARGET_RESOURCE_ID,
                    "debug-daemon",
                    EnvironmentVariableType::Plain,
                    &scoped,
                ),
                user_variable,
            ]
        );
        assert_ne!(config.environment_variables.hash, "control-plane-snapshot");
        assert_eq!(config.deployment_name.as_deref(), Some("test"));
        assert_eq!(config.deployment_token.as_deref(), Some("ax_dep_test"));
        assert_eq!(
            config.manager_url.as_deref(),
            Some("https://manager.example.test")
        );
    }

    /// A Container on a cluster whose machines hold a runtime identity
    /// gets no deployment token: its machine writes a short-lived command
    /// credential into the files its environment names. A Container on a
    /// cluster not yet migrated keeps the token until that cluster moves.
    #[tokio::test]
    async fn container_on_a_machine_with_identity_gets_no_deployment_token() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        let mut api = command_container("api", true);
        api.cluster = Some("compute".to_string());
        api.commands_capability_file = true;
        // Built before capability files: same cluster, but its receiver needs the token.
        let mut old_build = command_container("old-build", true);
        old_build.cluster = Some("compute".to_string());
        let mut legacy = command_container("legacy", true);
        legacy.cluster = Some("old".to_string());
        legacy.commands_capability_file = true;
        let stack = Stack::new("machine-commands-stack".to_string())
            .add(api, ResourceLifecycle::Live)
            .add(old_build, ResourceLifecycle::Live)
            .add(legacy, ResourceLifecycle::Live)
            .build();
        let cluster = |runtime_identity| alien_core::HorizonClusterConfig {
            machine_url: None,
            cluster_id: "cluster".to_string(),
            management_token: "hm_test".to_string(),
            runtime_identity,
            horizon_machine_image: None,
        };
        let backend = alien_core::ComputeBackend::Horizon(alien_core::HorizonConfig {
            url: "https://machines.example.test".to_string(),
            horizon_machine_image: None,
            clusters: HashMap::from([
                (
                    "compute".to_string(),
                    cluster(Some(alien_core::MachineRuntimeIdentity {
                        exchange_url: "https://manager.example.test/v1/identity/exchange"
                            .to_string(),
                        deployment_id: "dep_test".to_string(),
                        audience: "https://manager.example.test".to_string(),
                    })),
                ),
                ("old".to_string(), cluster(None)),
            ]),
        });
        let mut deployment = deployment_record(DeploymentStatus::UpdatePending, None);
        deployment.deployment_token = Some("ax_dep_test".to_string());
        deployment.deployment_config = Some(
            DeploymentConfig::builder()
                .stack_settings(StackSettings::default())
                .environment_variables(EnvironmentVariablesSnapshot {
                    variables: Vec::new(),
                    hash: "control-plane-snapshot".to_string(),
                    created_at: "2026-01-01T00:00:00Z".to_string(),
                })
                .allow_frozen_changes(false)
                .external_bindings(Default::default())
                .compute_backend(backend)
                .build(),
        );
        let state_dir = TempDir::new().expect("temp dir");
        let manager_config = crate::config::ManagerConfig {
            base_url: Some("https://manager.example.test".to_string()),
            response_signing_key: b"identity-test-signing-key".to_vec(),
            ..Default::default()
        };
        let credential_resolver = crate::providers::local_credentials::LocalCredentialResolver::new(
            state_dir.path().to_path_buf(),
        );
        let token_store = token_store_in(state_dir.path()).await;
        let log_buffer = crate::dev::LogBuffer::new();
        let sources = RunnerConfigSources {
            config: &manager_config,
            credential_resolver: &credential_resolver,
            bindings_provider: &None,
            target_bindings_providers: &HashMap::new(),
            commands_keys: Some(crate::auth::commands_key::CommandsKeyStores {
                signing_key: &manager_config.response_signing_key,
                token_store: token_store.as_ref(),
                log_buffer: &log_buffer,
            }),
        };
        let environment_of = |config: &DeploymentConfig, resource_id: &str| {
            config
                .environment_variables
                .variables
                .iter()
                .filter(|variable| {
                    variable
                        .target_resources
                        .as_ref()
                        .map_or(true, |targets| targets.iter().any(|id| id == resource_id))
                })
                .map(|variable| (variable.name.clone(), variable.value.clone()))
                .collect::<HashMap<_, _>>()
        };

        let config = sources
            .deployment_config(&deployment, Some(&stack), None, false)
            .await
            .expect("runner config");
        let api = environment_of(&config, "api");
        assert!(
            api.values().all(|value| !value.starts_with("ax_dep_")),
            "a Container on a machine with identity must not hold a deployment token: {api:?}"
        );
        assert!(!api.contains_key(ENV_ALIEN_COMMANDS_TOKEN));
        assert_eq!(
            api.get("ALIEN_COMMANDS_CAPABILITY_FILE")
                .map(String::as_str),
            Some("/var/run/alien-runtime/commands.json")
        );
        assert_eq!(
            api.get("ALIEN_COMMANDS_TOKEN_FILE").map(String::as_str),
            Some("/var/run/alien-runtime/commands.token")
        );
        assert_eq!(
            api.get(ENV_ALIEN_COMMANDS_TARGET_RESOURCE_ID)
                .map(String::as_str),
            Some("api")
        );
        assert_eq!(
            api.get(ENV_ALIEN_COMMANDS_URL).map(String::as_str),
            Some("https://manager.example.test/v1")
        );
        let old_build = environment_of(&config, "old-build");
        assert!(
            old_build
                .get(ENV_ALIEN_COMMANDS_TOKEN)
                .is_some_and(|key| key.starts_with("ax_cmds_")),
            "an older receiver on an identity cluster gets the commands key, not the token: {old_build:?}"
        );
        assert!(!old_build.contains_key("ALIEN_COMMANDS_CAPABILITY_FILE"));
        let legacy = environment_of(&config, "legacy");
        assert!(
            legacy
                .get(ENV_ALIEN_COMMANDS_TOKEN)
                .is_some_and(|key| key.starts_with("ax_cmds_")),
            "a cluster without machine identity gets the commands key until it migrates: {legacy:?}"
        );
        assert!(!legacy.contains_key("ALIEN_COMMANDS_CAPABILITY_FILE"));

        // horizond has no Azure proof, so an Azure machine never writes the
        // files. Its Container gets the commands key or commands stop for it.
        deployment.platform = Platform::Azure;
        let azure = sources
            .deployment_config(&deployment, Some(&stack), None, false)
            .await
            .expect("azure runner config");
        let azure_api = environment_of(&azure, "api");
        assert!(azure_api
            .get(ENV_ALIEN_COMMANDS_TOKEN)
            .is_some_and(|key| key.starts_with("ax_cmds_")));
        assert!(!azure_api.contains_key("ALIEN_COMMANDS_CAPABILITY_FILE"));

        // `alien dev` follows the same rule: a commands key, never the token.
        deployment.platform = Platform::Local;
        let local = sources
            .deployment_config(&deployment, Some(&stack), None, false)
            .await
            .expect("local runner config");
        assert!(environment_of(&local, "api")
            .get(ENV_ALIEN_COMMANDS_TOKEN)
            .is_some_and(|key| key.starts_with("ax_cmds_")));
    }

    /// The environment the manager's own push model gives a stack with one
    /// receiver built before capability files and one that reads the
    /// capability file, both on a cluster whose machines hold a runtime
    /// identity.
    async fn push_model_environment(
        platform: Platform,
        deployment_token: Option<&str>,
    ) -> (
        Result<DeploymentConfig, AlienError>,
        Arc<crate::stores::sqlite::SqliteTokenStore>,
        TempDir,
    ) {
        alien_deployment::set_ephemeral_secrets_digest_key();
        let mut marked = command_container("marked", true);
        marked.cluster = Some("compute".to_string());
        marked.commands_capability_file = true;
        let mut unmarked = command_container("unmarked", true);
        unmarked.cluster = Some("compute".to_string());
        let stack = Stack::new("push-model-commands-stack".to_string())
            .add(marked, ResourceLifecycle::Live)
            .add(unmarked, ResourceLifecycle::Live)
            .build();
        let backend = alien_core::ComputeBackend::Horizon(alien_core::HorizonConfig {
            url: "https://machines.example.test".to_string(),
            horizon_machine_image: None,
            clusters: HashMap::from([(
                "compute".to_string(),
                alien_core::HorizonClusterConfig {
                    machine_url: None,
                    cluster_id: "cluster".to_string(),
                    management_token: "hm_test".to_string(),
                    runtime_identity: Some(alien_core::MachineRuntimeIdentity {
                        exchange_url: "https://manager.example.test/v1/identity/exchange"
                            .to_string(),
                        deployment_id: "dep_test".to_string(),
                        audience: "https://manager.example.test".to_string(),
                    }),
                    horizon_machine_image: None,
                },
            )]),
        });
        let mut deployment = deployment_record(DeploymentStatus::UpdatePending, None);
        deployment.platform = platform;
        deployment.deployment_token = deployment_token.map(str::to_string);
        deployment.deployment_config = Some(
            DeploymentConfig::builder()
                .stack_settings(StackSettings::default())
                .environment_variables(EnvironmentVariablesSnapshot {
                    variables: Vec::new(),
                    hash: "control-plane-snapshot".to_string(),
                    created_at: "2026-01-01T00:00:00Z".to_string(),
                })
                .allow_frozen_changes(false)
                .external_bindings(Default::default())
                .compute_backend(backend)
                .build(),
        );
        let dir = TempDir::new().expect("temp dir");
        let db = Arc::new(
            crate::stores::sqlite::SqliteDatabase::new(
                &dir.path().join("manager.db").to_string_lossy(),
            )
            .await
            .expect("database"),
        );
        let token_store = Arc::new(crate::stores::sqlite::SqliteTokenStore::new(db));
        let log_buffer = crate::dev::LogBuffer::new();
        let manager_config = crate::config::ManagerConfig {
            base_url: Some("https://manager.example.test".to_string()),
            response_signing_key: b"push-model-signing-key".to_vec(),
            ..Default::default()
        };
        let credential_resolver = crate::providers::local_credentials::LocalCredentialResolver::new(
            dir.path().to_path_buf(),
        );
        let config = RunnerConfigSources {
            config: &manager_config,
            credential_resolver: &credential_resolver,
            bindings_provider: &None,
            target_bindings_providers: &HashMap::new(),
            commands_keys: Some(crate::auth::commands_key::CommandsKeyStores {
                signing_key: &manager_config.response_signing_key,
                token_store: token_store.as_ref(),
                log_buffer: &log_buffer,
            }),
        }
        .deployment_config(&deployment, Some(&stack), None, false)
        .await;
        (config, token_store, dir)
    }

    async fn token_store_in(dir: &std::path::Path) -> Arc<crate::stores::sqlite::SqliteTokenStore> {
        let db = Arc::new(
            crate::stores::sqlite::SqliteDatabase::new(&dir.join("tokens.db").to_string_lossy())
                .await
                .expect("database"),
        );
        Arc::new(crate::stores::sqlite::SqliteTokenStore::new(db))
    }

    fn receiver_environment(
        config: &DeploymentConfig,
        resource_id: &str,
    ) -> HashMap<String, String> {
        config
            .environment_variables
            .variables
            .iter()
            .filter(|variable| {
                variable
                    .target_resources
                    .as_ref()
                    .is_none_or(|targets| targets.iter().any(|id| id == resource_id))
            })
            .map(|variable| (variable.name.clone(), variable.value.clone()))
            .collect()
    }

    /// A receiver built before capability files gets the commands-only key,
    /// never the deployment token, and the key is one the manager accepts.
    #[tokio::test]
    async fn push_model_gives_an_unmarked_receiver_the_commands_key_not_the_deployment_token() {
        let (config, token_store, _dir) =
            push_model_environment(Platform::Aws, Some("ax_dep_test")).await;
        let config = config.expect("runner config");
        let unmarked = receiver_environment(&config, "unmarked");
        let key = unmarked
            .get(ENV_ALIEN_COMMANDS_TOKEN)
            .expect("an unmarked receiver needs ALIEN_COMMANDS_TOKEN");
        assert!(key.starts_with("ax_cmds_"), "got {key}");
        assert!(unmarked.values().all(|value| !value.starts_with("ax_dep_")));
        let record = crate::traits::TokenStore::validate_token(
            token_store.as_ref(),
            &crate::ids::sha256_hash(key),
        )
        .await
        .unwrap()
        .expect("the manager accepts the key it handed out");
        assert_eq!(record.deployment_id.as_deref(), Some("dep_test"));
    }

    /// A deployment with no deployment token on record still deploys an
    /// unmarked receiver.
    #[tokio::test]
    async fn push_model_deploys_an_unmarked_receiver_without_a_deployment_token() {
        let (config, _token_store, _dir) = push_model_environment(Platform::Aws, None).await;
        let config = config.expect("no COMMAND_TOKEN_MISSING without a deployment token");
        let unmarked = receiver_environment(&config, "unmarked");
        assert!(unmarked
            .get(ENV_ALIEN_COMMANDS_TOKEN)
            .is_some_and(|key| key.starts_with("ax_cmds_")));
    }

    /// A receiver that reads the capability file but runs where no machine
    /// writes the file (Kubernetes push, Azure, `alien dev`) gets the commands
    /// key, never the deployment token.
    #[tokio::test]
    async fn push_model_gives_a_marked_receiver_without_machine_files_the_commands_key() {
        for platform in [Platform::Kubernetes, Platform::Azure, Platform::Local] {
            let (config, _token_store, _dir) =
                push_model_environment(platform, Some("ax_dep_test")).await;
            let config = config.expect("runner config");
            let marked = receiver_environment(&config, "marked");
            let key = marked
                .get(ENV_ALIEN_COMMANDS_TOKEN)
                .unwrap_or_else(|| panic!("{platform:?}: the receiver needs a commands token"));
            assert!(key.starts_with("ax_cmds_"), "{platform:?}: got {key}");
            assert!(
                marked.values().all(|value| !value.starts_with("ax_dep_")),
                "{platform:?}: {marked:?}"
            );
        }
    }

    /// A receiver that reads the capability file gets the file and no token.
    #[tokio::test]
    async fn push_model_gives_a_marked_receiver_only_the_capability_file() {
        let (config, _token_store, _dir) =
            push_model_environment(Platform::Aws, Some("ax_dep_test")).await;
        let config = config.expect("runner config");
        let marked = receiver_environment(&config, "marked");
        assert!(!marked.contains_key(ENV_ALIEN_COMMANDS_TOKEN));
        assert!(marked.values().all(|value| !value.starts_with("ax_")));
        assert_eq!(
            marked
                .get("ALIEN_COMMANDS_CAPABILITY_FILE")
                .map(String::as_str),
            Some("/var/run/alien-runtime/commands.json")
        );
    }

    #[test]
    fn commands_receiver_env_vars_scopes_contract_per_command_enabled_container_and_daemon() {
        let container = command_container("container-a", true);
        let daemon = Daemon::new("daemon-b".to_string())
            .code(DaemonCode::Image {
                image: "daemon:latest".to_string(),
            })
            .permissions("daemon-execution".to_string())
            .commands_enabled(true)
            .build();
        // Commands-disabled container: must get NOTHING.
        let container_off = command_container("container-off", false);
        // Commands-enabled Worker uses runtime push, never the receiver
        // contract, and must not be a receiver scope target.
        let worker = Worker::new("worker-c".to_string())
            .code(WorkerCode::Image {
                image: "worker:latest".to_string(),
            })
            .permissions("execution".to_string())
            .commands_enabled(true)
            .build();
        let stack = Stack::new("manager-receiver-stack".to_string())
            .add(container, ResourceLifecycle::Live)
            .add(daemon, ResourceLifecycle::Live)
            .add(container_off, ResourceLifecycle::Live)
            .add(worker, ResourceLifecycle::Live)
            .build();

        let mut deployment = deployment_record(DeploymentStatus::UpdatePending, None);
        deployment.deployment_token = Some("ax_dep_test".to_string());
        let vars = commands_receiver_env_vars(
            "https://manager.example.test/v1".to_string(),
            &deployment,
            &stack,
            Some("ax_cmds_test"),
        )
        .expect("token present");

        // Every var scoped to exactly one command-enabled Container/Daemon; the
        // disabled container and the worker are never scope targets.
        assert!(vars.iter().all(|v| {
            v.target_resources == Some(vec!["container-a".to_string()])
                || v.target_resources == Some(vec!["daemon-b".to_string()])
        }));
        // No deployment-wide DEPLOYMENT_ID is re-emitted here.
        assert!(!vars
            .iter()
            .any(|v| v.name == alien_core::ENV_ALIEN_DEPLOYMENT_ID));

        for (resource_id, expected_type) in [("container-a", "container"), ("daemon-b", "daemon")] {
            let scoped: Vec<_> = vars
                .iter()
                .filter(|v| v.target_resources == Some(vec![resource_id.to_string()]))
                .collect();
            assert_eq!(
                scoped.len(),
                4,
                "expected 4 receiver vars for {resource_id}"
            );
            assert!(scoped.iter().any(|v| {
                v.name == alien_core::ENV_ALIEN_COMMANDS_URL
                    && v.value == "https://manager.example.test/v1"
            }));
            assert!(scoped
                .iter()
                .any(|v| v.name == alien_core::ENV_ALIEN_COMMANDS_TOKEN
                    && v.value == "ax_cmds_test"
                    && v.var_type == alien_core::EnvironmentVariableType::Secret));
            assert!(scoped.iter().any(|v| {
                v.name == alien_core::ENV_ALIEN_COMMANDS_TARGET_RESOURCE_ID
                    && v.value == resource_id
            }));
            assert!(scoped.iter().any(|v| {
                v.name == alien_core::ENV_ALIEN_COMMANDS_TARGET_RESOURCE_TYPE
                    && v.value == expected_type
            }));
        }
    }
}

fn needs_provision_capability(status: DeploymentStatus) -> bool {
    matches!(
        status,
        DeploymentStatus::Pending | DeploymentStatus::PreflightsFailed
    )
}

fn deployment_record_error(error: &Option<serde_json::Value>) -> Option<AlienError> {
    let error = error
        .clone()
        .and_then(|value| serde_json::from_value::<AlienError>(value).ok());
    alien_deployment::deployment_state_error_from_headline(error)
}

/// Parse a status string (kebab-case, as stored in the DB) to `DeploymentStatus`.
fn parse_status(status: &str) -> DeploymentStatus {
    match status {
        "pending" => DeploymentStatus::Pending,
        "preflights-failed" => DeploymentStatus::PreflightsFailed,
        "initial-setup" => DeploymentStatus::InitialSetup,
        "initial-setup-failed" => DeploymentStatus::InitialSetupFailed,
        "provisioning" => DeploymentStatus::Provisioning,
        "waiting-for-machines" => DeploymentStatus::WaitingForMachines,
        "waiting-for-secrets" => DeploymentStatus::WaitingForSecrets,
        "provisioning-failed" => DeploymentStatus::ProvisioningFailed,
        "running" => DeploymentStatus::Running,
        "refresh-failed" => DeploymentStatus::RefreshFailed,
        "update-pending" => DeploymentStatus::UpdatePending,
        "updating" => DeploymentStatus::Updating,
        "update-failed" => DeploymentStatus::UpdateFailed,
        "delete-pending" => DeploymentStatus::DeletePending,
        "deleting" => DeploymentStatus::Deleting,
        "delete-failed" => DeploymentStatus::DeleteFailed,
        "teardown-required" => DeploymentStatus::TeardownRequired,
        "teardown-failed" => DeploymentStatus::TeardownFailed,
        "retention-required" => DeploymentStatus::RetentionRequired,
        "retained" => DeploymentStatus::Retained,
        "deleted" => DeploymentStatus::Deleted,
        "error" => DeploymentStatus::Error,
        _ => {
            error!(
                status = status,
                "Unknown deployment status, treating as error to prevent unintended redeployment"
            );
            DeploymentStatus::Error
        }
    }
}

#[cfg(all(test, feature = "sqlite"))]
#[path = "deployment_extension_tests.rs"]
mod extension_controller_tests;

#[cfg(all(test, feature = "sqlite"))]
#[path = "deployment_parity_tests.rs"]
mod parity_tests;

#[cfg(all(test, feature = "sqlite"))]
#[path = "deployment_inputs_tests.rs"]
mod inputs_tests;
