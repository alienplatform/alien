//! Sync loop - syncs state with Manager
//!
//! This loop exchanges state with the Manager:
//! - Reports: current deployment state (includes current_release and target_release)
//! - Receives: target deployment (release info + config)
//!
//! When approval_mode is Manual, new targets create approval records
//! that must be approved before deployment proceeds.

use super::observed_release::{observed_application, single_observed_version};
use crate::db::{Approval, ApprovalStatus};
use crate::{OperatorConfig, OperatorState};
use alien_core::{
    sync::{
        OperatorCapabilityReport, OperatorCapabilityState, OperatorImageReport, SyncInput,
        SyncRequest, SyncResponse,
    },
    DeploymentStatus, ObservedInventoryBatch, Platform,
};
use alien_deployment::run_observe_pass;
use alien_error::{AlienError, Context, IntoAlienError};
use chrono::Utc;
use reqwest::Client;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

/// Run the sync loop
///
/// This loop:
/// 1. Gets current state from local database
/// 2. Sends state to Management server
/// 3. Receives target release and config
/// 4. Stores in local database for deployment loop
/// 5. Creates approval record if manual approval is required
pub async fn run_sync_loop(state: Arc<OperatorState>) {
    run_sync_loop_with_command_address_support(state, false, None).await;
}

/// Run the sync loop with capabilities declared by injected runtime loops.
///
/// Kept crate-private so the public `run_sync_loop` API remains compatible;
/// the full operator entry point derives this value from the actual operations
/// receiver before moving it into its task.
pub(crate) async fn run_sync_loop_with_command_address_support(
    state: Arc<OperatorState>,
    operations_command_address_v1: bool,
    operator_image: Option<OperatorImageReport>,
) {
    let interval = Duration::from_secs(state.config.sync_interval_seconds);

    let sync_config = match &state.config.sync {
        Some(config) => config,
        None => {
            error!("Sync configuration not provided, sync loop cannot run");
            return;
        }
    };

    // Create authenticated client
    let client = match create_authenticated_client(&sync_config.token) {
        Ok(c) => c,
        Err(e) => {
            error!(error = %e, "Failed to create authenticated client");
            return;
        }
    };

    info!(
        interval_seconds = state.config.sync_interval_seconds,
        "Starting sync loop"
    );

    loop {
        match sync_with_manager(
            &state,
            &client,
            sync_config.url.as_str(),
            operations_command_address_v1,
            operator_image.as_ref(),
        )
        .await
        {
            Ok(has_update) => {
                if has_update {
                    info!("Received update from manager");
                } else {
                    debug!("Sync complete, no updates");
                }
            }
            Err(e) => {
                error!(error = %e, "Sync failed");
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(interval) => {},
            _ = state.db.wait_for_sync() => {},
            _ = state.cancel.cancelled() => {
                info!("Sync loop shutting down");
                return;
            }
        }
    }
}

/// Discard manager credentials from older responses before writing durable state.
pub(super) fn sanitize_identity_config(
    config: &mut alien_core::DeploymentConfig,
    manager_url: &str,
    audience: &str,
) -> crate::error::Result<()> {
    if config.compute_backend.is_some() {
        return Err(alien_error::AlienError::new(
            crate::error::ErrorData::ConfigurationError {
                message:
                    "Bounded operator identity does not support cluster management credentials"
                        .into(),
            },
        ));
    }
    config.deployment_token = None;
    // The manager's own audience wins: it is what its workload receivers check.
    // The stored one (the manager URL for a join-token enrollment) only fills
    // a config that carries none.
    if config.runtime_identity_audience.is_none() {
        config.runtime_identity_audience = Some(audience.to_owned());
    }
    let manager = reqwest::Url::parse(manager_url).map_err(|_| {
        alien_error::AlienError::new(crate::error::ErrorData::ConfigurationError {
            message: "Invalid identity manager URL".into(),
        })
    })?;
    if let Some(monitoring) = config.monitoring.as_mut() {
        let same_origin = |endpoint: &str| {
            reqwest::Url::parse(endpoint)
                .map(|url| url.origin() == manager.origin())
                .unwrap_or(false)
        };
        if same_origin(&monitoring.logs_endpoint) {
            monitoring.logs_auth_header.clear();
        }
        if monitoring
            .metrics_endpoint
            .as_deref()
            .is_some_and(same_origin)
        {
            monitoring.metrics_auth_header = None;
        }
    }
    Ok(())
}

/// The version this Operator reports on each sync. Unit tests run against a manager built from
/// the same tree, which gates features by the release that ships them, so they report a version
/// it cannot order and treats as current.
#[cfg(not(test))]
const REPORTED_VERSION: &str = env!("CARGO_PKG_VERSION");
#[cfg(test)]
const REPORTED_VERSION: &str = "dev";

/// Create an authenticated HTTP client
fn create_authenticated_client(token: &str) -> crate::error::Result<Client> {
    use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, USER_AGENT};

    let mut headers = HeaderMap::new();
    let auth_value = format!("Bearer {}", token);
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&auth_value)
            .into_alien_error()
            .context(crate::error::ErrorData::SyncFailed {
                message: "Invalid auth token".to_string(),
            })?,
    );
    headers.insert(USER_AGENT, HeaderValue::from_static("operator"));

    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()
        .into_alien_error()
        .context(crate::error::ErrorData::SyncFailed {
            message: "Failed to build HTTP client".to_string(),
        })
}

/// Refresh only established secret slots; completed deployments no longer retain
/// the input values and credentials from their installation configuration.
pub(super) async fn refresh_running_secrets(
    state: &OperatorState,
    current: &mut alien_core::DeploymentState,
) -> crate::error::Result<()> {
    if current.status != DeploymentStatus::Running || current.target_release.is_some() {
        return Ok(());
    }
    let Some(metadata) = &current.runtime_metadata else {
        return Ok(());
    };
    if metadata.deployer_secrets.is_empty() {
        return Ok(());
    }
    let (Some(prepared), Some(stack_state)) = (&metadata.prepared_stack, &current.stack_state)
    else {
        return Ok(());
    };
    let mut stack = prepared.clone();
    stack.inputs.retain(|input| {
        metadata
            .deployer_secrets
            .iter()
            .any(|report| report.input_id == input.id)
    });
    // Setup records the effective cloud here, including a manager-supplied base
    // platform. That observation survives clearing the installation config.
    let base_platform = current
        .environment_info
        .as_ref()
        .map(alien_core::EnvironmentInfo::platform)
        .or(state.config.base_platform);
    let client_config = super::deployment::resolve_client_config(
        current.platform,
        base_platform,
        &state.config.data_dir,
        state.config.namespace.clone(),
        state.config.sync.as_ref(),
    )
    .await?;
    let config = alien_core::DeploymentConfig::builder()
        .maybe_deployment_name(state.config.agent_name.clone())
        .stack_settings(Default::default())
        .environment_variables(alien_core::EnvironmentVariablesSnapshot {
            variables: Vec::new(),
            hash: String::new(),
            created_at: String::new(),
        })
        .stored_secret_input_ids(Vec::new())
        .allow_frozen_changes(false)
        .external_bindings(Default::default())
        .build();
    let reports = alien_deployment::check_deployer_secrets(
        &stack,
        stack_state,
        &client_config,
        &config,
        current.platform,
    )
    .await
    .context(crate::error::ErrorData::DeploymentFailed {
        message: "Failed to refresh deployer secrets".to_string(),
    })?;
    if reports == metadata.deployer_secrets {
        return Ok(());
    }
    let mut next = current.clone();
    next.runtime_metadata
        .as_mut()
        .expect("metadata checked above")
        .deployer_secrets = reports;
    if state
        .db
        .compare_and_set_deployment_state(current, &next)
        .await?
    {
        *current = next;
    } else if let Some(latest) = state.db.get_deployment_state().await? {
        *current = latest;
    }
    Ok(())
}

/// Save the target bundle set from a sync response. When it differs from the stored one, wake
/// the sync loop at once: the bundles load (and are reported as loaded) in the next sync, not
/// after a full sync interval.
pub(crate) async fn store_target_bundle_set(
    db: &crate::db::OperatorDb,
    target: &alien_core::sync::TargetOperationsBundleSet,
) {
    let changed = match db.get_target_operations_bundle_set().await {
        Ok(previous) => previous.as_ref() != Some(target),
        Err(_) => true,
    };
    if let Err(e) = db.set_target_operations_bundle_set(target).await {
        error!(error = %e, "Failed to persist target_operations_bundle_set");
        return;
    }
    if changed {
        db.request_sync();
    }
}

async fn sync_with_manager(
    state: &OperatorState,
    client: &Client,
    base_url: &str,
    operations_command_address_v1: bool,
    operator_image: Option<&OperatorImageReport>,
) -> crate::error::Result<bool> {
    // Get current deployment state from local database (or create default if not exists)
    let mut deployment_state =
        state
            .db
            .get_deployment_state()
            .await?
            .unwrap_or_else(|| alien_core::DeploymentState {
                platform: state.config.platform,
                status: alien_core::DeploymentStatus::Pending,
                current_release: None,
                target_release: None,
                stack_state: None,
                error: None,
                environment_info: None,
                runtime_metadata: None,
                retry_requested: false,
                protocol_version: alien_core::deployment_protocol_version_for_platform(
                    state.config.platform,
                    state.config.base_platform,
                ),
            });

    // A vault outage must not prevent receiving a new target or deletion request.
    // Preserve the last observation and surface the refresh error after syncing.
    let secret_refresh = refresh_running_secrets(state, &mut deployment_state).await;

    // Build the sync request with full deployment state
    // Deployment ID is stored in SQLite (from initialization)
    let deployment_id = state
        .db
        .get_deployment_id()
        .await?
        .expect("deployment_id must be set in online mode");
    let durable_execution = match state.db.get_sync_execution().await? {
        Some(execution) => execution,
        None => {
            let session = format!("pull-operator-{}", Uuid::new_v4());
            state.db.set_sync_execution(&session, None, None).await?;
            crate::db::DurableSyncExecution {
                session,
                claim: None,
                target: None,
            }
        }
    };
    let sync_session = durable_execution.session.clone();
    let execution_claim = durable_execution.claim.clone();
    let refused_target = state.db.get_refused_target().await?;
    let heartbeats = state.db.get_pending_heartbeats().await?;
    let mut observed_inventory_batches = state.db.get_pending_observed_inventory_batches().await?;
    let fresh_inventory_batches = if deployment_state.status == DeploymentStatus::Running
        && state.config.observes_environment()
    {
        observe_running_deployment(state, &deployment_id).await?
    } else {
        Vec::new()
    };
    // Built from this tick's observe pass only, so the report never repeats
    // workloads read on an earlier tick.
    let application = observed_application(&fresh_inventory_batches);
    observed_inventory_batches.extend(fresh_inventory_batches);

    // Remote Operator deployments have no Alien-shipped release, so they report the
    // app version as a version-only `current_release`; the platform resolves it to a
    // stackless release and sets `currentReleaseId` — the same channel greenfield
    // uses (where the deploy loop sets `current_release.release_id`). The version is
    // the vendor-configured override if set, else the single version observed on the
    // workloads (e.g. `app.kubernetes.io/version`), so it tracks upgrades.
    if state.config.reports_application_release() && deployment_state.current_release.is_none() {
        let app_version = state
            .config
            .app_version
            .clone()
            .or_else(|| single_observed_version(&observed_inventory_batches));
        if let Some(version) = app_version {
            deployment_state.current_release = Some(alien_core::ReleaseInfo {
                release_id: None,
                version: Some(version),
                description: None,
                stack: alien_core::Stack::new("observed".to_string()).build(),
                signed: None,
                signer_lists: Vec::new(),
            });
        }
    }

    // Report what's currently loaded (as of the last `sync_bundles` call) in
    // this request. `sync_bundles` is called again below with THIS response's
    // target, so the report embedded here always reflects one tick's lag —
    // acceptable since `syncing` is a transient, self-resolving state and the
    // next tick reports again regardless of whether this one changed anything.
    let operations_report = match &state.operations_sync_handler {
        Some(handler) => Some(
            handler
                .sync_bundles(state.db.get_target_operations_bundle_set().await?.as_ref())
                .await,
        ),
        None => None,
    };
    let dynamic_reports = if dynamic_containers_capability(&state.config).state
        == OperatorCapabilityState::Granted
    {
        match super::dynamic_containers::reconcile_saved(state, &deployment_id).await {
            Ok(reports) => reports,
            Err(error) => {
                error!(error = %error, "Dynamic container reconciliation failed");
                None
            }
        }
    } else {
        if dynamic_containers_removed_by_protection(&state.config) {
            if let Err(error) = super::dynamic_containers::remove_all(state, &deployment_id).await {
                error!(error = %error, "Failed to remove dynamic containers in protected mode");
            }
        }
        None
    };

    // Propose a protocol-only upgrade through the manager first. The deployment
    // loop cannot persist or execute the upgrade locally until its acknowledgement.
    // Legacy GCP federation needs a setup upgrade and must not be inferred here.
    let effective_platform = state
        .config
        .base_platform
        .unwrap_or(deployment_state.platform);
    if deployment_state.protocol_version < alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION
        && (effective_platform != Platform::Gcp
            || deployment_state.protocol_version
                >= alien_core::GCP_FEDERATION_DEPLOYMENT_PROTOCOL_VERSION)
    {
        deployment_state.protocol_version = alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION;
    }
    // A delete, teardown or retention reports itself: the refused update is no longer the
    // operation. Another failure reports itself too; the refusal does not hide it.
    if let (Some(refused), Some(target)) = (&refused_target, &durable_execution.target) {
        let reports_itself = local_state_is_delete_or_deleted(&deployment_state)
            || matches!(
                deployment_state.status,
                DeploymentStatus::RetentionRequired | DeploymentStatus::Retained
            )
            || (deployment_state.status.is_failed()
                && deployment_state
                    .error
                    .as_ref()
                    .is_none_or(|error| error.code != refused.error.code));
        if refused.claim == durable_execution.claim
            && !reports_itself
            && refused.target_hash
                == crate::db::approved_target_hash(Some(&target.release_info), &target.config)?
        {
            report_refused_target(&mut deployment_state, target, refused);
        }
    }
    let installed_config = installed_config(state, &deployment_state).await?;
    let sync_request = SyncRequest {
        deployment_id: deployment_id.clone(),
        session: sync_session.clone(),
        supports_execution_claims: true,
        supports_pod_security: true,
        execution_claim,
        current_state: Some(deployment_state),
        heartbeats,
        observed_inventory_batches,
        capabilities: report_operator_capabilities(state, operations_command_address_v1),
        operator_version: Some(REPORTED_VERSION.to_string()),
        operations_report,
        operations_config: Some(reported_operations_config(state.config.operations.as_ref())),
        installed_setup: reported_installed_setup(&state.config),
    };
    let mut sync_input = SyncInput::builder(sync_request)
        .installed_config_missing(installed_config != InstalledConfig::Usable)
        .pull_secret_refreshed(state.db.pull_secret_refreshed());
    if let Some(operator_image) = operator_image.cloned() {
        sync_input = sync_input.operator_image(operator_image);
    }
    if let Some(application) = application {
        sync_input = sync_input.application(application);
    }
    if let Some(reports) = dynamic_reports {
        sync_input = sync_input.dynamic_containers(reports);
    }
    let sync_input = sync_input.build();

    // Call manager with deployment_id in request body.
    //
    // NOTE: We use raw reqwest here instead of the alien-manager-api SDK because
    // the SDK's generated `OperatorSyncRequest.currentState` and
    // `OperatorSyncResponse.target` fields are `serde_json::Value` (the OpenAPI spec
    // defines them as free-form objects). Using `alien_core::sync::{SyncRequest,
    // SyncResponse}` directly gives us proper typed serialization/deserialization.
    // If the OpenAPI spec is updated to use $ref'd schemas for these fields,
    // this code should be migrated to the SDK's `operator_sync()` method.
    let base_url = base_url.trim_end_matches('/');
    let url = format!("{}/v1/sync", base_url);

    debug!(url = %url, deployment_id = %deployment_id, "Sending sync request to manager");

    let response = crate::daily_identity::send_manager_request(
        state,
        serde_json::json!({"type":"operatorSync"}),
        client.post(&url).json(&sync_input),
    )
    .await?;

    let status = response.status();
    if !status.is_success() {
        let error_body = response
            .text()
            .await
            .unwrap_or_else(|_| "<unable to read error>".to_string());

        // Attempt to deserialize as AlienError
        if let Ok(alien_error) =
            serde_json::from_str::<alien_error::AlienError<crate::error::ErrorData>>(&error_body)
        {
            if durable_execution.claim.is_some()
                && matches!(
                    alien_error.code.as_str(),
                    "DEPLOYMENT_LEASE_LOST" | "DEPLOYMENT_UPDATE_CLAIM_LOST"
                )
            {
                // This receipt can no longer authorize a report. A new session
                // lets the manager expire the abandoned attempt and grant fresh
                // work; keep the deployment checkpoint and pending observations.
                let session = format!("pull-operator-{}", Uuid::new_v4());
                state.db.set_sync_execution(&session, None, None).await?;
                warn!(
                    deployment_id = %deployment_id,
                    error = %alien_error,
                    "Discarded rejected execution claim; requesting a fresh claim on the next sync"
                );
            }
            return Err(alien_error);
        }

        return Err(alien_error::AlienError::new(
            crate::error::ErrorData::SyncFailed {
                message: format!("Manager returned error {}: {}", status, error_body),
            },
        ));
    }

    let mut sync_response: SyncResponse =
        response
            .json()
            .await
            .into_alien_error()
            .context(crate::error::ErrorData::SyncFailed {
                message: "Failed to parse sync response".to_string(),
            })?;

    let signed_config = sync_response.signed_config.clone();
    let identity = state
        .db
        .read_enrolled_daily_identity()
        .await?
        .map(|identity| (identity.manager_url, identity.audience));
    if let (Some((manager_url, audience)), Some(target)) =
        (&identity, sync_response.target.as_mut())
    {
        sanitize_identity_config(&mut target.config, manager_url, audience)?;
    }
    // The stored target is replayed when the response carries the claim it was
    // stored with, which includes no claim at all. A manager that grants no
    // claim sends its target until the deployment reports it and nothing after;
    // the replay of a settled one is maintenance (see `maintenance` below), so
    // it refreshes the installed release instead of applying it again.
    let mut durable_target = sync_response.target.clone().or_else(|| {
        (sync_response.execution_claim == durable_execution.claim)
            .then(|| durable_execution.target.clone())
            .flatten()
    });
    if let (Some((manager_url, audience)), Some(target)) = (&identity, durable_target.as_mut()) {
        sanitize_identity_config(&mut target.config, manager_url, audience)?;
    }
    // Certificate and DNS status are live platform data: a certificate issued
    // during an operation reaches the Operator here, apart from the target
    // (which keeps the claim's immutable inputs). Only the live fields of
    // hostnames the stored metadata already has are merged, into the stored
    // target (so a replay keeps them) and into the stored config the running
    // deployment reads. Hostnames and everything structural change only with a
    // target. A protected Operator takes no metadata from a manager, and the
    // manager sends none for it.
    if !state.config.is_protected() {
        if let Some(live) = sync_response.domain_metadata.as_ref() {
            if let Some(target) = durable_target.as_mut() {
                if let Some(stored) = target.config.domain_metadata.as_mut() {
                    merge_live_domain_status(stored, live);
                }
            }
            if let Some(mut config) = state.db.get_deployment_config().await? {
                let changed = config
                    .domain_metadata
                    .as_mut()
                    .is_some_and(|stored| merge_live_domain_status(stored, live));
                if changed {
                    state.db.set_deployment_config(&config).await?;
                    info!("Updated the deployment's certificate and DNS status from the manager");
                }
            }
        }
    }
    // A claim and its target are one durable receipt. Persist them in one
    // SQLite value before changing deployment state/config so a crash can
    // resume the exact immutable target rather than asking for "latest".
    state
        .db
        .set_sync_execution(
            &sync_session,
            sync_response.execution_claim.as_ref(),
            durable_target.as_ref(),
        )
        .await?;

    // Persist the commands URL so the deployment loop can inject it into
    // deployed functions. This is the public URL cloud functions use to poll
    // for pending commands (vs. the operator's local sync URL which is only
    // reachable from the machine running the operator).
    if let Some(ref commands_url) = sync_response.commands_url {
        if let Err(e) = state.db.set_commands_url(commands_url).await {
            error!(error = %e, "Failed to persist commands_url");
        }
    }

    if let Some(image) = sync_response.target_operator_image.as_deref() {
        if let Err(e) = crate::self_update::apply(state, image).await {
            warn!(error = %e, image, "Operator self-update failed; will retry on the next sync");
        }
    }
    if let Err(e) = crate::self_update::refresh_pull_secret(state).await {
        warn!(error = %e, "Operator pull Secret refresh failed; will retry on the next sync");
    }

    // Persist the target bundle set so a restart doesn't lose it for a full
    // extra tick — the sync_bundles() call above (built from THIS response,
    // used on the NEXT request) reads it back via get_target_operations_bundle_set.
    if let Some(ref target_bundle_set) = sync_response.target_operations_bundle_set {
        store_target_bundle_set(&state.db, target_bundle_set).await;
    }
    if let Some(ref targets) = sync_response.target_dynamic_containers {
        if !state.config.is_protected() {
            state.db.set_target_dynamic_containers(targets).await?;
        }
    }

    // A release's extension bundles are downloaded before the release is accepted. A bundle of the
    // new target that fails its check refuses the target: it is never accepted, not even from the
    // manager's state, the deployment stays on the release it runs, and the next sync reports the
    // refusal as the target's failed update. Any other failure leaves the target unverified until
    // another try; it fails the sync once the manager's control state is applied, so a delete
    // still reaches the deployment.
    // A protected Operator takes no release that lists extensions (`verify_release` refuses
    // one), so it downloads no bundle and leaves the target to `protect_target`.
    let cache = crate::extension_bundles::cache(&state.config.data_dir);
    let mut refused = false;
    let mut target_download = Ok(());
    if let Some(target) = durable_target.as_ref().filter(|target| {
        !state.config.is_protected() && !target.release_info.stack.extensions.is_empty()
    }) {
        let target_hash =
            crate::db::approved_target_hash(Some(&target.release_info), &target.config)?;
        // A refused bundle is not downloaded again while the manager sends its target under
        // the same claim.
        refused = refused_target.as_ref().is_some_and(|refused| {
            refused.target_hash == target_hash && refused.claim == sync_response.execution_claim
        });
        if !refused {
            match crate::extension_bundles::download(
                &cache,
                client,
                base_url,
                &[&target.release_info.stack],
            )
            .await
            {
                Ok(()) => {}
                Err(error) if error.code == "EXTENSION_BUNDLE_REFUSED" => {
                    warn!(error = %error, "Refused the target release: an extension bundle failed its check");
                    state
                        .db
                        .set_refused_target(Some(&crate::db::RefusedTarget {
                            target_hash,
                            claim: sync_response.execution_claim.clone(),
                            error: error.into_generic(),
                        }))
                        .await?;
                    refused = true;
                }
                Err(error) => target_download = Err(error),
            }
        }
    }
    let verified = !refused && target_download.is_ok();
    let unverified_release = durable_target
        .as_ref()
        .filter(|_| !verified)
        .map(|target| &target.release_info);

    // A manager that issues no claims asks for another attempt with Retry, in its state. Forgetting
    // the refusal makes the next sync report the release the deployment runs, which ends the
    // manager's retry, and download the target again: one attempt per Retry.
    if refused_target
        .as_ref()
        .is_some_and(|refused| refused.claim.is_none())
        && sync_response
            .current_state
            .as_ref()
            .is_some_and(|manager_state| manager_state.retry_requested)
    {
        state.db.set_refused_target(None).await?;
    }

    let mut state_hydrated = false;
    if let Some(mut manager_state) = sync_response.current_state {
        let local_state = state.db.get_deployment_state().await?;
        let takes_unverified_target = unverified_release.is_some()
            && manager_state.target_release.as_ref() == unverified_release;
        if state.config.is_protected() {
            // The manager's copy of the state can carry releases and prepared
            // stacks; a protected Operator keeps its own and takes only the
            // manager's control signals.
            // A first sync seeds the resource prefix the chart named its
            // workloads with, which is what registration gave the manager.
            if local_state.is_none() {
                seed_local_deployment_state(state).await?;
            }
            if let Some(mut local_state) = state.db.get_deployment_state().await? {
                if apply_manager_control_signals(&mut local_state, &manager_state) {
                    state.db.set_deployment_state(&local_state).await?;
                    state.db.request_deployment();
                    state_hydrated = true;
                    info!("Applied deployment control signals from manager");
                }
            }
        } else if local_state
            .as_ref()
            .is_none_or(is_uninitialized_deployment_state)
        {
            if takes_unverified_target {
                manager_state.target_release = None;
            }
            state.db.set_deployment_state(&manager_state).await?;
            state.db.request_deployment();
            state_hydrated = true;
            info!("Hydrated deployment state from manager");
        } else if let Some(mut local_state) = local_state {
            // A delete runs with the release the deployment runs instead.
            if takes_unverified_target {
                manager_state.target_release = local_state.current_release.clone();
            }
            if apply_manager_control_state(&mut local_state, &manager_state) {
                state.db.set_deployment_state(&local_state).await?;
                state.db.request_deployment();
                state_hydrated = true;
                info!("Applied deployment control state from manager");
            } else {
                debug!("Manager returned deployment state, but local state is already initialized");
            }
        } else {
            debug!("Manager returned deployment state, but local state is already initialized");
        }
    }

    if let Err(e) = repair_frozen_cluster_namespace(state).await {
        warn!(error = %e, "Could not check the recorded cluster namespace; will retry on the next sync");
    }

    // The bundles of the releases the deployment runs or moves to were checked when each was
    // accepted; ones missing from the cache are downloaded again. A failure fails the sync once a
    // new target has had its turn, so a fixed release is still accepted.
    let local_state = state.db.get_deployment_state().await?;
    // An unfinished update's stack too: it finishes on that stack after a newer target arrives.
    let running: Vec<&alien_core::Stack> = local_state
        .iter()
        .flat_map(|local| {
            [
                local.unfinished_update().map(|(_, stack)| stack),
                local.target_release.as_ref().map(|release| &release.stack),
                local.current_release.as_ref().map(|release| &release.stack),
            ]
        })
        .flatten()
        .collect();
    let running_bundles = if running.iter().any(|stack| !stack.extensions.is_empty()) {
        crate::extension_bundles::download(&cache, client, base_url, &running).await
    } else {
        Ok(())
    };

    // A delete needs the configuration its target carries, but not the unverified release.
    let deletes_without_target = !verified
        && local_state
            .as_ref()
            .is_some_and(local_state_is_delete_or_deleted);

    // Only a target this sync uses is protected: protecting one records the install's trust,
    // and a target whose bundles are unverified would otherwise keep a newer signed config
    // from being applied to the running release.
    let durable_target = match durable_target {
        Some(mut target) if verified || deletes_without_target => {
            // The newest signed config, which may be newer than the one the
            // target was built with (a stored target is processed again).
            if signed_config.is_some() {
                target.signed_config = signed_config.clone();
            }
            protect_target(state, &target).await?
        }
        other => other,
    };

    if deletes_without_target {
        if let Some(target) = durable_target.as_ref() {
            state.db.set_deployment_config(&target.config).await?;
        }
    }

    // Check if there's a new target
    let has_update = durable_target.is_some() && verified;

    if has_update {
        if let Some(target_deployment) = durable_target {
            if refused_target.is_some() {
                state.db.set_refused_target(None).await?;
            }
            // Platform claims maintenance on the operation whose apply this
            // Operator completed last (its applied operation). Any other
            // claim is new work: an update, a corrective target or a retry.
            // A manager that issues no claims sends no target when nothing
            // changed; the stored target is replayed as maintenance, so a
            // settled deployment runs its Ready handlers. A replayed target
            // counts only when it is the target this Operator last applied
            // (stored, then interrupted before it was accepted, it applies as
            // an update). A target in the response is new work, with one
            // exception: with no claim, one that answers a missing config and
            // changes nothing the workloads see is the installed release sent
            // again, and is refreshed in place. Anything else, including a
            // config without the commands key, is applied.
            let maintenance = match sync_response.execution_claim.as_ref() {
                Some(claim) => {
                    state.db.get_applied_operation_id().await?.as_deref()
                        == Some(claim.operation_id.as_str())
                }
                None if sync_response.target.is_none() => {
                    let replayed = crate::db::approved_target_hash(
                        Some(&target_deployment.release_info),
                        &target_deployment.config,
                    )?;
                    state.db.get_installed_target_hash().await?.as_deref()
                        == Some(replayed.as_str())
                }
                // A resend answering a missing config is refreshed in place only
                // when nothing the workloads see changed since the last apply
                // (same release, settings, inputs and environment). Credentials
                // and management settings differ freely. Anything else, or an
                // Operator with no recorded apply, is applied.
                None if installed_config == InstalledConfig::Missing => {
                    let resent = crate::db::approved_target_hash(
                        Some(&target_deployment.release_info),
                        &target_deployment.config,
                    )?;
                    state.db.get_installed_target_hash().await?.as_deref() == Some(resent.as_str())
                }
                None => false,
            };
            let repeated_failed_target = if sync_response.execution_claim == durable_execution.claim
            {
                match (
                    state.db.get_deployment_state().await?,
                    state.db.get_deployment_config().await?,
                ) {
                    (Some(current), Some(config))
                        if matches!(
                            current.status,
                            DeploymentStatus::ProvisioningFailed | DeploymentStatus::UpdateFailed
                        ) =>
                    {
                        crate::db::approved_target_hash(current.target_release.as_ref(), &config)?
                            == crate::db::approved_target_hash(
                                Some(&target_deployment.release_info),
                                &target_deployment.config,
                            )?
                    }
                    _ => false,
                }
            } else {
                false
            };
            if repeated_failed_target {
                // A heartbeat can refresh credentials without authorizing a new
                // attempt. Keep the failed checkpoint and its bounded retry policy.
                state
                    .db
                    .set_deployment_config(&target_deployment.config)
                    .await?;
            } else {
                accept_target(state, &target_deployment, maintenance).await?;
            }
        }
    }

    // A newer signed config with no new release: apply the installed
    // release again with it.
    let config_update = !has_update && reapply_with_signed_config(state, signed_config).await?;

    secret_refresh?;
    target_download?;
    running_bundles?;
    Ok(has_update || state_hydrated || config_update)
}

/// Apply the installed release again when `signed` is a newer `config/v1`
/// than the one this protected Operator applied. Developer values change
/// without a release, so they can't wait for the next target.
async fn reapply_with_signed_config(
    state: &OperatorState,
    signed: Option<alien_core::SignedStatement>,
) -> crate::error::Result<bool> {
    let (Some(_), Some(signed)) = (&state.config.release_signing, signed) else {
        return Ok(false);
    };
    let Ok(opened) = signed.open() else {
        warn!("Protected mode: the manager sent a config statement that doesn't open; ignoring it");
        return Ok(false);
    };
    let applied = state
        .db
        .get_signing_trust()
        .await?
        .and_then(|stored| stored.config_sequence);
    if applied.is_some_and(|applied| applied >= opened.sequence) {
        debug!(
            ?applied,
            sequence = opened.sequence,
            "Protected mode: the signed config is not newer than the applied one"
        );
        return Ok(false);
    }
    // A finished update clears the stored configuration; the manager's
    // values then come from the last target it sent, kept with the claim.
    // Either way they are rebuilt from the signed release and config.
    let config = match state.db.get_deployment_config().await? {
        Some(config) => Some(config),
        None => state
            .db
            .get_sync_execution()
            .await?
            .and_then(|execution| execution.target)
            .map(|target| target.config),
    };
    let (Some(deployment), Some(config)) = (state.db.get_deployment_state().await?, config) else {
        debug!("Protected mode: no deployment applied yet to apply newer signed config to");
        return Ok(false);
    };
    // Mid-update, the new config waits for the update to finish. A refused
    // target leaves the installed release running, so it doesn't block one.
    let refused_only = deployment.status == DeploymentStatus::UpdateFailed
        && deployment
            .error
            .as_ref()
            .is_some_and(|error| error.code == "RELEASE_REFUSED");
    if deployment.status != DeploymentStatus::Running && !refused_only {
        debug!(status = ?deployment.status, "Protected mode: newer signed config waits for the deployment to settle");
        return Ok(false);
    }
    let Some(release_info) = deployment.current_release else {
        debug!("Protected mode: newer signed config waits for a running release");
        return Ok(false);
    };
    let target = alien_core::sync::TargetDeployment {
        release_info,
        config,
        signed_config: Some(signed),
    };
    let Some(protected) = protect_target(state, &target).await? else {
        return Ok(false);
    };
    info!(
        config_sequence = opened.sequence,
        "Protected mode: applying the installed release again with newer signed config"
    );
    accept_target(state, &protected, false).await?;
    Ok(true)
}

/// Start an empty deployment state with the resource prefix this installation
/// was given, when the Operator has no state yet.
pub(crate) async fn seed_local_deployment_state(state: &OperatorState) -> crate::error::Result<()> {
    if state.db.get_deployment_state().await?.is_some() {
        return Ok(());
    }
    let Some(prefix) = &state.config.resource_prefix else {
        return Ok(());
    };
    state
        .db
        .set_deployment_state(&alien_core::DeploymentState {
            platform: state.config.platform,
            status: alien_core::DeploymentStatus::Pending,
            current_release: None,
            target_release: None,
            stack_state: Some(alien_core::StackState::with_resource_prefix(
                state.config.platform,
                prefix.clone(),
            )),
            error: None,
            environment_info: None,
            runtime_metadata: None,
            retry_requested: false,
            protocol_version: alien_core::deployment_protocol_version_for_platform(
                state.config.platform,
                state.config.base_platform,
            ),
        })
        .await
}

/// The target this Operator may store for `target`. Unprotected, that is
/// `target` itself. Protected, it is the verified release with a configuration
/// rebuilt from what the installation allows (see [`crate::protected`]), and
/// `None` when the target is refused: nothing is changed, and the refusal is
/// logged. Sync and air-gapped bundles both deliver targets through here.
pub(crate) async fn protect_target(
    state: &OperatorState,
    target: &alien_core::sync::TargetDeployment,
) -> crate::error::Result<Option<alien_core::sync::TargetDeployment>> {
    let Some(signing) = &state.config.release_signing else {
        return Ok(Some(target.clone()));
    };
    let stored = state
        .db
        .get_signing_trust()
        .await?
        .unwrap_or_else(|| crate::protected::OperatorTrust::new(&signing.settings.prefix));
    let release_id = target
        .release_info
        .release_id
        .as_deref()
        .unwrap_or_default();
    match signing.protect_target(
        state.config.platform,
        &state.config.stack_input_values,
        &stored,
        target,
    ) {
        Ok((protected, verified, kept)) => {
            if stored.release_sequence != Some(verified.sequence) {
                info!(
                    release_id,
                    sequence = verified.sequence,
                    signers = ?verified.signers,
                    developer_inputs = ?crate::protected::developer_inputs(&verified.stack),
                    config_sequence = ?kept.config_sequence,
                    "Protected mode: accepted signed release. Values for these developer inputs come only from the deployment's signed config"
                );
            }
            // The install's ledger first: it outlives the database.
            signing.ledger.store(&kept.ledger).await?;
            state.db.set_signing_trust(&kept).await?;
            Ok(Some(protected))
        }
        Err(refusal) => {
            error!(
                release_id,
                reason = %refusal,
                "Protected mode: refused the target; nothing was changed"
            );
            record_refusal(state, &refusal).await?;
            Ok(None)
        }
    }
}

/// Report a refused target the way a failed update is reported, so the
/// manager stops offering it and a newer release can roll out. Only an idle
/// or already failed deployment changes; the cluster is not touched.
async fn record_refusal(
    state: &OperatorState,
    refusal: &crate::protected::Refusal,
) -> crate::error::Result<()> {
    let Some(mut deployment_state) = state.db.get_deployment_state().await? else {
        return Ok(());
    };
    deployment_state.status = match deployment_state.status {
        DeploymentStatus::Running => DeploymentStatus::UpdateFailed,
        DeploymentStatus::Pending => DeploymentStatus::ProvisioningFailed,
        // Keep the failure, with this refusal as its reason.
        status @ (DeploymentStatus::UpdateFailed | DeploymentStatus::ProvisioningFailed) => status,
        _ => return Ok(()),
    };
    deployment_state.error = Some(
        AlienError::new(crate::error::ErrorData::ReleaseRefused {
            reason: refusal.to_string(),
        })
        .into_generic(),
    );
    deployment_state.retry_requested = false;
    state.db.set_deployment_state(&deployment_state).await
}

/// Reports the update to `target` as failed with its refusal, so the manager ends the operation
/// that sent it instead of waiting for it. Only the report says so: the deployment keeps running
/// the release it runs.
fn report_refused_target(
    report: &mut alien_core::DeploymentState,
    target: &alien_core::sync::TargetDeployment,
    refused: &crate::db::RefusedTarget,
) {
    report.status = if report.current_release.is_some() {
        DeploymentStatus::UpdateFailed
    } else {
        DeploymentStatus::ProvisioningFailed
    };
    report.target_release = Some(target.release_info.clone());
    report.error = Some(refused.error.clone());
    report.retry_requested = false;
}

/// What an enrolled Operator holds for the release it runs or is applying.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstalledConfig {
    /// A config the Operator can use to keep workload credentials fresh.
    Usable,
    /// No config at all. A token-mode Operator cleared the config after each
    /// apply; once it enrolls, it needs the config again.
    Missing,
    /// A release with a command receiver built before capability files, and
    /// no config with the manager's audience: either the config is gone, or
    /// the previous pod saved it before enrollment. Neither holds a commands
    /// key for the receiver, the Operator must not pass on the deployment
    /// token it holds instead, and the receiver still has that token. The
    /// release has to be applied again, not just refreshed.
    WithoutCommandsKey,
}

async fn installed_config(
    state: &OperatorState,
    deployment_state: &alien_core::DeploymentState,
) -> crate::error::Result<InstalledConfig> {
    // A settled deployment runs its current release. One that is applying a
    // target (an update the previous pod accepted before it was replaced)
    // runs on the config of that target. A maintenance refresh holds its own
    // release as the target while the deployment stays Running; that is still
    // a settled deployment.
    let settled = matches!(
        deployment_state.status,
        DeploymentStatus::Running | DeploymentStatus::RefreshFailed
    ) && deployment_state
        .target_release
        .as_ref()
        .is_none_or(|target| {
            target.release_id.is_some()
                && target.release_id.as_deref()
                    == deployment_state
                        .current_release
                        .as_ref()
                        .and_then(|current| current.release_id.as_deref())
        });
    let applying = matches!(
        deployment_state.status,
        DeploymentStatus::UpdatePending | DeploymentStatus::Updating
    );
    let release = if settled {
        deployment_state.current_release.as_ref()
    } else if applying {
        deployment_state.target_release.as_ref()
    } else {
        None
    };
    let Some(release) = release.filter(|release| release.release_id.is_some()) else {
        return Ok(InstalledConfig::Usable);
    };
    if !crate::daily_identity::has_runtime_identity(&state.db).await? {
        return Ok(InstalledConfig::Usable);
    }
    let needs_commands_key = !release
        .stack
        .command_receivers_without_capability_file()
        .is_empty();
    let Some(config) = state.db.get_deployment_config().await? else {
        return Ok(if needs_commands_key {
            InstalledConfig::WithoutCommandsKey
        } else {
            InstalledConfig::Missing
        });
    };
    Ok(
        if config.runtime_identity_audience.is_none() && needs_commands_key {
            InstalledConfig::WithoutCommandsKey
        } else {
            InstalledConfig::Usable
        },
    )
}

/// Make `target_deployment` the Operator's target: record the release as the
/// target release, store its configuration, and open an approval when
/// updates need one. Sync and air-gapped bundles both deliver targets here.
///
/// A `maintenance` target observes the release this Operator already applied.
/// It keeps the deployment's status, so the deployment loop runs the Running
/// refresh (every Ready handler) instead of re-applying the release.
pub(crate) async fn accept_target(
    state: &OperatorState,
    target_deployment: &alien_core::sync::TargetDeployment,
    maintenance: bool,
) -> crate::error::Result<()> {
    let now = Utc::now().to_rfc3339();

    // Get current deployment state (or create default)
    let mut deployment_state =
        state
            .db
            .get_deployment_state()
            .await?
            .unwrap_or_else(|| alien_core::DeploymentState {
                platform: state.config.platform,
                status: alien_core::DeploymentStatus::Pending,
                current_release: None,
                target_release: None,
                stack_state: None,
                error: None,
                environment_info: None,
                runtime_metadata: None,
                retry_requested: false,
                protocol_version: alien_core::deployment_protocol_version_for_platform(
                    state.config.platform,
                    state.config.base_platform,
                ),
            });

    // Online upgrades come only from the manager's persisted acknowledgement.
    // Air-gapped state has no remote manager to fence.
    if state.config.sync.is_none() {
        deployment_state.protocol_version = alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION;
    }

    let refresh = maintenance
        && refreshes_installed_release(&deployment_state, &target_deployment.release_info);
    if refresh {
        deployment_state.target_release = Some(target_deployment.release_info.clone());
    } else {
        accept_target_release(
            &mut deployment_state,
            target_deployment.release_info.clone(),
        );
    }

    // The manager replays a target on every sync. Only a target that changes the
    // deployment's state or what is applied wakes the loop: a replay must not cut
    // short the wait a step asked for.
    let previous_state = state.db.get_deployment_state().await?;
    let previous_config = state.db.get_deployment_config().await?;
    let changed = serde_json::to_value(&previous_state).ok()
        != serde_json::to_value(Some(&deployment_state)).ok()
        || match (&previous_state, &previous_config) {
            (Some(previous), Some(config)) => {
                crate::db::approved_target_hash(previous.target_release.as_ref(), config)?
                    != crate::db::approved_target_hash(
                        deployment_state.target_release.as_ref(),
                        &target_deployment.config,
                    )?
            }
            _ => true,
        };

    // Open the approval before the target is saved: the deployment loop treats a
    // release with no approval record as approved, so the pending record must
    // exist by the time the target can be read or the loop is woken. A refresh
    // changes nothing that was not already approved. A target sent again while
    // its approval is still pending, or already decided, keeps that record: a
    // newer one would hide the decision. A changed release or config is a new
    // target and needs its own approval (compared by the hash the loop uses).
    // Only the newest record of all counts as a repeat: a target that returns
    // after another release was proposed (a rollback) is asked about again.
    // The record must also be for what this Operator has installed or is
    // targeting: an older approved release that returns after another release
    // was deployed without a record (approval was off) is a new proposal.
    let covered = match state.db.get_latest_approval().await? {
        Some(latest) => {
            let latest_release_id = latest
                .release_info
                .as_ref()
                .and_then(|release| release.release_id.as_deref());
            let held_release = |release: Option<&alien_core::ReleaseInfo>| {
                latest_release_id.is_some()
                    && release.and_then(|release| release.release_id.as_deref())
                        == latest_release_id
            };
            let is_held = previous_state.as_ref().is_some_and(|previous| {
                held_release(previous.target_release.as_ref())
                    || held_release(previous.current_release.as_ref())
            });
            is_held
                && same_target(
                    latest.release_info.as_ref(),
                    &latest.deployment_config,
                    &target_deployment.release_info,
                    &target_deployment.config,
                )
        }
        None => false,
    };
    if !refresh && state.config.requires_deployment_approval() && !covered {
        let apr_id = format!("apr_{}", Uuid::new_v4().simple());
        let approval = Approval {
            id: apr_id.clone(),
            release_info: Some(target_deployment.release_info.clone()),
            deployment_config: target_deployment.config.clone(),
            status: ApprovalStatus::Pending,
            reason: None,
            created_at: now,
            decided_at: None,
            decided_by: None,
        };
        state.db.create_approval(&approval).await?;
        info!(
            approval_id = %apr_id,
            release_id = %target_deployment.release_info.release_id.as_deref().unwrap_or_default(),
            "Created approval for new target release"
        );
    }

    // Save state and config
    state.db.set_deployment_state(&deployment_state).await?;
    state
        .db
        .set_deployment_config(&target_deployment.config)
        .await?;
    if changed {
        // Written last: the loop reads the config together with the target.
        state.db.request_deployment();
    }

    Ok(())
}

/// Copy the live certificate and DNS fields of `live` onto the same hostnames
/// of `stored`, and nothing else. A hostname matches by resource id and primary
/// fqdn, by endpoint name and fqdn, or by alias fqdn; a hostname `stored` does
/// not have is ignored. Returns whether anything changed.
fn merge_live_domain_status(
    stored: &mut alien_core::DomainMetadata,
    live: &alien_core::DomainMetadata,
) -> bool {
    use alien_core::{ManagedDomainInfo as Managed, ResourceDomainInfo as Resource};

    /// The six fields that change while a hostname's certificate and DNS settle.
    #[derive(PartialEq)]
    struct Live {
        certificate_status: alien_core::CertificateStatus,
        dns_status: alien_core::DnsRecordStatus,
        dns_error: Option<String>,
        certificate_chain: Option<String>,
        private_key: Option<String>,
        issued_at: Option<String>,
    }
    impl Live {
        fn of_managed(info: &Managed) -> Self {
            Self {
                certificate_status: info.certificate_status,
                dns_status: info.dns_status,
                dns_error: info.dns_error.clone(),
                certificate_chain: info.certificate_chain.clone(),
                private_key: info.private_key.clone(),
                issued_at: info.issued_at.clone(),
            }
        }
        fn of_resource(info: &Resource) -> Self {
            Self {
                certificate_status: info.certificate_status,
                dns_status: info.dns_status,
                dns_error: info.dns_error.clone(),
                certificate_chain: info.certificate_chain.clone(),
                private_key: info.private_key.clone(),
                issued_at: info.issued_at.clone(),
            }
        }
    }
    fn merge_managed(to: &mut Managed, from: &Managed) -> bool {
        let live = Live::of_managed(from);
        if to.fqdn != from.fqdn || Live::of_managed(to) == live {
            return false;
        }
        to.certificate_status = live.certificate_status;
        to.dns_status = live.dns_status;
        to.dns_error = live.dns_error;
        to.certificate_chain = live.certificate_chain;
        to.private_key = live.private_key;
        to.issued_at = live.issued_at;
        true
    }

    let mut changed = false;
    for (id, to) in stored.resources.iter_mut() {
        let Some(from) = live.resources.get(id) else {
            continue;
        };
        let live_fields = Live::of_resource(from);
        if to.fqdn == from.fqdn && Live::of_resource(to) != live_fields {
            to.certificate_status = live_fields.certificate_status;
            to.dns_status = live_fields.dns_status;
            to.dns_error = live_fields.dns_error;
            to.certificate_chain = live_fields.certificate_chain;
            to.private_key = live_fields.private_key;
            to.issued_at = live_fields.issued_at;
            changed = true;
        }
        for (name, endpoint) in to.endpoints.iter_mut() {
            if let Some(live_endpoint) = from.endpoints.get(name) {
                changed |= merge_managed(endpoint, live_endpoint);
            }
        }
        for alias in to.aliases.iter_mut() {
            if let Some(live_alias) = from.aliases.iter().find(|a| a.fqdn == alias.fqdn) {
                changed |= merge_managed(alias, live_alias);
            }
        }
    }
    changed
}

/// Remove the live certificate and DNS fields from the serialized domain
/// metadata of a configuration, leaving every hostname and structural field.
fn strip_live_domain_status(config: &mut serde_json::Value) {
    const LIVE: [&str; 6] = [
        "certificateStatus",
        "certificateChain",
        "privateKey",
        "issuedAt",
        "dnsStatus",
        "dnsError",
    ];
    fn strip(value: &mut serde_json::Value) {
        if let Some(object) = value.as_object_mut() {
            for key in LIVE {
                object.remove(key);
            }
        }
    }
    let Some(resources) = config
        .get_mut("domainMetadata")
        .and_then(|metadata| metadata.get_mut("resources"))
        .and_then(|resources| resources.as_object_mut())
    else {
        return;
    };
    for resource in resources.values_mut() {
        strip(resource);
        if let Some(endpoints) = resource
            .get_mut("endpoints")
            .and_then(|value| value.as_object_mut())
        {
            endpoints.values_mut().for_each(strip);
        }
        if let Some(aliases) = resource
            .get_mut("aliases")
            .and_then(|value| value.as_array_mut())
        {
            aliases.iter_mut().for_each(strip);
        }
    }
}

/// Whether a target re-sent by the manager is the one a stored approval
/// record covers: the release and the whole configuration are equal as
/// serialized values. Only fields the manager regenerates on every sync are
/// left out:
/// - the live certificate and DNS fields of `domainMetadata` (status, chain,
///   key, issue time, DNS status and error), which the manager updates between
///   claims; its hostnames and structure stay compared;
/// - `deploymentToken`: the Operator's own bearer token, taken from the sync
///   request's header;
/// - `environmentVariables.createdAt`: the snapshot's creation timestamp (its
///   `hash` and every variable stay compared).
///
/// Fields that serde skips (`setup_run`, `deployment_id`, `setup_run_id`,
/// `release_statements`, `image_registry`, `image_pull_secrets`,
/// `deletion_policy`) are set by the Operator itself and never arrive in a
/// target. Any other field counts: a spurious new record only asks again, a
/// missed change would apply an unapproved one.
fn same_target(
    stored_release: Option<&alien_core::ReleaseInfo>,
    stored_config: &alien_core::DeploymentConfig,
    release: &alien_core::ReleaseInfo,
    config: &alien_core::DeploymentConfig,
) -> bool {
    fn comparable(
        release: Option<&alien_core::ReleaseInfo>,
        config: &alien_core::DeploymentConfig,
    ) -> Option<serde_json::Value> {
        let mut config = serde_json::to_value(config).ok()?;
        // Live platform data (a certificate issued mid-operation), not part of
        // what was approved; hostnames still are.
        strip_live_domain_status(&mut config);
        let object = config.as_object_mut()?;
        object.remove("deploymentToken");
        if let Some(snapshot) = object
            .get_mut("environmentVariables")
            .and_then(|value| value.as_object_mut())
        {
            snapshot.remove("createdAt");
        }
        Some(serde_json::json!([
            serde_json::to_value(release).ok()?,
            config
        ]))
    }
    match (
        comparable(stored_release, stored_config),
        comparable(Some(release), config),
    ) {
        (Some(stored), Some(incoming)) => stored == incoming,
        _ => false,
    }
}

/// Whether a maintenance target can be served by refreshing what is installed:
/// the deployment is settled on exactly the target's release. Anything else
/// (an Operator that restarted mid-update, a different release) applies it.
fn refreshes_installed_release(
    deployment_state: &alien_core::DeploymentState,
    release: &alien_core::ReleaseInfo,
) -> bool {
    matches!(
        deployment_state.status,
        alien_core::DeploymentStatus::Running | alien_core::DeploymentStatus::RefreshFailed
    ) && release.release_id.is_some()
        && deployment_state
            .current_release
            .as_ref()
            .and_then(|current| current.release_id.as_deref())
            == release.release_id.as_deref()
}

pub(super) fn accept_target_release(
    deployment_state: &mut alien_core::DeploymentState,
    release: alien_core::ReleaseInfo,
) {
    deployment_state.target_release = Some(release);
    // A target can change runtime configuration while retaining the same
    // release. A corrective target must also restart a failed update from
    // preflights, rather than reusing the failed target's prepared stack.
    // A failed health check does not block new work either.
    if matches!(
        deployment_state.status,
        alien_core::DeploymentStatus::Running
            | alien_core::DeploymentStatus::ProvisioningFailed
            | alien_core::DeploymentStatus::UpdateFailed
            | alien_core::DeploymentStatus::RefreshFailed
    ) {
        deployment_state.status = if deployment_state.status
            == alien_core::DeploymentStatus::ProvisioningFailed
            && deployment_state.stack_state.is_none()
        {
            alien_core::DeploymentStatus::Pending
        } else {
            alien_core::DeploymentStatus::UpdatePending
        };
        if let Some(metadata) = deployment_state.runtime_metadata.as_mut() {
            metadata.pending_prepared_stack = None;
            metadata.pending_prepared_release_id = None;
        }
        deployment_state.retry_requested = false;
    }
}

async fn observe_running_deployment(
    state: &OperatorState,
    deployment_id: &str,
) -> crate::error::Result<Vec<ObservedInventoryBatch>> {
    let client_config = super::deployment::resolve_client_config(
        state.config.platform,
        state.config.base_platform,
        &state.config.data_dir,
        state.config.namespace.clone(),
        state.config.sync.as_ref(),
    )
    .await?;
    let service_provider = state
        .service_provider
        .clone()
        .unwrap_or_else(|| Arc::new(alien_infra::DefaultPlatformServiceProvider::default()));
    let observe_report = run_observe_pass(
        state.config.platform,
        &client_config,
        &service_provider,
        deployment_id,
        state.config.label_selector.as_deref(),
        state.config.observe_all_namespaces,
    )
    .await
    .map_err(|e| e.into_generic())
    .context(crate::error::ErrorData::SyncFailed {
        message: "Failed to run observe pass before sync".to_string(),
    })?;
    Ok(observe_report.inventory_batches)
}

fn report_operator_capabilities(
    state: &OperatorState,
    operations_command_address_v1: bool,
) -> Vec<OperatorCapabilityReport> {
    let mut capabilities = vec![operation_command_address_capability(
        operations_command_address_v1,
    )];
    capabilities.push(OperatorCapabilityReport {
        key: "credential.rotation-v1".to_string(),
        state: OperatorCapabilityState::Granted,
        detail: Some(
            "Persisted deployment credential replacement with monotonic revisions".to_string(),
        ),
    });

    let workload_state = if state.config.platform == Platform::Kubernetes {
        OperatorCapabilityState::Granted
    } else {
        OperatorCapabilityState::Unavailable
    };
    capabilities.push(OperatorCapabilityReport {
        key: "k8s-workloads".to_string(),
        state: workload_state,
        detail: state
            .config
            .namespace
            .as_ref()
            .map(|namespace| format!("namespace {namespace}")),
    });

    capabilities.push(dynamic_containers_capability(&state.config));

    capabilities.push(OperatorCapabilityReport {
        key: "cloud-observe".to_string(),
        state: state
            .config
            .base_platform
            .map(|_| OperatorCapabilityState::Granted)
            .unwrap_or(OperatorCapabilityState::Unavailable),
        detail: state
            .config
            .base_platform
            .map(|platform| format!("base platform {platform:?}")),
    });

    capabilities.extend(logs_capability(&state.config, state.pod_log_collection));

    capabilities
}

/// Reports whether the Kubernetes log collector sends Pod logs. Logs reach the
/// Operator either from a node collector, which authenticates with the
/// collector token, or from the Operator's own Pod log stream, which needs no
/// token. Either one means this installation sends logs.
///
/// Only the Kubernetes chart has a log collector, so other platforms report
/// nothing. Their logs don't depend on a collector: workers export them over
/// OTLP to the endpoint in the deployment's monitoring config, and the cloud's
/// container runtime ships container logs. An `unavailable` report there would
/// tell clients that a deployment whose logs work sends none.
///
/// Every state carries a detail. Earlier Operators reported this capability
/// with no detail and marked it unavailable whenever the collector token was
/// missing, including in podApi mode where logs do flow, so clients trust an
/// unavailable report only when it has a detail.
fn logs_capability(
    config: &OperatorConfig,
    pod_log_collection: bool,
) -> Option<OperatorCapabilityReport> {
    if config.platform != Platform::Kubernetes {
        return None;
    }
    let (state, detail) = if pod_log_collection {
        (
            OperatorCapabilityState::Granted,
            "Pod logs read through the Kubernetes API",
        )
    } else if config.collector_token.is_some() {
        (
            OperatorCapabilityState::Granted,
            "Pod logs sent by the node log collector",
        )
    } else {
        (
            OperatorCapabilityState::Unavailable,
            "No log collector configured",
        )
    };
    Some(OperatorCapabilityReport {
        key: "logs".to_string(),
        state,
        detail: Some(detail.to_string()),
    })
}

/// The setup the installed chart carries, with the release read from the chart's
/// file now: a chart upgrade updates it without restarting the Operator. When
/// the file cannot be read the report is skipped rather than naming a release
/// the chart may no longer be built from.
fn reported_installed_setup(
    config: &crate::OperatorConfig,
) -> Option<alien_core::sync::InstalledSetup> {
    reported_installed_setup_with(config, |path| std::fs::read_to_string(path))
}

/// The fingerprint and release live in separate files, so a chart upgrade can
/// land between reading the two. The fingerprint is checked again after the
/// release is read: a swap before the second read changes it and the report is
/// skipped, and a swap after it means the release was read from the old chart.
fn reported_installed_setup_with(
    config: &crate::OperatorConfig,
    mut read: impl FnMut(&std::path::Path) -> std::io::Result<String>,
) -> Option<alien_core::sync::InstalledSetup> {
    let mut setup = config.installed_setup.clone()?;
    let mut fingerprint_matches = |read: &mut dyn FnMut(
        &std::path::Path,
    ) -> std::io::Result<String>| {
        let Some(path) = config.setup_fingerprint_file.as_ref() else {
            return true;
        };
        match read(path) {
            Ok(fingerprint) if fingerprint.trim() == setup.setup_fingerprint => true,
            // The mounted chart was upgraded to a different setup while this
            // pod still runs the old one: the release would name the new
            // chart next to the old fingerprint.
            Ok(_) => false,
            Err(error) => {
                warn!(path = %path.display(), %error, "Cannot read the installed setup fingerprint; not reporting the installed setup");
                false
            }
        }
    };
    if !fingerprint_matches(&mut read) {
        return None;
    }
    if let Some(path) = config.setup_release_file.as_ref() {
        match read(path) {
            Ok(release) if !release.trim().is_empty() => {
                setup.release_id = release.trim().to_string()
            }
            Ok(_) => return None,
            Err(error) => {
                warn!(path = %path.display(), %error, "Cannot read the installed release; not reporting the installed setup");
                return None;
            }
        }
        if !fingerprint_matches(&mut read) {
            return None;
        }
    }
    Some(setup)
}

/// Granted only when the chart bound the dynamic container Role: the manager
/// sends container targets to Operators that report this, so a namespace-only
/// install without that access must not claim it.
/// The operations this Operator declares locally, without setting values. An
/// Operator that declares none reports an empty declaration, so removing its
/// last plugin clears what it reported before; only an Operator too old to
/// report the field omits it.
fn reported_operations_config(
    local: Option<&alien_core::OperationsConfig>,
) -> alien_core::OperationsConfig {
    local
        .map(alien_core::OperationsConfig::without_settings)
        .unwrap_or_default()
}

fn dynamic_containers_capability(config: &OperatorConfig) -> OperatorCapabilityReport {
    // A dynamic container is an image, command and environment the manager
    // chooses, which no signed release names.
    let granted = config.platform == Platform::Kubernetes
        && config.namespace.is_some()
        && config.dynamic_containers
        && !config.is_protected();
    OperatorCapabilityReport {
        key: "dynamic-containers-v1".to_string(),
        state: if granted {
            OperatorCapabilityState::Granted
        } else {
            OperatorCapabilityState::Unavailable
        },
        detail: None,
    }
}

/// An installation that allows dynamic containers and turns on protected mode
/// still has the access to remove the ones it ran before.
fn dynamic_containers_removed_by_protection(config: &OperatorConfig) -> bool {
    config.platform == Platform::Kubernetes
        && config.namespace.is_some()
        && config.dynamic_containers
        && config.is_protected()
}

fn operation_command_address_capability(
    operations_command_address_v1: bool,
) -> OperatorCapabilityReport {
    OperatorCapabilityReport {
        key: "operations.command-address-v1".to_string(),
        state: if operations_command_address_v1 {
            OperatorCapabilityState::Granted
        } else {
            OperatorCapabilityState::Unavailable
        },
        detail: operations_command_address_v1
            .then(|| "Version-qualified operation command registration and execution".to_string()),
    }
}

/// The namespace a Kubernetes install that was registered before setup recorded
/// its namespace holds in its frozen cluster.
const MANAGER_DEFAULT_CLUSTER_NAMESPACE: &str = "default";

/// Repairs the frozen `kubernetes` cluster of an install that was registered
/// with the manager's default namespace while this Operator runs in its Helm
/// release namespace. Such a baseline can never pass an update ("Frozen
/// resource 'kubernetes' was modified"), and the Operator never takes resource
/// state from its manager once initialized, so the repair is local; the
/// Operator's state report carries it to the manager.
async fn repair_frozen_cluster_namespace(state: &OperatorState) -> crate::error::Result<()> {
    let Some(own_namespace) = state
        .config
        .stack_settings
        .as_ref()
        .and_then(|settings| settings.kubernetes.as_ref())
        .and_then(|kubernetes| kubernetes.cluster.as_ref())
        .and_then(|cluster| cluster.namespace.as_deref())
        .filter(|namespace| !namespace.is_empty())
    else {
        return Ok(());
    };
    let Some(mut local_state) = state.db.get_deployment_state().await? else {
        return Ok(());
    };
    if let Some(old) = repaired_cluster_namespace(&mut local_state, own_namespace) {
        state.db.set_deployment_state(&local_state).await?;
        info!(
            old_namespace = %old,
            new_namespace = %own_namespace,
            "Recorded the cluster in the namespace this Operator runs in; setup registered it before the namespace was known"
        );
    }
    Ok(())
}

/// Sets the frozen cluster's namespace to `own_namespace` in the stack state and
/// the prepared stack, and returns the namespace it replaced. Changes nothing
/// unless all hold: the platform is Kubernetes; the recorded namespace is the
/// manager's default and differs from `own_namespace`; and no Live resource was
/// ever created, so nothing can live in the recorded namespace. A cluster
/// recorded in another namespace, or an install that already ran, keeps the
/// Frozen refusal.
fn repaired_cluster_namespace(
    local_state: &mut alien_core::DeploymentState,
    own_namespace: &str,
) -> Option<String> {
    use alien_core::{KubernetesCluster, ResourceLifecycle, ResourceStatus};

    if local_state.platform != Platform::Kubernetes
        || own_namespace == MANAGER_DEFAULT_CLUSTER_NAMESPACE
    {
        return None;
    }
    let stack_state = local_state.stack_state.as_mut()?;
    let ran_live = stack_state.resources.values().any(|resource| {
        resource.lifecycle.unwrap_or(ResourceLifecycle::Live) == ResourceLifecycle::Live
            && resource.status != ResourceStatus::Pending
    });
    if ran_live {
        // Only an install that still records its cluster in the default namespace logs
        // this, so a stuck install whose repair does not apply can be told apart.
        let recorded_in_default = stack_state.resources.values().any(|resource| {
            resource
                .config
                .downcast_ref::<KubernetesCluster>()
                .is_some_and(|cluster| cluster.namespace == MANAGER_DEFAULT_CLUSTER_NAMESPACE)
        });
        if recorded_in_default {
            info!(
                own_namespace = %own_namespace,
                "The cluster is recorded in the default namespace, but a resource already ran there; leaving the record unchanged"
            );
        }
        return None;
    }
    let mut replaced = None;
    for resource in stack_state.resources.values_mut() {
        if let Some(cluster) = resource.config.downcast_mut::<KubernetesCluster>() {
            if cluster.namespace == MANAGER_DEFAULT_CLUSTER_NAMESPACE {
                cluster.namespace = own_namespace.to_string();
                replaced = Some(MANAGER_DEFAULT_CLUSTER_NAMESPACE.to_string());
            }
        }
    }
    if let Some(prepared) = local_state
        .runtime_metadata
        .as_mut()
        .and_then(|metadata| metadata.prepared_stack.as_mut())
    {
        for entry in prepared.resources.values_mut() {
            if let Some(cluster) = entry.config.downcast_mut::<KubernetesCluster>() {
                if cluster.namespace == MANAGER_DEFAULT_CLUSTER_NAMESPACE {
                    cluster.namespace = own_namespace.to_string();
                    replaced = Some(MANAGER_DEFAULT_CLUSTER_NAMESPACE.to_string());
                }
            }
        }
    }
    replaced
}

fn is_uninitialized_deployment_state(state: &alien_core::DeploymentState) -> bool {
    state.status == alien_core::DeploymentStatus::Pending
        && state.current_release.is_none()
        && state.target_release.is_none()
        && state.stack_state.is_none()
        && state.environment_info.is_none()
        && state.runtime_metadata.is_none()
}

fn apply_manager_control_state(
    local_state: &mut alien_core::DeploymentState,
    manager_state: &alien_core::DeploymentState,
) -> bool {
    // Setup can remove identities and complete retention after the runtime has
    // stopped. Adopt its whole checkpoint, including cleaned resource state,
    // rather than repeatedly reporting the old runtime handoff over it.
    if alien_core::accepts_deployment_protocol_report(
        local_state.protocol_version,
        manager_state.protocol_version,
    ) && matches!(
        manager_state.status,
        alien_core::DeploymentStatus::RetentionRequired
            | alien_core::DeploymentStatus::Retained
            | alien_core::DeploymentStatus::TeardownRequired
            | alien_core::DeploymentStatus::TeardownFailed
            | alien_core::DeploymentStatus::Deleted
    ) {
        // The manager reports this state on every sync: only a different one is a change.
        let changed =
            serde_json::to_value(&*local_state).ok() != serde_json::to_value(manager_state).ok();
        *local_state = manager_state.clone();
        return changed;
    }
    let protocol_changed = manager_state.protocol_version > local_state.protocol_version
        && alien_core::accepts_deployment_protocol_report(
            local_state.protocol_version,
            manager_state.protocol_version,
        );
    if protocol_changed {
        local_state.protocol_version = manager_state.protocol_version;
    }
    let policy_changed = apply_manager_deletion_policy(local_state, manager_state);
    let authorization_changed = apply_manager_setup_authorization(local_state, manager_state);
    let import_adopted = adopt_setup_import_resources(local_state, manager_state);
    if manager_state_is_delete_command(manager_state)
        && !local_state_is_delete_or_deleted(local_state)
    {
        local_state.status = manager_state.status;
        if local_state.target_release.is_none() {
            local_state.target_release = manager_state.target_release.clone();
        }
        if local_state.stack_state.is_none() {
            local_state.stack_state = manager_state.stack_state.clone();
        }
        if local_state.environment_info.is_none() {
            local_state.environment_info = manager_state.environment_info.clone();
        }
        if local_state.runtime_metadata.is_none() {
            local_state.runtime_metadata = manager_state.runtime_metadata.clone();
        }
        local_state.retry_requested = manager_state.retry_requested;
        return true;
    }

    if manager_state.retry_requested
        && !local_state.retry_requested
        && local_state.status.is_failed()
    {
        local_state.retry_requested = true;
        return true;
    }

    protocol_changed || policy_changed || authorization_changed || import_adopted
}

/// The manager's control signals, without its copy of releases or resource
/// state: a retry request, a delete command, the protocol version and terminal
/// setup statuses. Each can stop or remove the deployment, none can change
/// what it runs. The deletion policy is not one of them: a protected
/// installation always retains its data, so a manager cannot turn a delete
/// into an erase.
fn apply_manager_control_signals(
    local_state: &mut alien_core::DeploymentState,
    manager_state: &alien_core::DeploymentState,
) -> bool {
    let accepts_protocol = alien_core::accepts_deployment_protocol_report(
        local_state.protocol_version,
        manager_state.protocol_version,
    );
    let mut changed = false;
    if accepts_protocol && manager_state.protocol_version > local_state.protocol_version {
        local_state.protocol_version = manager_state.protocol_version;
        changed = true;
    }
    let terminal = accepts_protocol
        && matches!(
            manager_state.status,
            alien_core::DeploymentStatus::RetentionRequired
                | alien_core::DeploymentStatus::Retained
                | alien_core::DeploymentStatus::TeardownRequired
                | alien_core::DeploymentStatus::TeardownFailed
                | alien_core::DeploymentStatus::Deleted
        );
    if (terminal || manager_state_is_delete_command(manager_state))
        && !local_state_is_delete_or_deleted(local_state)
        && local_state.status != manager_state.status
    {
        local_state.status = manager_state.status;
        local_state.retry_requested = manager_state.retry_requested;
        return true;
    }
    if manager_state.retry_requested
        && !local_state.retry_requested
        && local_state.status.is_failed()
    {
        local_state.retry_requested = true;
        changed = true;
    }
    changed
}

/// The manager authorizes the deletion policy. The operator keeps its own resource
/// checkpoints but must act on the manager's retain or erase choice.
fn apply_manager_deletion_policy(
    local_state: &mut alien_core::DeploymentState,
    manager_state: &alien_core::DeploymentState,
) -> bool {
    let (Some(local), Some(manager)) = (
        local_state.runtime_metadata.as_mut(),
        manager_state.runtime_metadata.as_ref(),
    ) else {
        return false;
    };
    if local.deletion_policy == manager.deletion_policy {
        return false;
    }
    local.deletion_policy = manager.deletion_policy;
    true
}

/// The manager decides, from the chart's report, whether a setup update may
/// run; the Operator runs it. Takes the manager's authorization into the local
/// state until the update it names has run.
fn apply_manager_setup_authorization(
    local_state: &mut alien_core::DeploymentState,
    manager_state: &alien_core::DeploymentState,
) -> bool {
    let Some(authorization) = manager_state
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.setup_update_authorization.as_ref())
    else {
        return false;
    };
    let already_ran = local_state
        .current_release
        .as_ref()
        .and_then(|release| release.release_id.as_deref())
        == Some(authorization.release_id.as_str());
    let Some(local) = local_state.runtime_metadata.as_mut() else {
        return false;
    };
    if already_ran || local.setup_update_authorization.as_ref() == Some(authorization) {
        return false;
    }
    local.setup_update_authorization = Some(authorization.clone());
    true
}

/// A setup update brings finished setup-owned resources (a service account the setup created
/// with its role) that the Operator has no finished entry for: it has none, or its own never
/// finished (Pending, Provisioning or ProvisionFailed), for example from an earlier attempt. The Operator cannot create
/// setup-owned identities, so it takes the setup's finished entry instead of creating the role.
///
/// This applies only while the Operator holds a setup update authorization and the manager's
/// state carries that same authorization (a newer release reusing it counts), so the manager's resource
/// entries are the import's. Only Frozen entries that are Running with a controller state are
/// taken, and only setup-only types (no management permissions). Only an entry that never
/// finished (absent, Pending, Provisioning, ProvisionFailed) is replaced; any other local
/// entry stays, so the manager's copy never overwrites progress the Operator made. Returns whether the local state changed; once adopted
/// the local entry is Running, so later syncs change nothing.
fn adopt_setup_import_resources(
    local_state: &mut alien_core::DeploymentState,
    manager_state: &alien_core::DeploymentState,
) -> bool {
    use alien_core::{ResourceLifecycle, ResourceStatus};

    let Some(authorization) = local_state
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.setup_update_authorization.as_ref())
    else {
        return false;
    };
    let manager_authorization = manager_state
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.setup_update_authorization.as_ref());
    // The authorization is bound to the setup it was prepared for, not to the release that
    // recorded it: a newer release needing the same setup runs under it too (the deployment
    // update does the same), so the target release is not compared with its release id.
    if manager_authorization != Some(authorization) {
        return false;
    }
    let (Some(local_stack), Some(manager_stack)) = (
        local_state.stack_state.as_mut(),
        manager_state.stack_state.as_ref(),
    ) else {
        return false;
    };
    if local_stack.platform != manager_stack.platform {
        return false;
    }

    // `add_missing` is true: a setup update can add a resource the Operator has no entry for.
    // Assumption: the manager's entries are the import's, held for this authorization, and the
    // target release declares them (the authorization is bound to the setup digests, which
    // cover the Frozen resources). If the Operator drops such an entry from its own state and
    // the manager's response lags that report by one sync, the entry can be added back for
    // that sync. It is a finished setup-only entry, which the executor leaves to setup
    // (`setup_owns_writes`), so no cloud call is made for it.
    local_stack.adopt_finished_frozen(manager_stack, true)
}

fn manager_state_is_delete_command(state: &alien_core::DeploymentState) -> bool {
    matches!(
        state.status,
        alien_core::DeploymentStatus::DeletePending
            | alien_core::DeploymentStatus::Deleting
            | alien_core::DeploymentStatus::DeleteFailed
    )
}

fn local_state_is_delete_or_deleted(state: &alien_core::DeploymentState) -> bool {
    matches!(
        state.status,
        alien_core::DeploymentStatus::DeletePending
            | alien_core::DeploymentStatus::Deleting
            | alien_core::DeploymentStatus::DeleteFailed
            | alien_core::DeploymentStatus::TeardownRequired
            | alien_core::DeploymentStatus::TeardownFailed
            | alien_core::DeploymentStatus::Deleted
    )
}

#[cfg(test)]
mod tests {
    async fn woken(db: &crate::db::OperatorDb) -> bool {
        tokio::time::timeout(std::time::Duration::from_millis(200), db.wait_for_sync())
            .await
            .is_ok()
    }

    /// A changed target bundle set wakes the sync loop at once, so the bundles are loaded and
    /// reported in the next sync instead of after a full sync interval; the same set again does not.
    #[tokio::test]
    async fn a_changed_target_bundle_set_requests_a_sync() {
        let dir = tempfile::tempdir().unwrap();
        let key = "0".repeat(64);
        let db = crate::db::OperatorDb::new(dir.path().to_str().unwrap(), &key)
            .await
            .unwrap();
        let set = |hash: &str| alien_core::sync::TargetOperationsBundleSet {
            hash: hash.to_string(),
            bundles: Vec::new(),
        };
        super::store_target_bundle_set(&db, &set("one")).await;
        assert!(woken(&db).await, "a first set must request a sync");
        super::store_target_bundle_set(&db, &set("one")).await;
        assert!(!woken(&db).await, "the same set must not request a sync");
        super::store_target_bundle_set(&db, &set("two")).await;
        assert!(woken(&db).await, "a different set must request a sync");
    }

    /// A manager that sends its own audience keeps it; the stored one (the
    /// manager URL after a join-token enrollment) only fills a config without
    /// one. An old-style enrollment, where both agree, is unchanged.
    #[test]
    fn manager_sent_audience_wins_over_the_stored_one() {
        let config = |audience: Option<&str>| {
            let mut config = alien_core::DeploymentConfig::builder()
                .base_platform(Platform::Aws)
                .stack_settings(Default::default())
                .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                    variables: Vec::new(),
                    hash: String::new(),
                    created_at: String::new(),
                })
                .allow_frozen_changes(false)
                .external_bindings(Default::default())
                .build();
            config.runtime_identity_audience = audience.map(str::to_string);
            config
        };
        let url = "https://manager.example.com";
        let mut sent = config(Some("manager-audience"));
        super::sanitize_identity_config(&mut sent, url, url).unwrap();
        assert_eq!(
            sent.runtime_identity_audience.as_deref(),
            Some("manager-audience")
        );
        let mut absent = config(None);
        super::sanitize_identity_config(&mut absent, url, url).unwrap();
        assert_eq!(absent.runtime_identity_audience.as_deref(), Some(url));
        let mut old_way = config(Some("manager-one"));
        super::sanitize_identity_config(&mut old_way, url, "manager-one").unwrap();
        assert_eq!(
            old_way.runtime_identity_audience.as_deref(),
            Some("manager-one")
        );
    }

    // --- recorded cluster namespace repair ---

    fn cluster_in(namespace: &str) -> alien_core::KubernetesCluster {
        alien_core::KubernetesCluster::new("kubernetes".to_string())
            .provider(alien_core::KubernetesClusterProvider::Gke)
            .ownership(alien_core::KubernetesClusterOwnership::Existing)
            .namespace(namespace.to_string())
            .heartbeat_mode(alien_core::KubernetesHeartbeatMode::KubernetesApi)
            .build()
    }

    fn cluster_namespaces(state: &DeploymentState) -> (String, String) {
        let in_state = state.stack_state.as_ref().unwrap().resources["kubernetes"]
            .config
            .downcast_ref::<alien_core::KubernetesCluster>()
            .unwrap()
            .namespace
            .clone();
        let in_baseline = state
            .runtime_metadata
            .as_ref()
            .unwrap()
            .prepared_stack
            .as_ref()
            .unwrap()
            .resources["kubernetes"]
            .config
            .downcast_ref::<alien_core::KubernetesCluster>()
            .unwrap()
            .namespace
            .clone();
        (in_state, in_baseline)
    }

    /// An install as an old registration recorded it: the frozen cluster in
    /// `namespace`, and no Live resource ever created.
    fn imported_state(namespace: &str) -> DeploymentState {
        let mut stack_state = alien_core::StackState::new(Platform::Kubernetes);
        stack_state.resources.insert(
            "kubernetes".to_string(),
            alien_core::StackResourceState {
                status: alien_core::ResourceStatus::Running,
                ..alien_core::StackResourceState::new_pending(
                    "kubernetes-cluster".to_string(),
                    alien_core::Resource::new(cluster_in(namespace)),
                    Some(alien_core::ResourceLifecycle::Frozen),
                    vec![],
                )
            },
        );
        let prepared = Stack::new("imported".to_string())
            .add(cluster_in(namespace), alien_core::ResourceLifecycle::Frozen)
            .build();
        DeploymentState {
            platform: Platform::Kubernetes,
            status: DeploymentStatus::Pending,
            current_release: None,
            target_release: None,
            stack_state: Some(stack_state),
            error: None,
            environment_info: None,
            runtime_metadata: Some(alien_core::RuntimeMetadata {
                prepared_stack: Some(prepared),
                ..Default::default()
            }),
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        }
    }

    fn with_live_resource(state: &mut DeploymentState, status: alien_core::ResourceStatus) {
        let stack_state = state.stack_state.as_mut().unwrap();
        let mut worker = alien_core::StackResourceState::new_pending(
            "worker".to_string(),
            alien_core::Resource::new(
                alien_core::Worker::new("api".to_string())
                    .code(alien_core::WorkerCode::Image {
                        image: "img".to_string(),
                    })
                    .permissions("execution".to_string())
                    .build(),
            ),
            Some(alien_core::ResourceLifecycle::Live),
            vec![],
        );
        worker.status = status;
        stack_state.resources.insert("api".to_string(), worker);
    }

    #[test]
    fn a_cluster_recorded_before_the_namespace_was_known_takes_the_operators_namespace() {
        let mut state = imported_state("default");
        assert_eq!(
            super::repaired_cluster_namespace(&mut state, "product").as_deref(),
            Some("default")
        );
        assert_eq!(
            cluster_namespaces(&state),
            ("product".to_string(), "product".to_string())
        );
        // A second report changes nothing.
        assert_eq!(
            super::repaired_cluster_namespace(&mut state, "product"),
            None
        );
    }

    /// The Operator's update is checked against the recorded baseline: refused
    /// while it holds the cluster in `default`, accepted after the repair, and a
    /// genuine change to the cluster is still refused.
    #[tokio::test]
    async fn the_update_passes_the_compatibility_check_after_the_repair() {
        let target = || {
            Stack::new("imported".to_string())
                .permission(
                    "execution",
                    alien_core::PermissionProfile::new().global(["worker/execute"]),
                )
                .add(
                    alien_core::Worker::new("api".to_string())
                        .code(alien_core::WorkerCode::Image {
                            image: "img".to_string(),
                        })
                        .permissions("execution".to_string())
                        .build(),
                    alien_core::ResourceLifecycle::Live,
                )
                .build()
        };
        let config = |namespace: &str, cluster_name: Option<&str>| {
            alien_core::DeploymentConfig::builder()
                .stack_settings(alien_core::StackSettings {
                    kubernetes: Some(alien_core::KubernetesSettings {
                        cluster: Some(alien_core::KubernetesClusterSettings {
                            ownership: alien_core::KubernetesClusterOwnership::Existing,
                            namespace: Some(namespace.to_string()),
                            cloud: cluster_name.map(|name| alien_core::KubernetesCloudReference {
                                cluster_name: Some(name.to_string()),
                                ..Default::default()
                            }),
                        }),
                        exposure: None,
                    }),
                    ..Default::default()
                })
                .base_platform(Platform::Gcp)
                .external_bindings(Default::default())
                .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                    variables: vec![],
                    hash: String::new(),
                    created_at: String::new(),
                })
                .allow_frozen_changes(false)
                .build()
        };
        let check = |state: &DeploymentState, config: alien_core::DeploymentConfig| {
            let prepared = state
                .runtime_metadata
                .as_ref()
                .unwrap()
                .prepared_stack
                .clone();
            let stack_state = state.stack_state.clone().unwrap();
            async move {
                alien_preflights::runner::PreflightRunner::new()
                    .run_deployment_time_preflights(
                        target(),
                        &stack_state,
                        &config,
                        &alien_core::ClientConfig::Test,
                        prepared.as_ref(),
                        None,
                        None,
                    )
                    .await
            }
        };

        // The baseline an old registration prepared: the cluster in `default`.
        let (baseline, _, _) = alien_preflights::runner::PreflightRunner::new()
            .run_deployment_time_preflights(
                target(),
                &alien_core::StackState::new(Platform::Kubernetes),
                &config("default", None),
                &alien_core::ClientConfig::Test,
                None,
                None,
                None,
            )
            .await
            .expect("the baseline prepares");
        let mut state = imported_state("default");
        let mut stack_state = alien_core::StackState::new(Platform::Kubernetes);
        for (id, entry) in &baseline.resources {
            let mut resource = alien_core::StackResourceState::new_pending(
                entry.config.resource_type().to_string(),
                entry.config.clone(),
                Some(entry.lifecycle),
                entry.dependencies.clone(),
            );
            if entry.lifecycle == alien_core::ResourceLifecycle::Frozen {
                resource.status = alien_core::ResourceStatus::Running;
                // A controller state: not adopted from an external binding.
                resource.internal_state = Some(serde_json::json!({}));
            }
            stack_state.resources.insert(id.clone(), resource);
        }
        state.stack_state = Some(stack_state);
        state.runtime_metadata.as_mut().unwrap().prepared_stack = Some(baseline);
        let refused = check(&state, config("product", None))
            .await
            .expect_err("the baseline holds the cluster in default");
        assert!(format!("{refused:?}").contains("'kubernetes' was modified"));

        assert!(super::repaired_cluster_namespace(&mut state, "product").is_some());
        check(&state, config("product", None))
            .await
            .expect("the repaired baseline passes");

        let refused = check(&state, config("product", Some("another-cluster")))
            .await
            .expect_err("a changed cluster still needs setup");
        assert!(format!("{refused:?}").contains("'kubernetes' was modified"));
    }

    #[test]
    fn a_pending_live_resource_does_not_block_the_repair() {
        let mut state = imported_state("default");
        with_live_resource(&mut state, alien_core::ResourceStatus::Pending);
        assert!(super::repaired_cluster_namespace(&mut state, "product").is_some());
    }

    #[test]
    fn the_cluster_namespace_is_left_alone_when_the_repair_does_not_apply() {
        // The namespaces already match: a Helm install, or a repaired one.
        let mut state = imported_state("product");
        assert_eq!(
            super::repaired_cluster_namespace(&mut state, "product"),
            None
        );

        // The Operator itself runs in the default namespace.
        let mut state = imported_state("default");
        assert_eq!(
            super::repaired_cluster_namespace(&mut state, "default"),
            None
        );

        // A cluster recorded in another namespace is a real move: setup decides.
        let mut state = imported_state("analytics");
        assert_eq!(
            super::repaired_cluster_namespace(&mut state, "product"),
            None
        );
        assert_eq!(
            cluster_namespaces(&state),
            ("analytics".to_string(), "analytics".to_string())
        );

        // An install that already ran Live resources may have workloads in the
        // recorded namespace.
        for status in [
            alien_core::ResourceStatus::Running,
            alien_core::ResourceStatus::Provisioning,
            alien_core::ResourceStatus::ProvisionFailed,
        ] {
            let mut state = imported_state("default");
            with_live_resource(&mut state, status);
            assert_eq!(
                super::repaired_cluster_namespace(&mut state, "product"),
                None
            );
            assert_eq!(
                cluster_namespaces(&state),
                ("default".to_string(), "default".to_string())
            );
        }

        // Not Kubernetes.
        let mut state = imported_state("default");
        state.platform = Platform::Aws;
        assert_eq!(
            super::repaired_cluster_namespace(&mut state, "product"),
            None
        );
    }
    /// Turning on protected mode removes the dynamic containers the install ran
    /// before; unprotected installs and installs that never allowed them keep
    /// today's behavior.
    #[test]
    fn protected_mode_removes_dynamic_containers_only_where_they_were_allowed() {
        let config = |dynamic: bool, protected: bool, platform: Platform, namespace: bool| {
            let mut config = OperatorConfig::builder()
                .platform(platform)
                .data_dir("/tmp/unused")
                .encryption_key(TEST_ENCRYPTION_KEY)
                .build();
            config.dynamic_containers = dynamic;
            config.namespace = namespace.then(|| "apps".to_string());
            if protected {
                config.release_signing = Some(crate::protected::test_signing("shop"));
            }
            config
        };
        let k8s = Platform::Kubernetes;
        let removes = |c: &OperatorConfig| super::dynamic_containers_removed_by_protection(c);
        let granted = |c: &OperatorConfig| {
            super::dynamic_containers_capability(c).state == OperatorCapabilityState::Granted
        };

        let protected = config(true, true, k8s, true);
        assert!(removes(&protected));
        assert!(!granted(&protected));

        let unprotected = config(true, false, k8s, true);
        assert!(!removes(&unprotected));
        assert!(granted(&unprotected));

        assert!(!removes(&config(false, true, k8s, true)));
        assert!(!removes(&config(true, true, k8s, false)));
        assert!(!removes(&config(true, true, Platform::Aws, true)));
    }

    /// A chart upgrade to a new release with the same setup rewrites the release
    /// file in place; the next report names the new release.
    #[test]
    fn the_report_names_the_release_the_chart_file_holds_now() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("setup-release-id");
        std::fs::write(&file, "rel_1\n").unwrap();
        let fp_file = dir.path().join("setup-fingerprint");
        std::fs::write(&fp_file, "fp").unwrap();
        let config = OperatorConfig::builder()
            .platform(Platform::Test)
            .sync(SyncConfig {
                url: "http://localhost:1".parse().unwrap(),
                token: "t".into(),
            })
            .data_dir(dir.path().to_str().unwrap())
            .encryption_key(TEST_ENCRYPTION_KEY)
            .installed_setup(alien_core::sync::InstalledSetup {
                release_id: "rel_1".into(),
                setup_target: "helm".into(),
                setup_fingerprint: "fp".into(),
                setup_fingerprint_version: 1,
                release_name: None,
                namespace: None,
            })
            .setup_release_file(file.clone())
            .setup_fingerprint_file(fp_file.clone())
            .build();
        assert_eq!(
            super::reported_installed_setup(&config).unwrap().release_id,
            "rel_1"
        );
        std::fs::write(&file, "rel_2\n").unwrap();
        let report = super::reported_installed_setup(&config).unwrap();
        assert_eq!(report.release_id, "rel_2");
        assert_eq!(report.setup_fingerprint, "fp");
        // A setup-changing upgrade rewrote the mounted chart under this old pod.
        std::fs::write(&file, "rel_3\n").unwrap();
        std::fs::write(&fp_file, "fp_new").unwrap();
        assert!(super::reported_installed_setup(&config).is_none());
        std::fs::write(&fp_file, "fp").unwrap();
        std::fs::remove_file(&file).unwrap();
        assert!(super::reported_installed_setup(&config).is_none());
    }

    /// The two files are read one after the other. An upgrade that lands
    /// between the reads must not produce a report that names the new release
    /// next to this pod's fingerprint.
    #[test]
    fn an_upgrade_between_the_two_file_reads_skips_the_report() {
        let dir = tempfile::tempdir().unwrap();
        let release_file = dir.path().join("setup-release-id");
        let fp_file = dir.path().join("setup-fingerprint");
        let config = OperatorConfig::builder()
            .platform(Platform::Test)
            .sync(SyncConfig {
                url: "http://localhost:1".parse().unwrap(),
                token: "t".into(),
            })
            .data_dir(dir.path().to_str().unwrap())
            .encryption_key(TEST_ENCRYPTION_KEY)
            .installed_setup(alien_core::sync::InstalledSetup {
                release_id: "rel_1".into(),
                setup_target: "helm".into(),
                setup_fingerprint: "fp".into(),
                setup_fingerprint_version: 1,
                release_name: None,
                namespace: None,
            })
            .setup_release_file(release_file.clone())
            .setup_fingerprint_file(fp_file.clone())
            .build();
        // The chart is swapped right after the release file is read.
        let mut swapped = false;
        let report = super::reported_installed_setup_with(&config, |path| {
            if path == release_file {
                swapped = true;
                return Ok("rel_new".to_string());
            }
            Ok(if swapped { "fp_new" } else { "fp" }.to_string())
        });
        assert!(report.is_none());
        // Without a swap the same reads produce the report.
        let report = super::reported_installed_setup_with(&config, |path| {
            Ok(if path == release_file { "rel_1" } else { "fp" }.to_string())
        });
        assert_eq!(report.unwrap().release_id, "rel_1");
    }

    use std::{
        collections::{BTreeMap, HashMap},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        },
    };

    use alien_core::{
        sync::OperatorCapabilityState, ContainerImageIdentity, DeploymentState, DeploymentStatus,
        HeartbeatBackend, ObservedHealth, ObservedInventoryBatch, ObservedResourceSample, Platform,
        ProviderLifecycleState, ReleaseInfo, Stack, CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
    };
    use alien_infra::MockPlatformServiceProvider;
    use alien_k8s_clients::{
        DeploymentApi, EventApi, KubernetesClient, KubernetesClientConfig, MetricsApi, PodApi,
    };
    use axum::{
        extract::State,
        routing::{get, post},
        Json, Router,
    };
    use serde_json::{json, Value};
    use tokio_util::sync::CancellationToken;

    use super::{
        accept_target_release, apply_manager_control_signals, apply_manager_control_state,
        create_authenticated_client, dynamic_containers_capability,
        is_uninitialized_deployment_state, merge_live_domain_status,
        operation_command_address_capability, report_operator_capabilities,
        reported_operations_config, same_target, strip_live_domain_status, sync_with_manager,
        InstalledConfig,
    };
    use crate::{db::OperatorDb, OperatorConfig, OperatorState, SyncConfig};

    const TEST_ENCRYPTION_KEY: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[tokio::test]
    #[ignore = "child process for enrollment durability tests"]
    async fn enrollment_commit_child() {
        let directory = std::env::var("ALIEN_TEST_ENROLLMENT_DIRECTORY").unwrap();
        let manager_url = std::env::var("ALIEN_TEST_ENROLLMENT_MANAGER").unwrap();
        let db = Arc::new(
            OperatorDb::new(&directory, TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        let result = crate::daily_identity::DailyIdentity::new(db.clone())
            .unwrap()
            .enroll(crate::daily_identity::EnrollmentRequest {
                manager_url: &manager_url,
                audience: "manager-one",
                code: "enrollment-fixture",
                deployment_id: Some("deployment-one"),
            })
            .await;
        assert_eq!(result.unwrap(), "deployment-one");
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Local)
                .data_dir(&directory)
                .encryption_key(TEST_ENCRYPTION_KEY)
                .sync(SyncConfig {
                    url: manager_url.parse().unwrap(),
                    token: String::new(),
                })
                .build(),
            db,
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        sync_with_manager(
            &state,
            &create_authenticated_client("").unwrap(),
            &manager_url,
            false,
            None,
        )
        .await
        .unwrap();
        std::process::exit(0);
    }

    async fn enrollment_commit_process(
        directory: &std::path::Path,
        manager: &str,
        crash: bool,
    ) -> std::process::Output {
        let directory = directory.to_owned();
        let manager = manager.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "loops::sync::tests::enrollment_commit_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("ALIEN_TEST_ENROLLMENT_DIRECTORY", directory)
                .env("ALIEN_TEST_ENROLLMENT_MANAGER", manager);
            if crash {
                command.env("ALIEN_TEST_ENROLLMENT_COMMIT_EXIT", "1");
            }
            command.output().unwrap()
        })
        .await
        .unwrap()
    }

    /// The Operator dies right after enrollment commits. The restarted
    /// Operator syncs with its saved key and never reuses the one-use code.
    #[tokio::test]
    async fn enrollment_restart_after_commit_completes_sync() {
        let directory = tempfile::tempdir().unwrap();
        let enrollments = Arc::new(AtomicUsize::new(0));
        let syncs = Arc::new(AtomicUsize::new(0));
        let enrollment_count = enrollments.clone();
        let sync_count = syncs.clone();
        let app = Router::new()
            .route("/v1/identity/enroll", post(move |Json(body): Json<Value>| {
                assert_eq!(body["code"], "enrollment-fixture");
                enrollment_count.fetch_add(1, Ordering::SeqCst);
                async { Json(json!({"deploymentId":"deployment-one", "expiresAt":chrono::Utc::now()+chrono::Duration::hours(23)})) }
            }))
            .route("/v1/identity/exchange", post(|Json(body): Json<Value>| async move {
                assert_eq!(body["deploymentId"], "deployment-one");
                Json(json!({"token":"ax_cap_v1_restart-fixture", "expiresAt":chrono::Utc::now()+chrono::Duration::minutes(5)}))
            }))
            .route("/v1/sync", post(move |Json(body): Json<Value>| {
                assert_eq!(body["deploymentId"], "deployment-one");
                sync_count.fetch_add(1, Ordering::SeqCst);
                async { Json(json!({})) }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let manager = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let crashed = enrollment_commit_process(directory.path(), &manager, true).await;
        assert_eq!(
            crashed.status.code(),
            Some(73),
            "must terminate at durable commit boundary"
        );
        let restarted = enrollment_commit_process(directory.path(), &manager, false).await;
        let diagnostic = String::from_utf8_lossy(&restarted.stderr);
        assert!(
            restarted.status.success(),
            "restart must complete: {diagnostic}"
        );
        assert_eq!(
            enrollments.load(Ordering::SeqCst),
            1,
            "restart must not reuse consumed enrollment authority"
        );
        assert_eq!(syncs.load(Ordering::SeqCst), 1);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn enrollment_refuses_a_saved_operator_of_another_deployment() {
        let directory = tempfile::tempdir().unwrap();
        let db = Arc::new(
            OperatorDb::new(directory.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        db.set_deployment_id("foreign-deployment").await.unwrap();
        let result = crate::daily_identity::DailyIdentity::new(db.clone())
            .unwrap()
            .enroll(crate::daily_identity::EnrollmentRequest {
                manager_url: "https://manager.example",
                audience: "manager-one",
                code: "enrollment-fixture",
                deployment_id: Some("deployment-one"),
            })
            .await;
        assert!(result.is_err());
        assert_eq!(
            db.get_deployment_id().await.unwrap().as_deref(),
            Some("foreign-deployment")
        );
        assert!(db.read_daily_identity().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn enrolled_operator_sync_renews_rejected_authority_and_refuses_other_origins() {
        use axum::{
            http::{HeaderMap, StatusCode},
            response::IntoResponse,
        };
        use sha2::{Digest, Sha256};

        let directory = tempfile::tempdir().unwrap();
        let hash = Arc::new(Mutex::new(String::new()));
        let exchanges = Arc::new(AtomicUsize::new(0));
        let syncs = Arc::new(AtomicUsize::new(0));
        let foreign_requests = Arc::new(AtomicUsize::new(0));
        let captured_foreign = foreign_requests.clone();
        let foreign = Router::new().fallback(move || {
            captured_foreign.fetch_add(1, Ordering::SeqCst);
            async { StatusCode::OK }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let foreign_url = format!("http://{}", listener.local_addr().unwrap());
        let foreign_server =
            tokio::spawn(async move { axum::serve(listener, foreign).await.unwrap() });
        let enrollment_hash = hash.clone();
        let exchange_hash = hash.clone();
        let exchange_count = exchanges.clone();
        let sync_count = syncs.clone();
        let redirect = foreign_url.clone();
        let app = Router::new()
            .route("/v1/identity/enroll", post(move |Json(body): Json<Value>| {
                assert_eq!(body["code"], "one-use-fixture");
                *enrollment_hash.lock().unwrap() = body["initialKeyHash"].as_str().unwrap().into();
                async { Json(json!({"deploymentId":"deployment-one", "expiresAt":chrono::Utc::now()+chrono::Duration::hours(24)})) }
            }))
            .route("/v1/identity/exchange", post(move |Json(body): Json<Value>| {
                assert_eq!(body["deploymentId"], "deployment-one");
                assert_eq!(body["purpose"]["type"], "operatorSync");
                let actual = format!("{:x}", Sha256::digest(body["proof"]["key"].as_str().unwrap().as_bytes()));
                assert_eq!(actual, *exchange_hash.lock().unwrap());
                let generation = exchange_count.fetch_add(1, Ordering::SeqCst) + 1;
                async move { Json(json!({"token":format!("ax_cap_v1_fixture-{generation}"),"expiresAt":chrono::Utc::now()+chrono::Duration::minutes(5)})) }
            }))
            .route("/v1/sync", post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let attempt = sync_count.fetch_add(1, Ordering::SeqCst);
                assert_eq!(body["deploymentId"], "deployment-one");
                assert_eq!(headers["authorization"], if attempt == 0 { "Bearer ax_cap_v1_fixture-1" } else { "Bearer ax_cap_v1_fixture-2" });
                async move {
                    if attempt == 0 { StatusCode::UNAUTHORIZED.into_response() }
                    else { Json(json!({})).into_response() }
                }
            }))
            .route("/redirect", get(move || async move { axum::response::Redirect::temporary(&redirect) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let manager_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let db = Arc::new(
            OperatorDb::new(directory.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        crate::daily_identity::DailyIdentity::new(db.clone())
            .unwrap()
            .enroll(crate::daily_identity::EnrollmentRequest {
                manager_url: &manager_url,
                audience: "manager-one",
                code: "one-use-fixture",
                deployment_id: Some("deployment-one"),
            })
            .await
            .unwrap();
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Local)
                .data_dir(directory.path().to_str().unwrap())
                .encryption_key(TEST_ENCRYPTION_KEY)
                .sync(SyncConfig {
                    url: manager_url.parse().unwrap(),
                    token: String::new(),
                })
                .build(),
            db,
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let client = create_authenticated_client("").unwrap();
        let error = sync_with_manager(&state, &client, &foreign_url, false, None)
            .await
            .unwrap_err();
        assert_eq!(error.code, "CONFIGURATION_ERROR");
        assert_eq!(
            exchanges.load(Ordering::SeqCst),
            0,
            "refuse before acquiring authority"
        );
        assert_eq!(foreign_requests.load(Ordering::SeqCst), 0);
        sync_with_manager(&state, &client, &manager_url, false, None)
            .await
            .unwrap();
        assert_eq!(syncs.load(Ordering::SeqCst), 2);
        assert_eq!(exchanges.load(Ordering::SeqCst), 2);
        let response = crate::daily_identity::send_manager_request(
            &state,
            json!({"type":"operatorSync"}),
            client.get(format!("{manager_url}/redirect")),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(foreign_requests.load(Ordering::SeqCst), 0);
        assert_eq!(exchanges.load(Ordering::SeqCst), 2);
        server.abort();
        foreign_server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        assert!(foreign_server.await.unwrap_err().is_cancelled());
    }

    /// Removing an Operator's last local plugin must clear what it reported:
    /// it sends an empty declaration (`{}` on the wire), which the platform
    /// tells apart from an older Operator that omits the field.
    #[test]
    fn an_operator_without_local_operations_reports_an_empty_declaration() {
        let declared: alien_core::OperationsConfig = serde_json::from_value(serde_json::json!({
            "plugins": {
                "postgres": {
                    "settings": { "password": { "env": "PG_PASSWORD" } },
                    "approval": { "*": "manual" }
                }
            }
        }))
        .expect("operations config");
        assert_eq!(
            serde_json::to_value(reported_operations_config(Some(&declared))).unwrap(),
            serde_json::json!({ "plugins": { "postgres": { "approval": { "*": "manual" } } } })
        );
        assert_eq!(
            serde_json::to_value(reported_operations_config(None)).unwrap(),
            serde_json::json!({})
        );
    }

    #[test]
    fn same_release_target_reconciles_runtime_configuration() {
        let release = ReleaseInfo {
            release_id: Some("rel_existing".to_string()),
            version: Some("1.0.0".to_string()),
            description: None,
            stack: Stack::new("test".to_string()).build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        let mut state = DeploymentState {
            platform: Platform::Kubernetes,
            status: DeploymentStatus::Running,
            current_release: Some(release.clone()),
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: None,
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };

        accept_target_release(&mut state, release.clone());

        assert_eq!(state.status, DeploymentStatus::UpdatePending);
        assert_eq!(state.target_release, Some(release.clone()));

        // New work also reaches a deployment whose health check failed.
        for status in [
            DeploymentStatus::RefreshFailed,
            DeploymentStatus::UpdateFailed,
        ] {
            state.status = status;
            state.target_release = None;
            accept_target_release(&mut state, release.clone());
            assert_eq!(state.status, DeploymentStatus::UpdatePending);
        }
    }

    #[test]
    fn corrective_target_without_provisioned_state_restarts_initial_preflights() {
        let release = ReleaseInfo {
            release_id: Some("rel_corrected".into()),
            version: None,
            description: None,
            stack: Stack::new("corrected".into()).build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        let mut state = DeploymentState {
            platform: Platform::Kubernetes,
            status: DeploymentStatus::ProvisioningFailed,
            current_release: None,
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: None,
            retry_requested: true,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        accept_target_release(&mut state, release.clone());
        assert_eq!(state.status, DeploymentStatus::Pending);
        assert_eq!(state.target_release, Some(release.clone()));
        assert!(!state.retry_requested);
        state.status = DeploymentStatus::ProvisioningFailed;
        state.stack_state = Some(alien_core::StackState::new(Platform::Kubernetes));
        accept_target_release(&mut state, release);
        assert_eq!(state.status, DeploymentStatus::UpdatePending);
        assert!(state.stack_state.is_some());
    }

    #[tokio::test]
    async fn corrective_target_with_partial_state_and_no_current_release_converges() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        let storage = alien_core::Storage::new("files".into()).build();
        let mut partial = alien_core::StackState::new(Platform::Test);
        let mut resource = alien_core::StackResourceState::new_pending(
            "storage".into(),
            alien_core::Resource::new(storage.clone()),
            None,
            vec![],
        );
        resource.lifecycle = Some(alien_core::ResourceLifecycle::Live);
        partial.resources.insert("files".into(), resource);
        let release = ReleaseInfo {
            release_id: Some("rel_corrected".into()),
            version: None,
            description: None,
            stack: Stack::new("corrected".into())
                .add(storage, alien_core::ResourceLifecycle::Live)
                .build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        let mut state = DeploymentState {
            platform: Platform::Test,
            status: DeploymentStatus::ProvisioningFailed,
            current_release: None,
            target_release: None,
            stack_state: Some(partial),
            error: None,
            environment_info: None,
            runtime_metadata: Some(alien_core::RuntimeMetadata::default()),
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        accept_target_release(&mut state, release.clone());
        assert_eq!(state.status, DeploymentStatus::UpdatePending);
        let config = alien_core::DeploymentConfig::builder()
            .stack_settings(Default::default())
            .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .allow_frozen_changes(false)
            .external_bindings(Default::default())
            .build();
        for _ in 0..30 {
            state =
                alien_deployment::step(state, config.clone(), alien_core::ClientConfig::Test, None)
                    .await
                    .expect("corrective deployment step")
                    .state;
            if state.status == DeploymentStatus::Running {
                break;
            }
            assert!(
                !matches!(
                    state.status,
                    DeploymentStatus::UpdateFailed | DeploymentStatus::ProvisioningFailed
                ),
                "{:?}",
                state.error
            );
        }
        assert_eq!(state.status, DeploymentStatus::Running);
        assert_eq!(
            state.current_release.unwrap().release_id,
            release.release_id
        );
        assert_eq!(
            state.stack_state.unwrap().resources["files"].status,
            alien_core::ResourceStatus::Running
        );
    }

    #[test]
    fn corrective_target_restarts_failed_update_from_preflights() {
        let release = ReleaseInfo {
            release_id: Some("rel_corrected".to_string()),
            version: None,
            description: None,
            stack: Stack::new("corrected".to_string()).build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        for status in [
            DeploymentStatus::UpdateFailed,
            DeploymentStatus::ProvisioningFailed,
        ] {
            let mut metadata = alien_core::RuntimeMetadata::default();
            metadata.pending_prepared_stack = Some(Stack::new("failed-target".to_string()).build());
            let mut state = DeploymentState {
                platform: Platform::Kubernetes,
                status,
                current_release: None,
                target_release: None,
                stack_state: Some(alien_core::StackState::new(Platform::Kubernetes)),
                error: None,
                environment_info: None,
                runtime_metadata: Some(metadata),
                retry_requested: true,
                protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            };

            accept_target_release(&mut state, release.clone());

            assert_eq!(state.status, DeploymentStatus::UpdatePending);
            assert_eq!(state.target_release, Some(release.clone()));
            assert!(!state.retry_requested);
            assert!(state
                .runtime_metadata
                .as_ref()
                .is_some_and(|metadata| metadata.pending_prepared_stack.is_none()));
        }
    }

    #[tokio::test]
    async fn running_cloud_secret_refresh_survives_config_cleanup_and_restart() {
        const CHILD: &str = "ALIEN_TEST_RUNNING_CLOUD_SECRET_REFRESH";
        if std::env::var_os(CHILD).is_none() {
            // Isolate credential environment changes from other tests. Only the
            // real metadata client in this child can reach this localhost stub.
            let calls = Arc::new(AtomicUsize::new(0));
            let request_calls = calls.clone();
            let app = Router::new().route("/", post(move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(headers["x-amz-target"], "AmazonSSM.DescribeParameters");
                assert_eq!(body["ParameterFilters"][0]["Values"][0], "test-deployer-secrets-key");
                let call = request_calls.fetch_add(1, Ordering::SeqCst);
                async move { Json(if call == 0 {
                    json!({"Parameters": [{"Name": "test-deployer-secrets-key", "Type": "SecureString", "Version": 7}]})
                } else { json!({"Parameters": []}) }) }
            }));
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let result = tokio::task::spawn_blocking(move || { std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "loops::sync::tests::running_cloud_secret_refresh_survives_config_cleanup_and_restart", "--nocapture"])
                .env_clear()
                .env(CHILD, "1")
                .env("RUST_MIN_STACK", "8388608")
                .env("AWS_ACCOUNT_ID", "123456789012")
                .env("AWS_REGION", "us-east-1")
                .env("AWS_ACCESS_KEY_ID", "fake-test-access-key")
                .env("AWS_SECRET_ACCESS_KEY", "fake-test-secret-key")
                .env("AWS_SERVICE_OVERRIDES_ENDPOINTS", json!({"ssm": endpoint}).to_string())
                .output().unwrap() }).await.unwrap();
            server.abort();
            assert!(
                result.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            return;
        }

        let data_dir = tempfile::tempdir().unwrap();
        let directory = data_dir.path().to_str().unwrap();
        let db = OperatorDb::new(directory, TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        let config = alien_core::DeploymentConfig::builder()
            .base_platform(Platform::Aws)
            .stack_settings(Default::default())
            .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                variables: Vec::new(),
                hash: String::new(),
                created_at: String::new(),
            })
            .allow_frozen_changes(false)
            .external_bindings(Default::default())
            .build();
        db.set_deployment_config(&config).await.unwrap();
        let mut stack = Stack::new("cloud-secrets".into()).build();
        stack.inputs = vec![serde_json::from_value(json!({
            "id": "key", "kind": "secret", "providedBy": ["deployer"],
            "required": true, "label": "Test key", "description": ""
        }))
        .unwrap()];
        let mut vault = alien_core::StackResourceState::new_pending(
            "vault".into(),
            alien_core::Resource::new(alien_core::Vault::new("deployer-secrets".into()).build()),
            Some(alien_core::ResourceLifecycle::Frozen),
            Vec::new(),
        );
        vault.status = alien_core::ResourceStatus::Running;
        vault.remote_binding_params = Some(
            serde_json::to_value(alien_core::VaultBinding::parameter_store(
                "test-deployer-secrets",
            ))
            .unwrap(),
        );
        let mut stack_state = alien_core::StackState::new(Platform::Kubernetes);
        stack_state
            .resources
            .insert("deployer-secrets".into(), vault);
        let running = DeploymentState {
            platform: Platform::Kubernetes, status: DeploymentStatus::Running,
            current_release: None, target_release: None, stack_state: Some(stack_state),
            environment_info: Some(alien_core::EnvironmentInfo::Aws(alien_core::AwsEnvironmentInfo {
                account_id: "123456789012".into(), region: "us-east-1".into(),
            })),
            runtime_metadata: Some(alien_core::RuntimeMetadata {
                prepared_stack: Some(stack),
                deployer_secrets: vec![serde_json::from_value(json!({
                    "inputId": "key", "label": "Test key", "required": true, "status": "missing",
                    "location": {"store": "aws-parameter-store", "name": "test-deployer-secrets-key", "cliCommand": "unused"}
                })).unwrap()],
                ..Default::default()
            }),
            error: None, retry_requested: false, protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        db.set_deployment_state(&running).await.unwrap();
        db.clear_deployment_config().await.unwrap();
        drop(db);
        let db = Arc::new(
            OperatorDb::new(directory, TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        assert!(db.get_deployment_config().await.unwrap().is_none());
        let mut running = db.get_deployment_state().await.unwrap().unwrap();
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Kubernetes)
                .data_dir(directory)
                .encryption_key(TEST_ENCRYPTION_KEY)
                .build(),
            db,
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        assert!(state.config.base_platform.is_none());
        for expected in [
            alien_core::DeployerSecretStatus::Present,
            alien_core::DeployerSecretStatus::Missing,
        ] {
            super::refresh_running_secrets(&state, &mut running)
                .await
                .unwrap();
            let persisted = state.db.get_deployment_state().await.unwrap().unwrap();
            assert_eq!(
                persisted
                    .runtime_metadata
                    .as_ref()
                    .unwrap()
                    .deployer_secrets[0]
                    .status,
                expected
            );
            if expected == alien_core::DeployerSecretStatus::Present {
                assert_eq!(
                    persisted
                        .runtime_metadata
                        .as_ref()
                        .unwrap()
                        .deployer_secrets[0]
                        .version
                        .as_deref(),
                    Some("7")
                );
            }
        }
    }

    #[tokio::test]
    async fn secret_refresh_failure_still_receives_delete_and_reports_the_error() {
        let data_dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        db.set_deployment_id("dep_secret_failure").await.unwrap();
        let mut stack = Stack::new("secret-check".into()).build();
        stack.inputs = vec![serde_json::from_value(json!({
            "id": "key", "kind": "secret", "providedBy": ["deployer"],
            "required": true, "label": "Test key", "description": ""
        }))
        .unwrap()];
        let report = serde_json::from_value(json!({
            "inputId": "key", "label": "Test key", "required": true, "status": "present",
            "location": {"store": "local-vault", "name": "input-key", "cliCommand": "unused"}
        }))
        .unwrap();
        let mut stack_state = alien_core::StackState::new(Platform::Local);
        stack_state.resources.insert(
            "deployer-secrets".into(),
            alien_core::StackResourceState::new_pending(
                "vault".into(),
                alien_core::Resource::new(
                    alien_core::Vault::new("deployer-secrets".into()).build(),
                ),
                Some(alien_core::ResourceLifecycle::Frozen),
                Vec::new(),
            ),
        );
        let running = DeploymentState {
            platform: Platform::Local,
            status: DeploymentStatus::Running,
            current_release: None,
            target_release: None,
            // The vault binding is unavailable: refreshing this established slot must fail.
            stack_state: Some(stack_state),
            runtime_metadata: Some(alien_core::RuntimeMetadata {
                prepared_stack: Some(stack),
                deployer_secrets: vec![report],
                ..Default::default()
            }),
            error: None,
            environment_info: None,
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        db.set_deployment_state(&running).await.unwrap();
        let deletion = DeploymentState {
            status: DeploymentStatus::DeletePending,
            ..running.clone()
        };
        let captured = Arc::new(Mutex::new(None));
        let request_capture = captured.clone();
        let app = Router::new().route(
            "/v1/sync",
            post(move |Json(body): Json<Value>| {
                *request_capture.lock().unwrap() = Some(body);
                let response = json!({"currentState": deletion});
                async move { Json(response) }
            }),
        );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Local)
                .data_dir(data_dir.path().to_str().unwrap())
                .encryption_key(TEST_ENCRYPTION_KEY)
                .build(),
            db,
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let error = sync_with_manager(
            &state,
            &create_authenticated_client("fake-token").unwrap(),
            &url,
            false,
            None,
        )
        .await
        .expect_err("failed secret observation remains an error");
        assert!(error
            .to_string()
            .contains("Failed to refresh deployer secrets"));
        let request = captured
            .lock()
            .unwrap()
            .take()
            .expect("manager was contacted");
        assert_eq!(
            request["currentState"]["runtimeMetadata"]["deployerSecrets"],
            serde_json::to_value(&running.runtime_metadata.as_ref().unwrap().deployer_secrets)
                .unwrap()
        );
        assert_eq!(
            state
                .db
                .get_deployment_state()
                .await
                .unwrap()
                .unwrap()
                .status,
            DeploymentStatus::DeletePending
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_held_deployment_still_reports_its_status_to_the_manager() {
        for status in [
            DeploymentStatus::TeardownRequired,
            DeploymentStatus::RetentionRequired,
            DeploymentStatus::Retained,
            DeploymentStatus::TeardownFailed,
        ] {
            let data_dir = tempfile::tempdir().unwrap();
            let db = Arc::new(
                OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                    .await
                    .unwrap(),
            );
            db.set_deployment_id("dep_held").await.unwrap();
            let held = DeploymentState {
                platform: Platform::Local,
                status,
                current_release: None,
                target_release: None,
                stack_state: None,
                runtime_metadata: None,
                error: None,
                environment_info: None,
                retry_requested: false,
                protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            };
            db.set_deployment_state(&held).await.unwrap();
            let captured = Arc::new(Mutex::new(None));
            let request_capture = captured.clone();
            let held_reply = held.clone();
            let app = Router::new().route(
                "/v1/sync",
                post(move |Json(body): Json<Value>| {
                    *request_capture.lock().unwrap() = Some(body);
                    // The manager reports the same state on every sync.
                    let response = json!({"currentState": held_reply});
                    async move { Json(response) }
                }),
            );
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let state = OperatorState {
                config: OperatorConfig::builder()
                    .platform(Platform::Local)
                    .data_dir(data_dir.path().to_str().unwrap())
                    .encryption_key(TEST_ENCRYPTION_KEY)
                    .build(),
                db,
                service_provider: None,
                operations_sync_handler: None,
                pod_log_collection: false,
                cancel: CancellationToken::new(),
            };
            // The deployment loop holds in this status; the sync loop reports it.
            super::super::deployment::run_deployment_continuously(&state)
                .await
                .unwrap();
            sync_with_manager(
                &state,
                &create_authenticated_client("fake-token").unwrap(),
                &url,
                false,
                None,
            )
            .await
            .unwrap();
            let request = captured
                .lock()
                .unwrap()
                .take()
                .expect("manager was contacted");
            assert_eq!(
                request["currentState"]["status"],
                serde_json::to_value(status).unwrap(),
                "{status:?}"
            );
            server.abort();
        }
    }

    /// Whether the deployment loop was woken (consuming the wake).
    async fn deployment_woken(db: &OperatorDb) -> bool {
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            db.wait_for_deployment(),
        )
        .await
        .is_ok()
    }

    #[tokio::test]
    async fn an_accepted_target_wakes_the_deployment_loop() {
        use crate::protected::tests as fixtures;
        let data_dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Kubernetes)
                .data_dir(data_dir.path().to_str().unwrap())
                .encryption_key(TEST_ENCRYPTION_KEY)
                .build(),
            db: db.clone(),
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let release = fixtures::signed_release(5, &fixtures::stack(&fixtures::pinned()));
        assert!(!deployment_woken(&db).await);
        super::accept_target(&state, &fixtures::target(release, vec![]), false)
            .await
            .unwrap();
        assert!(deployment_woken(&db).await);
    }

    /// A failed update with an automatic retry scheduled on release A, and the manager
    /// then sends release B (posted while A was updating). B replaces the target, the
    /// pending retry of A never fires, and B gets its own budget.
    #[tokio::test]
    async fn a_newer_target_replaces_the_scheduled_automatic_retry_of_the_failed_one() {
        use crate::db::AutomaticRetry;
        use crate::protected::tests as fixtures;
        let data_dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Kubernetes)
                .data_dir(data_dir.path().to_str().unwrap())
                .encryption_key(TEST_ENCRYPTION_KEY)
                .build(),
            db: db.clone(),
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let stack = fixtures::stack(&fixtures::pinned());
        let release_a = fixtures::signed_release(5, &stack);
        let release_b = fixtures::signed_release(6, &stack);
        let target_a = fixtures::target(release_a.clone(), vec![]);
        super::accept_target(&state, &target_a, false)
            .await
            .unwrap();
        let mut failed = db.get_deployment_state().await.unwrap().unwrap();
        failed.status = alien_core::DeploymentStatus::UpdateFailed;
        failed.stack_state = Some(alien_core::StackState::new(Platform::Kubernetes));
        db.set_deployment_state(&failed).await.unwrap();
        let now = chrono::Utc::now();
        assert!(matches!(
            db.prepare_automatic_retry(&failed, &target_a.config, now)
                .await
                .unwrap(),
            AutomaticRetry::Scheduled { attempt: 1, .. }
        ));

        let target_b = fixtures::target(release_b.clone(), vec![]);
        super::accept_target(&state, &target_b, false)
            .await
            .unwrap();
        let moved = db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(moved.status, alien_core::DeploymentStatus::UpdatePending);
        assert_eq!(moved.target_release, Some(release_b));
        assert!(!moved.retry_requested);

        // The old retry is due, but the stored state is no longer the one it was
        // scheduled for: it does not run.
        assert_eq!(
            db.prepare_automatic_retry(
                &failed,
                &target_a.config,
                now + chrono::Duration::seconds(31)
            )
            .await
            .unwrap(),
            AutomaticRetry::Idle
        );
        assert!(
            !db.get_deployment_state()
                .await
                .unwrap()
                .unwrap()
                .retry_requested
        );
    }

    fn approval_required_state(data_dir: &std::path::Path, db: Arc<OperatorDb>) -> OperatorState {
        OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Kubernetes)
                .data_dir(data_dir.to_str().unwrap())
                .encryption_key(TEST_ENCRYPTION_KEY)
                .maybe_stack_settings(Some(alien_core::StackSettings {
                    airgapped: false,
                    updates: alien_core::UpdatesMode::ApprovalRequired,
                    telemetry: alien_core::TelemetryMode::Auto,
                    heartbeats: alien_core::HeartbeatsMode::On,
                    deployment_model: alien_core::DeploymentModel::Pull,
                    network: None,
                    domains: None,
                    kubernetes: None,
                    external_bindings: None,
                    compute: None,
                    public_endpoints: None,
                    quota_warning_overrides: Vec::new(),
                    endpoint_access: alien_core::EndpointAccess::Internet,
                    endpoint_source_ranges: Vec::new(),
                    setup_management: alien_core::SetupManagement::Manual,
                    signing: None,
                }))
                .build(),
            db,
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        }
    }

    /// With manual approval, the pending approval exists by the time the new
    /// target can be read or the deployment loop is woken, so a pass that runs
    /// at the earliest moment sees Pending and deploys nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_pending_approval_exists_before_the_target_is_readable() {
        use crate::protected::tests as fixtures;
        let data_dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        let state = approval_required_state(data_dir.path(), db.clone());
        let release = fixtures::signed_release(5, &fixtures::stack(&fixtures::pinned()));
        let release_id = release.release_id.clone().unwrap();

        // The loop's earliest pass: woken, it reads the approval for the target.
        let watcher_db = db.clone();
        let watcher_release = release_id.clone();
        let watcher = tokio::spawn(async move {
            watcher_db.wait_for_deployment().await;
            watcher_db
                .get_approval_status_for_release(&watcher_release)
                .await
                .unwrap()
        });
        // A poll that does not wait for a wake sees the target as soon as it is saved.
        let poller_db = db.clone();
        let poller_release = release_id.clone();
        let poller = tokio::spawn(async move {
            loop {
                if poller_db
                    .get_deployment_state()
                    .await
                    .unwrap()
                    .is_some_and(|s| s.target_release.is_some())
                {
                    return poller_db
                        .get_approval_status_for_release(&poller_release)
                        .await
                        .unwrap();
                }
                tokio::task::yield_now().await;
            }
        });

        super::accept_target(&state, &fixtures::target(release, vec![]), false)
            .await
            .unwrap();
        assert_eq!(
            watcher.await.unwrap(),
            Some(crate::db::ApprovalStatus::Pending)
        );
        assert_eq!(
            poller.await.unwrap(),
            Some(crate::db::ApprovalStatus::Pending)
        );
    }

    /// A target sent again before a decision keeps the one pending approval: a
    /// second, newer record would hide the decision on the first.
    #[tokio::test]
    async fn a_replayed_target_keeps_one_pending_approval() {
        use crate::protected::tests as fixtures;
        let data_dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        let state = approval_required_state(data_dir.path(), db.clone());
        let release = fixtures::signed_release(5, &fixtures::stack(&fixtures::pinned()));
        let target = fixtures::target(release, vec![]);
        super::accept_target(&state, &target, false).await.unwrap();
        super::accept_target(&state, &target, false).await.unwrap();
        let pending = db.get_pending_approvals().await.unwrap();
        assert_eq!(pending.len(), 1);
        db.decide_approval(
            &pending[0].id,
            crate::db::ApprovalStatus::Approved,
            None,
            None,
        )
        .await
        .unwrap();
        let release_id = target.release_info.release_id.clone().unwrap();
        assert_eq!(
            db.get_approval_status_for_release(&release_id)
                .await
                .unwrap(),
            Some(crate::db::ApprovalStatus::Approved)
        );
    }

    async fn approval_fixture() -> (
        tempfile::TempDir,
        Arc<OperatorDb>,
        OperatorState,
        alien_core::sync::TargetDeployment,
        String,
    ) {
        use crate::protected::tests as fixtures;
        let data_dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        let state = approval_required_state(data_dir.path(), db.clone());
        let release = fixtures::signed_release(5, &fixtures::stack(&fixtures::pinned()));
        let release_id = release.release_id.clone().unwrap();
        let target = fixtures::target(release, vec![]);
        (data_dir, db, state, target, release_id)
    }

    async fn approval_records(db: &OperatorDb, release_id: &str) -> usize {
        db.count_approvals_for_release(release_id).await.unwrap()
    }

    /// The manager repeats the target on every sync. A decided approval stays
    /// the answer: the repeat must not open a newer Pending record over it.
    #[tokio::test]
    async fn a_target_repeated_after_approval_stays_approved() {
        let (_dir, db, state, target, release_id) = approval_fixture().await;
        super::accept_target(&state, &target, false).await.unwrap();
        let pending = db.get_pending_approvals().await.unwrap();
        db.decide_approval(
            &pending[0].id,
            crate::db::ApprovalStatus::Approved,
            None,
            None,
        )
        .await
        .unwrap();
        super::accept_target(&state, &target, false).await.unwrap();
        super::accept_target(&state, &target, false).await.unwrap();
        assert_eq!(
            db.get_approval_status_for_release(&release_id)
                .await
                .unwrap(),
            Some(crate::db::ApprovalStatus::Approved)
        );
        assert_eq!(approval_records(&db, &release_id).await, 1);
    }

    #[tokio::test]
    async fn a_target_repeated_after_rejection_stays_rejected() {
        let (_dir, db, state, target, release_id) = approval_fixture().await;
        super::accept_target(&state, &target, false).await.unwrap();
        let pending = db.get_pending_approvals().await.unwrap();
        db.decide_approval(
            &pending[0].id,
            crate::db::ApprovalStatus::Rejected,
            None,
            None,
        )
        .await
        .unwrap();
        super::accept_target(&state, &target, false).await.unwrap();
        assert_eq!(
            db.get_approval_status_for_release(&release_id)
                .await
                .unwrap(),
            Some(crate::db::ApprovalStatus::Rejected)
        );
        assert_eq!(approval_records(&db, &release_id).await, 1);
    }

    /// The same release with a changed config is a new thing to approve: the
    /// decision on the old config does not cover it.
    #[tokio::test]
    async fn a_changed_config_for_an_approved_release_needs_a_new_approval() {
        let (_dir, db, state, target, release_id) = approval_fixture().await;
        super::accept_target(&state, &target, false).await.unwrap();
        let pending = db.get_pending_approvals().await.unwrap();
        db.decide_approval(
            &pending[0].id,
            crate::db::ApprovalStatus::Approved,
            None,
            None,
        )
        .await
        .unwrap();
        let mut changed = target.clone();
        changed
            .config
            .input_values
            .insert("logLevel".to_string(), serde_json::json!("trace"));
        super::accept_target(&state, &changed, false).await.unwrap();
        assert_eq!(
            db.get_approval_status_for_release(&release_id)
                .await
                .unwrap(),
            Some(crate::db::ApprovalStatus::Pending)
        );
        // The changed target repeated keeps its one pending record.
        super::accept_target(&state, &changed, false).await.unwrap();
        assert_eq!(db.get_pending_approvals().await.unwrap().len(), 1);
    }

    /// A release that returns after another one was proposed (a rollback) is
    /// asked about again, as before: its old decision is not a repeat.
    #[tokio::test]
    async fn an_older_approved_release_sent_again_after_another_needs_a_new_approval() {
        use crate::protected::tests as fixtures;
        let (_dir, db, state, target, release_id) = approval_fixture().await;
        super::accept_target(&state, &target, false).await.unwrap();
        let pending = db.get_pending_approvals().await.unwrap();
        db.decide_approval(
            &pending[0].id,
            crate::db::ApprovalStatus::Approved,
            None,
            None,
        )
        .await
        .unwrap();
        let other = fixtures::target(
            fixtures::signed_release(6, &fixtures::stack(&fixtures::pinned())),
            vec![],
        );
        super::accept_target(&state, &other, false).await.unwrap();
        super::accept_target(&state, &target, false).await.unwrap();
        assert_eq!(
            db.get_approval_status_for_release(&release_id)
                .await
                .unwrap(),
            Some(crate::db::ApprovalStatus::Pending)
        );
    }

    async fn approve_first_target(
        db: &OperatorDb,
        state: &OperatorState,
        target: &alien_core::sync::TargetDeployment,
    ) {
        super::accept_target(state, target, false).await.unwrap();
        let pending = db.get_pending_approvals().await.unwrap();
        db.decide_approval(
            &pending[0].id,
            crate::db::ApprovalStatus::Approved,
            None,
            None,
        )
        .await
        .unwrap();
    }

    /// The manager mints a new token and snapshot timestamp on every sync; a
    /// target that differs only in those is a repeat.
    #[tokio::test]
    async fn a_target_resent_with_fresh_per_sync_values_is_a_repeat() {
        let (_dir, db, state, target, release_id) = approval_fixture().await;
        approve_first_target(&db, &state, &target).await;
        let mut resent = target.clone();
        resent.config.deployment_token = Some("fresh-token".to_string());
        resent.config.environment_variables.created_at = "2030-01-01T00:00:00Z".to_string();
        super::accept_target(&state, &resent, false).await.unwrap();
        assert_eq!(approval_records(&db, &release_id).await, 1);
        assert_eq!(
            db.get_approval_status_for_release(&release_id)
                .await
                .unwrap(),
            Some(crate::db::ApprovalStatus::Approved)
        );
    }

    /// A field the approval hash does not cover still changes what is applied.
    #[tokio::test]
    async fn an_approved_target_resent_with_frozen_changes_needs_a_new_approval() {
        let (_dir, db, state, target, release_id) = approval_fixture().await;
        approve_first_target(&db, &state, &target).await;
        let mut changed = target.clone();
        changed.config.allow_frozen_changes = true;
        super::accept_target(&state, &changed, false).await.unwrap();
        assert_eq!(
            db.get_approval_status_for_release(&release_id)
                .await
                .unwrap(),
            Some(crate::db::ApprovalStatus::Pending)
        );
        assert_eq!(approval_records(&db, &release_id).await, 2);
    }

    #[tokio::test]
    async fn an_approved_target_resent_with_a_volume_restore_needs_a_new_approval() {
        let (_dir, db, state, target, release_id) = approval_fixture().await;
        approve_first_target(&db, &state, &target).await;
        let mut changed = target.clone();
        changed
            .config
            .volume_restores
            .push(alien_core::VolumeRestoreRequest {
                request_id: "restore-1".to_string(),
                resource_id: "data".to_string(),
                ordinal: 0,
                snapshot_id: "snap-1".to_string(),
            });
        super::accept_target(&state, &changed, false).await.unwrap();
        assert_eq!(
            db.get_approval_status_for_release(&release_id)
                .await
                .unwrap(),
            Some(crate::db::ApprovalStatus::Pending)
        );
        assert_eq!(approval_records(&db, &release_id).await, 2);
    }

    /// Approval turned off, another release deployed with no record, approval
    /// turned on: the old record is the newest but is not what is installed.
    #[tokio::test]
    async fn an_approved_release_resent_after_another_was_installed_needs_a_new_approval() {
        use crate::protected::tests as fixtures;
        let (_dir, db, state, target, release_id) = approval_fixture().await;
        approve_first_target(&db, &state, &target).await;
        let other = fixtures::signed_release(6, &fixtures::stack(&fixtures::pinned()));
        let mut installed = db.get_deployment_state().await.unwrap().unwrap();
        installed.current_release = Some(other.clone());
        installed.target_release = Some(other);
        db.set_deployment_state(&installed).await.unwrap();
        super::accept_target(&state, &target, false).await.unwrap();
        assert_eq!(
            db.get_approval_status_for_release(&release_id)
                .await
                .unwrap(),
            Some(crate::db::ApprovalStatus::Pending)
        );
    }

    #[tokio::test]
    async fn a_retry_request_from_the_manager_wakes_the_deployment_loop() {
        let data_dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        db.set_deployment_id("dep_retry").await.unwrap();
        let failed = DeploymentState {
            platform: Platform::Local,
            status: DeploymentStatus::ProvisioningFailed,
            current_release: None,
            target_release: None,
            stack_state: None,
            runtime_metadata: None,
            error: None,
            environment_info: None,
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        db.set_deployment_state(&failed).await.unwrap();
        let retry = DeploymentState {
            retry_requested: true,
            ..failed
        };
        let app = Router::new().route(
            "/v1/sync",
            post(move |Json(_): Json<Value>| {
                let response = json!({"currentState": retry});
                async move { Json(response) }
            }),
        );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Local)
                .data_dir(data_dir.path().to_str().unwrap())
                .encryption_key(TEST_ENCRYPTION_KEY)
                .build(),
            db: db.clone(),
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        assert!(!deployment_woken(&db).await);
        sync_with_manager(
            &state,
            &create_authenticated_client("fake-token").unwrap(),
            &url,
            false,
            None,
        )
        .await
        .unwrap();
        assert!(
            db.get_deployment_state()
                .await
                .unwrap()
                .unwrap()
                .retry_requested
        );
        assert!(deployment_woken(&db).await);
        server.abort();
    }

    struct SyncFixture {
        config: OperatorConfig,
        status: DeploymentStatus,
        pending_inventory: Vec<ObservedInventoryBatch>,
        service_provider: Option<Arc<dyn alien_infra::PlatformServiceProvider>>,
    }

    /// Runs one sync against a stub manager and returns the request body it
    /// received.
    async fn captured_sync_request(
        config: impl FnOnce(String, SyncConfig) -> SyncFixture,
    ) -> Value {
        captured_sync_request_with_receipt(config, None).await
    }

    async fn captured_sync_request_with_receipt(
        config: impl FnOnce(String, SyncConfig) -> SyncFixture,
        receipt: Option<alien_core::sync::SyncExecutionClaim>,
    ) -> Value {
        type Captured = Arc<Mutex<Option<Value>>>;
        async fn capture_sync(
            State(captured): State<Captured>,
            Json(body): Json<Value>,
        ) -> Json<Value> {
            *captured.lock().unwrap() = Some(body);
            Json(json!({}))
        }

        let captured: Captured = Arc::new(Mutex::new(None));
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind stub manager");
        let address = listener.local_addr().expect("stub manager address");
        let app = Router::new()
            .route("/v1/sync", post(capture_sync))
            .with_state(captured.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let data_dir = tempfile::tempdir().expect("create data dir");
        let sync_config = SyncConfig {
            url: format!("http://{address}").parse().unwrap(),
            token: "ax_dep_test".to_string(),
        };
        let fixture = config(
            data_dir.path().to_string_lossy().to_string(),
            sync_config.clone(),
        );
        let db = OperatorDb::new(&fixture.config.data_dir, TEST_ENCRYPTION_KEY)
            .await
            .expect("open operator db");
        db.set_deployment_id("dep_remote").await.unwrap();
        db.set_deployment_state(&DeploymentState {
            platform: fixture.config.platform,
            status: fixture.status,
            current_release: None,
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: None,
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        })
        .await
        .unwrap();
        if let Some(claim) = &receipt {
            db.set_sync_execution("receipt-session", Some(claim), None)
                .await
                .unwrap();
        }
        db.set_pending_observed_inventory_batches(&fixture.pending_inventory)
            .await
            .unwrap();
        let state = OperatorState {
            config: fixture.config,
            db: Arc::new(db),
            service_provider: fixture.service_provider,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };

        let client = create_authenticated_client(&sync_config.token).unwrap();
        sync_with_manager(&state, &client, sync_config.url.as_str(), false, None)
            .await
            .expect("sync with stub manager");
        let body = captured
            .lock()
            .unwrap()
            .take()
            .expect("stub manager received a sync request");
        if receipt.is_some() {
            // Reopen SQLite to prove the acknowledgment cleared the durable
            // receipt, then verify the next sync carries no execution claim.
            let reopened = OperatorDb::new(&state.config.data_dir, TEST_ENCRYPTION_KEY)
                .await
                .unwrap();
            let persisted = reopened.get_sync_execution().await.unwrap().unwrap();
            assert_eq!(persisted.session, "receipt-session");
            assert!(persisted.claim.is_none());
            assert!(persisted.target.is_none());
            sync_with_manager(&state, &client, sync_config.url.as_str(), false, None)
                .await
                .unwrap();
            let next = captured.lock().unwrap().take().unwrap();
            assert!(next.get("executionClaim").is_none());
            assert_eq!(next["session"], "receipt-session");
        }
        server.abort();
        body
    }

    /// How many times the test Storage controller's Ready handler has run.
    fn storage_ready_checks(state: &DeploymentState) -> u64 {
        state
            .stack_state
            .as_ref()
            .and_then(|stack| stack.resources.get("files"))
            .and_then(|resource| resource.internal_state.as_ref())
            .and_then(|internal| {
                internal
                    .get("readyChecks")
                    .or_else(|| internal.get("ready_checks"))
            })
            .and_then(Value::as_u64)
            .unwrap_or(0)
    }

    /// Runs the Operator's deployment loop until it has nothing left to do.
    async fn run_deployment_until_idle(state: &OperatorState) {
        for _ in 0..20 {
            let (steps, _) = super::super::deployment::run_deployment_continuously(state)
                .await
                .expect("deployment loop tick");
            if steps == 0 {
                return;
            }
        }
        panic!("the deployment loop kept stepping");
    }

    /// An update waits for approval, failed, or is stuck mid-rollout, so the
    /// installed release is not refreshed. The workloads still run it, and their
    /// credential Secret is still renewed on every pass.
    #[tokio::test]
    async fn a_pending_failed_or_stuck_update_still_renews_workload_credentials() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        type Stored = Arc<Mutex<Option<Value>>>;
        async fn create(
            State(stored): State<Stored>,
            Json(mut body): Json<Value>,
        ) -> axum::response::Response {
            use axum::response::IntoResponse;
            let mut stored = stored.lock().unwrap();
            if stored.is_some() {
                return (
                    axum::http::StatusCode::CONFLICT,
                    Json(json!({"kind":"Status","apiVersion":"v1","status":"Failure","reason":"AlreadyExists","code":409,"message":"exists"})),
                )
                    .into_response();
            }
            body["metadata"]["resourceVersion"] = json!("1");
            *stored = Some(body.clone());
            Json(body).into_response()
        }
        async fn read(State(stored): State<Stored>) -> Json<Value> {
            Json(stored.lock().unwrap().clone().unwrap())
        }
        async fn replace(State(stored): State<Stored>, Json(body): Json<Value>) -> Json<Value> {
            *stored.lock().unwrap() = Some(body.clone());
            Json(body)
        }
        fn telemetry_token(stored: &Stored) -> String {
            use base64::Engine as _;
            let secret = stored
                .lock()
                .unwrap()
                .clone()
                .expect("runtime Secret written");
            let file = base64::engine::general_purpose::STANDARD
                .decode(secret["data"]["telemetry.json"].as_str().unwrap())
                .unwrap();
            serde_json::from_slice::<Value>(&file).unwrap()["token"]
                .as_str()
                .unwrap()
                .to_owned()
        }

        let stored: Stored = Arc::new(Mutex::new(None));
        let app = Router::new()
            .route("/api/v1/namespaces/agents/secrets", post(create))
            .route(
                "/api/v1/namespaces/agents/secrets/agent-deploy-runtime",
                get(read).put(replace),
            )
            .route(
                "/apis/apps/v1/namespaces/agents/deployments/agent-deploy",
                get(|| async {
                    Json(json!({
                        "apiVersion": "apps/v1", "kind": "Deployment",
                        "metadata": {"name": "agent-deploy", "generation": 2},
                        "spec": {"replicas": 1, "selector": {}, "template": {}},
                        "status": {"replicas": 2, "readyReplicas": 1, "updatedReplicas": 1,
                            "unavailableReplicas": 1, "availableReplicas": 1, "observedGeneration": 2}
                    }))
                }),
            )
            .with_state(stored.clone());
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let kubernetes = Arc::new(
            KubernetesClient::new(KubernetesClientConfig::Manual {
                server_url: format!("http://{address}"),
                certificate_authority_data: None,
                insecure_skip_tls_verify: None,
                client_certificate_data: None,
                client_key_data: None,
                token: Some("test-token".to_string()),
                username: None,
                password: None,
                namespace: Some("agents".to_string()),
                additional_headers: HashMap::new(),
            })
            .await
            .unwrap(),
        );
        let client: Arc<dyn alien_k8s_clients::SecretsApi> = kubernetes.clone();
        let deployments: Arc<dyn DeploymentApi> = kubernetes;
        let issued = Arc::new(AtomicUsize::new(0));
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_kubernetes_secrets_client()
            .returning(move |_| Ok(client.clone()));
        provider
            .expect_get_kubernetes_deployment_client()
            .returning(move |_| Ok(deployments.clone()));
        let count = issued.clone();
        provider
            .expect_runtime_credential()
            .returning(move |deployment, purpose| {
                assert_eq!(deployment, "dep_pending");
                assert_eq!(purpose, json!({"type":"telemetry"}));
                let n = count.fetch_add(1, Ordering::SeqCst);
                Ok(alien_client_core::runtime_credentials::RuntimeCapability {
                    token: format!("ax_cap_v1_pass_{n}"),
                    expires_at: chrono::Utc::now() + chrono::Duration::minutes(30 + n as i64),
                })
            });

        let data_dir = tempfile::tempdir().unwrap();
        let directory = data_dir.path().to_str().unwrap();
        let db = OperatorDb::new(directory, TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        db.set_deployment_id("dep_pending").await.unwrap();
        db.write_daily_identity(&crate::daily_identity::DailyIdentityState {
            manager_url: "https://manager.example".into(),
            audience: "https://manager.example".into(),
            deployment_id: "dep_pending".into(),
            current: "ax_day_v1_fixture".into(),
            pending: None,
            pending_started_at: None,
            expires_at: chrono::Utc::now() + chrono::Duration::hours(24),
            enrolled_code_hash: None,
            collects_host: false,
            pending_enrollment: None,
            previous: None,
            store_version: Default::default(),
        })
        .await
        .unwrap();
        let worker = |image: &str| {
            alien_core::Worker::new("agent".into())
                .code(alien_core::WorkerCode::Image {
                    image: image.into(),
                })
                .permissions("default".into())
                .build()
        };
        let release = |id: &str, image: &str| ReleaseInfo {
            release_id: Some(id.into()),
            version: None,
            description: None,
            stack: Stack::new("app".into())
                .add(worker(image), alien_core::ResourceLifecycle::Live)
                .build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        let mut stack_state = alien_core::StackState::new(Platform::Kubernetes);
        let mut internal = serde_json::to_value(
            alien_infra::KubernetesWorkerController::mock_ready("agent-deploy", "agents"),
        )
        .unwrap();
        internal["type"] = json!("KubernetesWorkerController");
        stack_state.resources.insert(
            "agent".into(),
            alien_core::StackResourceState::builder()
                .resource_type("worker".to_string())
                .status(alien_core::ResourceStatus::Running)
                .config(alien_core::Resource::new(worker("example.test/agent:1")))
                .internal_state(internal)
                .build(),
        );
        let mut config = alien_core::DeploymentConfig::builder()
            .stack_settings(Default::default())
            .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                variables: vec![alien_core::EnvironmentVariable {
                    name: alien_core::ENV_ALIEN_DEPLOYMENT_ID.into(),
                    value: "dep_pending".into(),
                    var_type: alien_core::EnvironmentVariableType::Plain,
                    target_resources: None,
                }],
                hash: String::new(),
                created_at: String::new(),
            })
            .allow_frozen_changes(false)
            .external_bindings(Default::default())
            .build();
        config.runtime_identity_audience = Some("https://manager.example".into());
        db.set_deployment_config(&config).await.unwrap();
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Kubernetes)
                .data_dir(directory)
                .encryption_key(TEST_ENCRYPTION_KEY)
                .build(),
            db: Arc::new(db),
            service_provider: Some(Arc::new(provider)),
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };

        for (pass, status) in [
            DeploymentStatus::UpdatePending,
            DeploymentStatus::UpdateFailed,
        ]
        .into_iter()
        .enumerate()
        {
            state
                .db
                .set_deployment_state(&DeploymentState {
                    platform: Platform::Kubernetes,
                    status,
                    current_release: Some(release("rel_installed", "example.test/agent:1")),
                    target_release: Some(release("rel_next", "example.test/agent:2")),
                    stack_state: Some(stack_state.clone()),
                    error: None,
                    environment_info: None,
                    runtime_metadata: None,
                    retry_requested: false,
                    protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                })
                .await
                .unwrap();
            super::super::deployment::refresh_installed_deployment(&state)
                .await
                .expect("credentials renewed");
            assert_eq!(telemetry_token(&stored), format!("ax_cap_v1_pass_{pass}"));
        }

        // An update stuck mid-rollout: the new pods never become ready, so the
        // step loop keeps waiting and never refreshes the installed release.
        // The old pods still run with the same credential Secret, which must
        // keep being renewed. The update itself is left where it was.
        let target = release("rel_next", "example.test/agent:2");
        let mut rolling = stack_state.clone();
        let agent = rolling.resources.get_mut("agent").unwrap();
        agent.status = alien_core::ResourceStatus::Updating;
        agent.config = alien_core::Resource::new(worker("example.test/agent:2"));
        let controller = agent.internal_state.as_mut().unwrap();
        controller["state"] = json!("waitingForUpdate");
        controller["_controllerStateVersion"] = json!(1);
        let stuck = DeploymentState {
            platform: Platform::Kubernetes,
            status: DeploymentStatus::Updating,
            current_release: Some(release("rel_installed", "example.test/agent:1")),
            target_release: Some(target.clone()),
            stack_state: Some(rolling),
            error: None,
            environment_info: None,
            runtime_metadata: Some(alien_core::RuntimeMetadata {
                prepared_stack: Some(release("rel_installed", "example.test/agent:1").stack),
                pending_prepared_stack: Some(target.stack.clone()),
                pending_prepared_release_id: target.release_id.clone(),
                ..Default::default()
            }),
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        state.db.set_deployment_state(&stuck).await.unwrap();
        for pass in 2..4 {
            super::super::deployment::run_deployment_continuously(&state)
                .await
                .expect("the rollout keeps waiting");
            let after = state.db.get_deployment_state().await.unwrap().unwrap();
            assert_eq!(after.status, DeploymentStatus::Updating);
            assert_eq!(after.target_release, stuck.target_release);
            assert_eq!(telemetry_token(&stored), format!("ax_cap_v1_pass_{pass}"));
        }
    }

    /// The resent config of the installed release is stored without applying
    /// it only when nothing in it reaches the workloads. One that changes the
    /// environment (or settings or inputs) is new work and is applied.
    #[tokio::test]
    async fn a_resent_config_that_changes_the_workload_is_applied_not_just_stored() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        type Shared = Arc<Mutex<Value>>;
        async fn serve(State(response): State<Shared>, Json(_): Json<Value>) -> Json<Value> {
            Json(response.lock().unwrap().clone())
        }

        let vault_dir = tempfile::tempdir().unwrap();
        std::env::set_var("TEST_VAULT_DATA_DIR", vault_dir.path());
        let response = Arc::new(Mutex::new(json!({})));
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v1/sync", post(serve))
            .route(
                "/v1/identity/exchange",
                post(|| async {
                    Json(json!({
                        "token": "ax_cap_v1_fixture",
                        "expiresAt": chrono::Utc::now() + chrono::Duration::minutes(30),
                    }))
                }),
            )
            .with_state(response.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let data_dir = tempfile::tempdir().unwrap();
        let directory = data_dir.path().to_str().unwrap();
        let db = OperatorDb::new(directory, TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        db.set_deployment_id("dep_resent").await.unwrap();
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Test)
                .data_dir(directory)
                .encryption_key(TEST_ENCRYPTION_KEY)
                .sync(SyncConfig {
                    url: format!("http://{address}").parse().unwrap(),
                    token: String::new(),
                })
                .build(),
            db: Arc::new(db),
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let client = create_authenticated_client("ax_dep_test").unwrap();
        let url = format!("http://{address}");
        let release = ReleaseInfo {
            release_id: Some("rel_installed".to_string()),
            version: Some("1.0.0".to_string()),
            description: None,
            stack: Stack::new("resent".to_string())
                .add(
                    alien_core::Storage::new("files".to_string()).build(),
                    alien_core::ResourceLifecycle::Frozen,
                )
                .build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        let config = alien_core::DeploymentConfig::builder()
            .stack_settings(Default::default())
            .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                variables: Vec::new(),
                hash: String::new(),
                created_at: String::new(),
            })
            .allow_frozen_changes(false)
            .external_bindings(Default::default())
            .build();
        *response.lock().unwrap() = json!({
            "executionClaim": { "operationId": "duop_install", "attemptId": "att_1" },
            "target": { "releaseInfo": release, "config": config },
        });
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        run_deployment_until_idle(&state).await;
        assert!(state.db.get_deployment_config().await.unwrap().is_none());

        // The Operator enrolled; it has no config, and the manager sends the
        // installed release again, with no claim and a changed variable.
        state
            .db
            .write_daily_identity(&crate::daily_identity::DailyIdentityState {
                manager_url: url.clone(),
                audience: url.clone(),
                deployment_id: "dep_resent".into(),
                current: "ax_day_v1_fixture".into(),
                pending: None,
                pending_started_at: None,
                expires_at: chrono::Utc::now() + chrono::Duration::hours(24),
                enrolled_code_hash: None,
                collects_host: false,
                pending_enrollment: None,
                previous: None,
                store_version: Default::default(),
            })
            .await
            .unwrap();
        let mut changed = config.clone();
        changed.runtime_identity_audience = Some(url.clone());
        changed
            .environment_variables
            .variables
            .push(alien_core::EnvironmentVariable {
                name: "MODE".to_string(),
                value: "changed".to_string(),
                var_type: alien_core::EnvironmentVariableType::Plain,
                target_resources: None,
            });
        *response.lock().unwrap() = json!({
            "target": { "releaseInfo": release, "config": changed },
        });
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let accepted = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(
            accepted.status,
            DeploymentStatus::UpdatePending,
            "a changed environment must reach the workloads"
        );

        server.abort();
        std::env::remove_var("TEST_VAULT_DATA_DIR");
    }

    /// A token-mode Operator clears its config after each apply. Once it enrolls
    /// with a code it needs that config to refresh workload credentials, so it
    /// asks for it, and refreshes the release the manager sends again in place.
    #[tokio::test]
    async fn an_operator_that_enrolled_after_a_token_install_gets_its_config_back() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        type Shared = (Arc<Mutex<Value>>, Arc<Mutex<Vec<Value>>>);
        async fn serve(
            State((response, requests)): State<Shared>,
            Json(body): Json<Value>,
        ) -> Json<Value> {
            requests.lock().unwrap().push(body);
            Json(response.lock().unwrap().clone())
        }

        let vault_dir = tempfile::tempdir().unwrap();
        std::env::set_var("TEST_VAULT_DATA_DIR", vault_dir.path());
        let response = Arc::new(Mutex::new(json!({})));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v1/sync", post(serve))
            .route(
                "/v1/identity/exchange",
                post(|| async {
                    Json(json!({
                        "token": "ax_cap_v1_fixture",
                        "expiresAt": chrono::Utc::now() + chrono::Duration::minutes(30),
                    }))
                }),
            )
            .with_state((response.clone(), requests.clone()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let data_dir = tempfile::tempdir().unwrap();
        let directory = data_dir.path().to_str().unwrap();
        let db = OperatorDb::new(directory, TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        db.set_deployment_id("dep_enrolled").await.unwrap();
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Test)
                .data_dir(directory)
                .encryption_key(TEST_ENCRYPTION_KEY)
                .sync(SyncConfig {
                    url: format!("http://{address}").parse().unwrap(),
                    token: String::new(),
                })
                .build(),
            db: Arc::new(db),
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let client = create_authenticated_client("ax_dep_test").unwrap();
        let url = format!("http://{address}");
        let release = ReleaseInfo {
            release_id: Some("rel_installed".to_string()),
            version: Some("1.0.0".to_string()),
            description: None,
            stack: Stack::new("enrolled".to_string())
                .add(
                    alien_core::Storage::new("files".to_string()).build(),
                    alien_core::ResourceLifecycle::Frozen,
                )
                .build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        let mut config = alien_core::DeploymentConfig::builder()
            .stack_settings(Default::default())
            .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                variables: Vec::new(),
                hash: String::new(),
                created_at: String::new(),
            })
            .allow_frozen_changes(false)
            .external_bindings(Default::default())
            .build();
        let claim = json!({ "operationId": "duop_install", "attemptId": "att_1" });

        // Token install: the applied config is cleared.
        *response.lock().unwrap() = json!({
            "executionClaim": claim,
            "target": { "releaseInfo": release, "config": config },
        });
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        run_deployment_until_idle(&state).await;
        assert!(state.db.get_deployment_config().await.unwrap().is_none());
        let installed = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(installed.status, DeploymentStatus::Running);
        let ready_before = storage_ready_checks(&installed);

        // helm upgrade to a code: the Operator enrolls. Without its config it
        // cannot refresh the workloads.
        state
            .db
            .write_daily_identity(&crate::daily_identity::DailyIdentityState {
                manager_url: url.clone(),
                audience: url.clone(),
                deployment_id: "dep_enrolled".into(),
                current: "ax_day_v1_fixture".into(),
                pending: None,
                pending_started_at: None,
                expires_at: chrono::Utc::now() + chrono::Duration::hours(24),
                enrolled_code_hash: None,
                collects_host: false,
                pending_enrollment: None,
                previous: None,
                store_version: Default::default(),
            })
            .await
            .unwrap();
        assert!(
            super::super::deployment::run_deployment_continuously(&state)
                .await
                .is_err()
        );

        // The Operator says its config is missing; the manager sends the
        // running release again, with no claim.
        config.runtime_identity_audience = Some(url.clone());
        *response.lock().unwrap() = json!({
            "target": { "releaseInfo": release, "config": config },
        });
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let asked = requests.lock().unwrap().last().cloned().unwrap();
        assert_eq!(asked["installedConfigMissing"], json!(true), "{asked}");
        let accepted = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(accepted.status, DeploymentStatus::Running);
        run_deployment_until_idle(&state).await;
        let refreshed = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(refreshed.status, DeploymentStatus::Running);
        assert!(refreshed.target_release.is_none());
        assert!(storage_ready_checks(&refreshed) > ready_before);
        assert!(state.db.get_deployment_config().await.unwrap().is_some());

        // Idle passes now refresh with the kept config, and stop asking.
        *response.lock().unwrap() = json!({});
        super::super::deployment::run_deployment_continuously(&state)
            .await
            .expect("the installed config is back");
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let later = requests.lock().unwrap().last().cloned().unwrap();
        assert!(later.get("installedConfigMissing").is_none(), "{later}");

        // The config the previous pod saved before enrollment holds no
        // commands key for a receiver built before capability files, and that
        // receiver still has the deployment token. The manager's answer is
        // applied again, so the receiver gets the key, not refreshed in place.
        let receiver_release = ReleaseInfo {
            release_id: Some("rel_installed".to_string()),
            version: Some("1.0.0".to_string()),
            description: None,
            stack: Stack::new("enrolled".to_string())
                .add(
                    container_receiver("api", false),
                    alien_core::ResourceLifecycle::Live,
                )
                .build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        let mut keyless = config.clone();
        keyless.runtime_identity_audience = None;
        let mut settled_state = state.db.get_deployment_state().await.unwrap().unwrap();
        settled_state.current_release = Some(receiver_release.clone());
        state.db.set_deployment_state(&settled_state).await.unwrap();
        state.db.set_deployment_config(&keyless).await.unwrap();
        *response.lock().unwrap() = json!({
            "target": { "releaseInfo": receiver_release, "config": config },
        });
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let asked = requests.lock().unwrap().last().cloned().unwrap();
        assert_eq!(asked["installedConfigMissing"], json!(true), "{asked}");
        let applying = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(applying.status, DeploymentStatus::UpdatePending);
        assert_eq!(
            applying
                .target_release
                .as_ref()
                .and_then(|release| release.release_id.as_deref()),
            Some("rel_installed")
        );

        // The Operator restarted with that update still pending and the config
        // still unusable: it asks again instead of waiting for work that never
        // comes.
        state.db.set_deployment_config(&keyless).await.unwrap();
        *response.lock().unwrap() = json!({});
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let asked = requests.lock().unwrap().last().cloned().unwrap();
        assert_eq!(asked["installedConfigMissing"], json!(true), "{asked}");

        server.abort();
        std::env::remove_var("TEST_VAULT_DATA_DIR");
    }

    /// A manager that grants no execution claim sends a target while the release
    /// still has to be applied, and nothing once it ran. The Operator must apply
    /// that target once. It used to replay the target it stored from the last
    /// sync on every later sync, so a settled deployment went from Running to
    /// UpdatePending and back every sync interval.
    #[tokio::test]
    async fn a_target_without_a_claim_is_applied_once() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        async fn serve(State(response): State<Arc<Mutex<Value>>>) -> Json<Value> {
            Json(response.lock().unwrap().clone())
        }

        let vault_dir = tempfile::tempdir().unwrap();
        std::env::set_var("TEST_VAULT_DATA_DIR", vault_dir.path());
        let response = Arc::new(Mutex::new(json!({})));
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v1/sync", post(serve))
            .with_state(response.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let data_dir = tempfile::tempdir().unwrap();
        let directory = data_dir.path().to_str().unwrap();
        let db = OperatorDb::new(directory, TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        db.set_deployment_id("dep_unclaimed").await.unwrap();
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Test)
                .data_dir(directory)
                .encryption_key(TEST_ENCRYPTION_KEY)
                .sync(SyncConfig {
                    url: format!("http://{address}").parse().unwrap(),
                    token: String::new(),
                })
                .build(),
            db: Arc::new(db),
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let client = create_authenticated_client("ax_dep_test").unwrap();
        let url = format!("http://{address}");
        let release = ReleaseInfo {
            release_id: Some("rel_unclaimed".to_string()),
            version: Some("1.0.0".to_string()),
            description: None,
            stack: Stack::new("unclaimed".to_string())
                .add(
                    alien_core::Storage::new("files".to_string()).build(),
                    alien_core::ResourceLifecycle::Frozen,
                )
                .build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        let config = alien_core::DeploymentConfig::builder()
            .stack_settings(Default::default())
            .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                variables: Vec::new(),
                hash: String::new(),
                created_at: String::new(),
            })
            .allow_frozen_changes(false)
            .external_bindings(Default::default())
            .build();

        *response.lock().unwrap() = json!({
            "target": { "releaseInfo": release, "config": config },
        });
        assert!(sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap());
        run_deployment_until_idle(&state).await;
        let applied = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(applied.status, DeploymentStatus::Running);
        assert!(applied.target_release.is_none());

        // The manager has nothing more to send. Each later sync replays the
        // stored target as a maintenance refresh of the installed release, and
        // must leave the settled deployment Running, never apply it again.
        *response.lock().unwrap() = json!({});
        for _ in 0..3 {
            sync_with_manager(&state, &client, &url, false, None)
                .await
                .unwrap();
            let settled = state.db.get_deployment_state().await.unwrap().unwrap();
            assert_eq!(settled.status, DeploymentStatus::Running);
            run_deployment_until_idle(&state).await;
            let after = state.db.get_deployment_state().await.unwrap().unwrap();
            assert_eq!(after.status, DeploymentStatus::Running);
        }

        server.abort();
        std::env::remove_var("TEST_VAULT_DATA_DIR");
    }

    /// A pull Operator never ran Ready on a settled deployment: every maintenance
    /// claim was re-applied as an update, whose executor skips Running resources.
    /// Ready-time repairs (linked-binding drift, Kubernetes endpoint and health
    /// checks) therefore never ran on Operator deployments. This drives the real
    /// sync and deployment loops against a stub manager on the test platform.
    #[tokio::test]
    async fn a_maintenance_claim_runs_ready_on_the_installed_release() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        type Response = Arc<Mutex<Value>>;
        async fn serve(State(response): State<Response>) -> Json<Value> {
            Json(response.lock().unwrap().clone())
        }

        let vault_dir = tempfile::tempdir().unwrap();
        std::env::set_var("TEST_VAULT_DATA_DIR", vault_dir.path());
        let response: Response = Arc::new(Mutex::new(json!({})));
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v1/sync", post(serve))
            .with_state(response.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let data_dir = tempfile::tempdir().unwrap();
        let directory = data_dir.path().to_str().unwrap();
        let db = OperatorDb::new(directory, TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        db.set_deployment_id("dep_maintenance").await.unwrap();
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Test)
                .data_dir(directory)
                .encryption_key(TEST_ENCRYPTION_KEY)
                .build(),
            db: Arc::new(db),
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let client = create_authenticated_client("ax_dep_test").unwrap();
        let url = format!("http://{address}");
        let release = ReleaseInfo {
            release_id: Some("rel_installed".to_string()),
            version: Some("1.0.0".to_string()),
            description: None,
            stack: Stack::new("maintenance".to_string())
                .add(
                    alien_core::Storage::new("files".to_string()).build(),
                    alien_core::ResourceLifecycle::Frozen,
                )
                .build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        let config = alien_core::DeploymentConfig::builder()
            .stack_settings(Default::default())
            .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                variables: Vec::new(),
                hash: String::new(),
                created_at: String::new(),
            })
            .allow_frozen_changes(false)
            .external_bindings(Default::default())
            .build();
        let target = json!({ "releaseInfo": release, "config": config });
        let claim = |operation: &str, attempt: &str| json!({ "operationId": operation, "attemptId": attempt });

        // The first apply installs the release and records its operation.
        *response.lock().unwrap() =
            json!({ "executionClaim": claim("duop_install", "att_1"), "target": target });
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        run_deployment_until_idle(&state).await;
        let installed = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(installed.status, DeploymentStatus::Running);
        assert_eq!(
            state
                .db
                .get_applied_operation_id()
                .await
                .unwrap()
                .as_deref(),
            Some("duop_install")
        );
        let ready_before = storage_ready_checks(&installed);

        // Platform claims maintenance on the applied operation. The Operator keeps
        // the deployment Running and runs every Ready handler once.
        *response.lock().unwrap() =
            json!({ "executionClaim": claim("duop_install", "att_2"), "target": target });
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let accepted = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(accepted.status, DeploymentStatus::Running);
        run_deployment_until_idle(&state).await;
        let refreshed = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(refreshed.status, DeploymentStatus::Running);
        assert!(
            storage_ready_checks(&refreshed) > ready_before,
            "maintenance must run Ready on the Running storage ({} -> {})",
            ready_before,
            storage_ready_checks(&refreshed)
        );
        assert!(refreshed.target_release.is_none());
        assert!(state.db.get_deployment_config().await.unwrap().is_none());
        assert_eq!(
            state
                .db
                .get_applied_operation_id()
                .await
                .unwrap()
                .as_deref(),
            Some("duop_install")
        );

        // New work under another operation, even for the same release (a config
        // change), is still applied as an update.
        *response.lock().unwrap() =
            json!({ "executionClaim": claim("duop_config", "att_1"), "target": target });
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let update = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(update.status, DeploymentStatus::UpdatePending);
        run_deployment_until_idle(&state).await;
        assert_eq!(
            state
                .db
                .get_applied_operation_id()
                .await
                .unwrap()
                .as_deref(),
            Some("duop_config")
        );

        server.abort();
        std::env::remove_var("TEST_VAULT_DATA_DIR");
    }

    /// Consume a sync request left by earlier steps, if any.
    async fn drain_sync_request(state: &OperatorState) {
        let _ = tokio::time::timeout(std::time::Duration::ZERO, state.db.wait_for_sync()).await;
    }

    /// A certificate the platform issues while an operation runs reaches the
    /// Operator on the sync that carries the in-progress claim: only the
    /// domain metadata of the stored configuration (and of the stored target,
    /// which later syncs replay) changes. The claim, the target's release and
    /// the status stay, and nothing else in the configuration moves.
    #[tokio::test]
    async fn live_domain_metadata_reaches_an_operation_in_progress() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        type Response = Arc<Mutex<Value>>;
        async fn serve(State(response): State<Response>) -> Json<Value> {
            Json(response.lock().unwrap().clone())
        }

        let vault_dir = tempfile::tempdir().unwrap();
        std::env::set_var("TEST_VAULT_DATA_DIR", vault_dir.path());
        let response: Response = Arc::new(Mutex::new(json!({})));
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v1/sync", post(serve))
            .with_state(response.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let data_dir = tempfile::tempdir().unwrap();
        let directory = data_dir.path().to_str().unwrap();
        let db = OperatorDb::new(directory, TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        db.set_deployment_id("dep_live_domain").await.unwrap();
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Test)
                .data_dir(directory)
                .encryption_key(TEST_ENCRYPTION_KEY)
                .build(),
            db: Arc::new(db),
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let client = create_authenticated_client("ax_dep_test").unwrap();
        let url = format!("http://{address}");
        let release = ReleaseInfo {
            release_id: Some("rel_install".to_string()),
            version: Some("1.0.0".to_string()),
            description: None,
            stack: Stack::new("live-domain".to_string())
                .add(
                    alien_core::Storage::new("files".to_string()).build(),
                    alien_core::ResourceLifecycle::Frozen,
                )
                .build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        let metadata = |status: alien_core::CertificateStatus| {
            let issued = status == alien_core::CertificateStatus::Issued;
            alien_core::DomainMetadata {
                base_domain: "example.test".to_string(),
                public_subdomain: "k8f2j3".to_string(),
                hosted_zone_id: "zone".to_string(),
                resources: std::collections::HashMap::from([(
                    "api".to_string(),
                    alien_core::ResourceDomainInfo {
                        fqdn: "api.k8f2j3.example.test".to_string(),
                        certificate_id: "cert_1".to_string(),
                        certificate_status: status,
                        dns_status: alien_core::DnsRecordStatus::Pending,
                        dns_error: None,
                        certificate_chain: issued.then(|| "CHAIN".to_string()),
                        private_key: issued.then(|| "KEY".to_string()),
                        issued_at: issued.then(|| "2026-01-01T00:00:00Z".to_string()),
                        endpoints: Default::default(),
                        aliases: Vec::new(),
                    },
                )]),
            }
        };
        let config = alien_core::DeploymentConfig::builder()
            .stack_settings(Default::default())
            .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                variables: vec![alien_core::EnvironmentVariable {
                    name: "MODE".to_string(),
                    value: "claimed".to_string(),
                    var_type: alien_core::EnvironmentVariableType::Plain,
                    target_resources: None,
                }],
                hash: String::new(),
                created_at: String::new(),
            })
            .allow_frozen_changes(false)
            .external_bindings(Default::default())
            .domain_metadata(metadata(alien_core::CertificateStatus::Pending))
            .build();
        let claim = json!({ "operationId": "duop_install", "attemptId": "att_1" });

        // The claim arrives with the certificate still pending.
        *response.lock().unwrap() = json!({
            "executionClaim": claim,
            "target": { "releaseInfo": release, "config": config },
            "domainMetadata": metadata(alien_core::CertificateStatus::Pending),
        });
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let state_before = state.db.get_deployment_state().await.unwrap().unwrap();
        let config_before = state.db.get_deployment_config().await.unwrap().unwrap();
        let execution_before = state.db.get_sync_execution().await.unwrap().unwrap();
        assert_eq!(
            config_before.domain_metadata,
            Some(metadata(alien_core::CertificateStatus::Pending))
        );

        // The certificate is issued while the claim is in progress: the sync
        // carries the claim and the metadata, and no target.
        *response.lock().unwrap() = json!({
            "executionClaim": claim,
            "domainMetadata": metadata(alien_core::CertificateStatus::Issued),
        });
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();

        let issued = metadata(alien_core::CertificateStatus::Issued);
        let config_after = state.db.get_deployment_config().await.unwrap().unwrap();
        assert_eq!(config_after.domain_metadata, Some(issued.clone()));
        let mut expected = config_before.clone();
        expected.domain_metadata = Some(issued.clone());
        assert_eq!(
            serde_json::to_value(&config_after).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "only the domain metadata of the configuration changes"
        );
        let state_after = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(state_after.status, state_before.status);
        assert_eq!(
            serde_json::to_value(&state_after.target_release).unwrap(),
            serde_json::to_value(&state_before.target_release).unwrap()
        );
        let execution_after = state.db.get_sync_execution().await.unwrap().unwrap();
        assert_eq!(execution_after.claim, execution_before.claim);
        let stored_target = execution_after.target.expect("the target stays stored");
        assert_eq!(stored_target.config.domain_metadata, Some(issued.clone()));
        let mut stored_expected = execution_before.target.unwrap().config;
        stored_expected.domain_metadata = Some(issued.clone());
        assert_eq!(
            serde_json::to_value(&stored_target.config).unwrap(),
            serde_json::to_value(&stored_expected).unwrap(),
            "only the domain metadata of the stored target changes"
        );

        // A later sync with the claim and nothing else replays the stored
        // target; the metadata stays.
        *response.lock().unwrap() = json!({ "executionClaim": claim });
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let replayed = state.db.get_deployment_config().await.unwrap().unwrap();
        assert_eq!(replayed.domain_metadata, Some(issued));

        server.abort();
        std::env::remove_var("TEST_VAULT_DATA_DIR");
    }

    /// A manager that issues no execution claims (the OSS SQLite manager) sends
    /// `{}` once the release is installed. The Operator used to replay the stored
    /// install target as a new update on every sync, so the deployment never
    /// stayed Running long enough for the maintenance refresh to run Ready.
    #[tokio::test]
    async fn a_claimless_manager_refreshes_instead_of_reapplying() {
        alien_deployment::set_ephemeral_secrets_digest_key();
        type Response = Arc<Mutex<Value>>;
        async fn serve(State(response): State<Response>) -> Json<Value> {
            Json(response.lock().unwrap().clone())
        }

        let vault_dir = tempfile::tempdir().unwrap();
        std::env::set_var("TEST_VAULT_DATA_DIR", vault_dir.path());
        let response: Response = Arc::new(Mutex::new(json!({})));
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v1/sync", post(serve))
            .with_state(response.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let data_dir = tempfile::tempdir().unwrap();
        let directory = data_dir.path().to_str().unwrap();
        let db = OperatorDb::new(directory, TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        db.set_deployment_id("dep_claimless").await.unwrap();
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Test)
                .data_dir(directory)
                .encryption_key(TEST_ENCRYPTION_KEY)
                .build(),
            db: Arc::new(db),
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let client = create_authenticated_client("ax_dep_test").unwrap();
        let url = format!("http://{address}");
        let release = ReleaseInfo {
            release_id: Some("rel_installed".to_string()),
            version: Some("1.0.0".to_string()),
            description: None,
            stack: Stack::new("claimless".to_string())
                .add(
                    alien_core::Storage::new("files".to_string()).build(),
                    alien_core::ResourceLifecycle::Frozen,
                )
                .build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        let config = |allow_frozen_changes: bool| {
            alien_core::DeploymentConfig::builder()
                .stack_settings(Default::default())
                .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                    variables: Vec::new(),
                    hash: String::new(),
                    created_at: String::new(),
                })
                .allow_frozen_changes(allow_frozen_changes)
                .external_bindings(Default::default())
                .build()
        };

        // The first sync delivers the install target without a claim.
        *response.lock().unwrap() =
            json!({ "target": { "releaseInfo": release, "config": config(false) } });
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        run_deployment_until_idle(&state).await;
        let installed = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(installed.status, DeploymentStatus::Running);
        let ready_before = storage_ready_checks(&installed);

        // Nothing changed: the manager sends `{}`. The Operator stays Running
        // and runs every Ready handler instead of re-applying the release.
        *response.lock().unwrap() = json!({});
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let accepted = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(
            accepted.status,
            DeploymentStatus::Running,
            "an empty sync must not turn into an update"
        );
        drain_sync_request(&state).await;
        run_deployment_until_idle(&state).await;
        let refreshed = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(refreshed.status, DeploymentStatus::Running);
        assert!(
            storage_ready_checks(&refreshed) > ready_before,
            "an empty sync must run Ready on the Running storage ({} -> {})",
            ready_before,
            storage_ready_checks(&refreshed)
        );
        // No claim waits for this refresh's result. An immediate sync would
        // replay the stored target and start the next refresh at once, so the
        // Operator would refresh and sync in a tight loop.
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(200),
                state.db.wait_for_sync()
            )
            .await
            .is_err(),
            "a claimless refresh must wait for the sync interval, not request a sync"
        );

        // A fresh claimless target for the same release with changed
        // configuration is still applied as an update.
        *response.lock().unwrap() =
            json!({ "target": { "releaseInfo": release, "config": config(true) } });
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let update = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(update.status, DeploymentStatus::UpdatePending);
        run_deployment_until_idle(&state).await;
        let updated = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(updated.status, DeploymentStatus::Running);

        // The Operator stored a claimless target that changes the approved
        // configuration, then stopped before accepting it. When it comes back
        // the manager sends `{}`. Replaying that target is new work: running it
        // as a refresh would put an unapproved configuration in place.
        let mut changed = config(true);
        changed
            .environment_variables
            .variables
            .push(alien_core::EnvironmentVariable {
                name: "MODE".to_string(),
                value: "changed".to_string(),
                var_type: alien_core::EnvironmentVariableType::Plain,
                target_resources: None,
            });
        let session = state
            .db
            .get_sync_execution()
            .await
            .unwrap()
            .expect("the sync loop stored its session")
            .session;
        state
            .db
            .set_sync_execution(
                &session,
                None,
                Some(&alien_core::sync::TargetDeployment {
                    release_info: release.clone(),
                    config: changed,
                    signed_config: None,
                }),
            )
            .await
            .unwrap();
        *response.lock().unwrap() = json!({});
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let replayed = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(
            replayed.status,
            DeploymentStatus::UpdatePending,
            "a replayed target that changes the approved configuration must apply as an update"
        );
        run_deployment_until_idle(&state).await;
        let reapplied = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(reapplied.status, DeploymentStatus::Running);

        server.abort();
        std::env::remove_var("TEST_VAULT_DATA_DIR");
    }

    /// Serves the Kubernetes list calls the observe pass makes for one
    /// Helm-installed Deployment in namespace `shop`, and returns a service
    /// provider whose Kubernetes clients talk to it.
    async fn stub_kubernetes_api(image_id: &str) -> Arc<dyn alien_infra::PlatformServiceProvider> {
        fn list(api_version: &str, kind: &str, items: Value) -> Value {
            json!({ "apiVersion": api_version, "kind": kind, "metadata": {}, "items": items })
        }
        let deployments = list(
            "apps/v1",
            "DeploymentList",
            json!([{
                "metadata": {
                    "name": "api",
                    "namespace": "shop",
                    "labels": {
                        "helm.sh/chart": "shop-1.4.0",
                        "app.kubernetes.io/version": "1.4.0"
                    }
                },
                "spec": {
                    "selector": { "matchLabels": { "app": "api" } },
                    "template": {
                        "metadata": { "labels": { "app": "api" } },
                        "spec": { "containers": [{ "name": "api" }] }
                    }
                },
                "status": { "replicas": 1, "readyReplicas": 1 }
            }]),
        );
        let pods = list(
            "v1",
            "PodList",
            json!([{
                "metadata": { "name": "api-7d9f", "namespace": "shop" },
                "spec": { "containers": [{ "name": "api" }] },
                "status": {
                    "phase": "Running",
                    "containerStatuses": [{
                        "name": "api",
                        "ready": true,
                        "restartCount": 0,
                        "image": "registry.example.com/shop/api:1.4.0",
                        "imageID": image_id
                    }]
                }
            }]),
        );
        let statefulsets = list("apps/v1", "StatefulSetList", json!([]));
        let daemonsets = list("apps/v1", "DaemonSetList", json!([]));
        let events = list("v1", "EventList", json!([]));
        let metrics = list("metrics.k8s.io/v1beta1", "PodMetricsList", json!([]));
        let app = Router::new()
            .route(
                "/apis/apps/v1/namespaces/shop/deployments",
                get(move || async move { Json(deployments) }),
            )
            .route(
                "/apis/apps/v1/namespaces/shop/statefulsets",
                get(move || async move { Json(statefulsets) }),
            )
            .route(
                "/apis/apps/v1/namespaces/shop/daemonsets",
                get(move || async move { Json(daemonsets) }),
            )
            .route(
                "/api/v1/namespaces/shop/pods",
                get(move || async move { Json(pods) }),
            )
            .route(
                "/api/v1/namespaces/shop/events",
                get(move || async move { Json(events) }),
            )
            .route(
                "/apis/metrics.k8s.io/v1beta1/namespaces/shop/pods",
                get(move || async move { Json(metrics) }),
            );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind stub Kubernetes API");
        let address = listener.local_addr().expect("stub Kubernetes address");
        tokio::spawn(async move { axum::serve(listener, app).await });

        let client = Arc::new(
            KubernetesClient::new(KubernetesClientConfig::Manual {
                server_url: format!("http://{address}"),
                certificate_authority_data: None,
                insecure_skip_tls_verify: None,
                client_certificate_data: None,
                client_key_data: None,
                token: Some("test-token".to_string()),
                username: None,
                password: None,
                namespace: Some("shop".to_string()),
                additional_headers: HashMap::new(),
            })
            .await
            .expect("create stub Kubernetes client"),
        );
        let mut provider = MockPlatformServiceProvider::new();
        let deployment_client: Arc<dyn DeploymentApi> = client.clone();
        let pod_client: Arc<dyn PodApi> = client.clone();
        let event_client: Arc<dyn EventApi> = client.clone();
        let metrics_client: Arc<dyn MetricsApi> = client;
        provider
            .expect_get_kubernetes_deployment_client()
            .returning(move |_| Ok(deployment_client.clone()));
        provider
            .expect_get_kubernetes_pod_client()
            .returning(move |_| Ok(pod_client.clone()));
        provider
            .expect_get_kubernetes_event_client()
            .returning(move |_| Ok(event_client.clone()));
        provider
            .expect_get_kubernetes_metrics_client()
            .returning(move |_| Ok(metrics_client.clone()));
        provider.expect_without_interceptors().returning(|| None);
        Arc::new(provider)
    }

    fn earlier_tick_inventory() -> Vec<ObservedInventoryBatch> {
        vec![ObservedInventoryBatch {
            source_kind: "operator".to_string(),
            inventory_scope: "kubernetes:apps/v1:Deployment:shop".to_string(),
            controller_platform: Platform::Kubernetes,
            backend: HeartbeatBackend::Kubernetes,
            observed_at: "2026-09-23T10:00:00Z".parse().unwrap(),
            complete: true,
            resources: vec![ObservedResourceSample {
                deployment_id: Some("dep_remote".to_string()),
                raw_identity: "apps/v1:Deployment:shop:api".to_string(),
                provider_kind: "apps/v1/Deployment".to_string(),
                display_name: "api".to_string(),
                namespace: Some("shop".to_string()),
                region: None,
                scope: None,
                resource_type_hint: None,
                version: None,
                alien_resource_id: None,
                health: ObservedHealth::Healthy,
                lifecycle: ProviderLifecycleState::Running,
                message: None,
                partial: false,
                provider_stale: false,
                counts: None,
                collection_issues: vec![],
                labels: BTreeMap::from([("helm.sh/chart".to_string(), "shop-1.3.0".to_string())]),
                attributes: BTreeMap::new(),
                raw: vec![],
                images: vec![ContainerImageIdentity {
                    name: "api".to_string(),
                    image: "registry.example.com/shop/api:1.3.0".to_string(),
                    digest: None,
                }],
            }],
        }]
    }

    #[tokio::test]
    async fn empty_sync_acknowledgment_clears_the_durable_completed_receipt() {
        let body = captured_sync_request_with_receipt(
            |data_dir, sync| SyncFixture {
                config: OperatorConfig::builder()
                    .platform(Platform::Aws)
                    .operator_permission("diagnostics")
                    .sync(sync)
                    .data_dir(data_dir)
                    .encryption_key(TEST_ENCRYPTION_KEY)
                    .build(),
                status: DeploymentStatus::Running,
                pending_inventory: vec![],
                service_provider: None,
            },
            Some(alien_core::sync::SyncExecutionClaim {
                operation_id: "duop_receipt".into(),
                attempt_id: "duat_receipt".into(),
            }),
        )
        .await;
        assert_eq!(body["executionClaim"]["operationId"], "duop_receipt");
        assert_eq!(body["executionClaim"]["attemptId"], "duat_receipt");
    }

    #[tokio::test]
    async fn repeated_failed_target_refreshes_credentials_without_restarting_execution() {
        for claimed in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let db = OperatorDb::new(directory.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap();
            db.set_deployment_id("dep_retry").await.unwrap();
            let target: alien_core::sync::TargetDeployment = serde_json::from_value(json!({
                "releaseInfo": {"releaseId": "rel_retry", "stack": {"id": "retry", "resources": {}}},
                "config": {"environmentVariables": {"variables": [], "hash": "", "createdAt": "first"}}
            })).unwrap();
            let current: DeploymentState = serde_json::from_value(json!({
                "platform": "aws", "status": "update-failed", "protocolVersion": CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                "targetRelease": target.release_info
            })).unwrap();
            db.set_deployment_state(&current).await.unwrap();
            db.set_deployment_config(&target.config).await.unwrap();
            let claim = claimed.then(|| alien_core::sync::SyncExecutionClaim {
                operation_id: "operation_retry".into(),
                attempt_id: "attempt_retry".into(),
            });
            db.set_sync_execution("session_retry", claim.as_ref(), Some(&target))
                .await
                .unwrap();
            let mut refreshed = target.clone();
            refreshed.config.deployment_token = Some("refreshed-token".into());
            refreshed.config.environment_variables.created_at = "second".into();
            let response = Arc::new(Mutex::new(
                json!({"target": refreshed, "executionClaim": claim}),
            ));
            let served = response.clone();
            let app = Router::new().route(
                "/v1/sync",
                post(move || {
                    let response = served.lock().unwrap().clone();
                    async move { Json(response) }
                }),
            );
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let state = OperatorState {
                config: OperatorConfig::builder()
                    .platform(Platform::Aws)
                    .operator_permission("diagnostics")
                    .data_dir(directory.path().to_str().unwrap())
                    .encryption_key(TEST_ENCRYPTION_KEY)
                    .build(),
                db: Arc::new(db),
                service_provider: None,
                operations_sync_handler: None,
                pod_log_collection: false,
                cancel: CancellationToken::new(),
            };
            let client = create_authenticated_client("ax_dep_test").unwrap();
            sync_with_manager(&state, &client, &url, false, None)
                .await
                .unwrap();
            assert_eq!(
                state
                    .db
                    .get_deployment_state()
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                DeploymentStatus::UpdateFailed
            );
            assert_eq!(
                state
                    .db
                    .get_deployment_config()
                    .await
                    .unwrap()
                    .unwrap()
                    .deployment_token
                    .as_deref(),
                Some("refreshed-token")
            );
            // An explicit new claim or a corrected input remains executable.
            if claimed {
                response.lock().unwrap()["executionClaim"]["attemptId"] = "attempt_explicit".into();
            } else {
                response.lock().unwrap()["target"]["config"]["inputValues"] =
                    json!({"enabled": true});
            }
            sync_with_manager(&state, &client, &url, false, None)
                .await
                .unwrap();
            assert_eq!(
                state
                    .db
                    .get_deployment_state()
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                DeploymentStatus::UpdatePending
            );
            server.abort();
        }
    }

    #[tokio::test]
    async fn rejected_execution_claim_is_discarded_before_requesting_a_fresh_claim() {
        type Requests = Arc<Mutex<Vec<Value>>>;
        async fn serve(
            State((code, requests)): State<(String, Requests)>,
            Json(body): Json<Value>,
        ) -> (axum::http::StatusCode, Json<Value>) {
            requests.lock().unwrap().push(body.clone());
            if body
                .get("executionClaim")
                .is_some_and(|claim| claim["attemptId"] == "attempt_expired")
            {
                return (
                    axum::http::StatusCode::CONFLICT,
                    Json(json!({
                        "code": code, "message": "Execution claim rejected", "retryable": true,
                        "internal": false, "httpStatusCode": 409
                    })),
                );
            }
            (
                axum::http::StatusCode::OK,
                Json(json!({"executionClaim": {
                    "operationId": "operation_current", "attemptId": "attempt_fresh"
                }})),
            )
        }
        for code in [
            "DEPLOYMENT_LEASE_LOST",
            "DEPLOYMENT_UPDATE_CLAIM_LOST",
            "FORBIDDEN",
            "UNAVAILABLE",
        ] {
            let requests: Requests = Arc::new(Mutex::new(Vec::new()));
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let app = Router::new()
                .route("/v1/sync", post(serve))
                .with_state((code.to_string(), requests.clone()));
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let directory = tempfile::tempdir().unwrap();
            let db = OperatorDb::new(directory.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap();
            db.set_deployment_id("dep_receipt").await.unwrap();
            let current: DeploymentState = serde_json::from_value(json!({
                "platform": "aws", "status": "running", "protocolVersion": CURRENT_DEPLOYMENT_PROTOCOL_VERSION
            })).unwrap();
            db.set_deployment_state(&current).await.unwrap();
            let claim = alien_core::sync::SyncExecutionClaim {
                operation_id: "operation_current".into(),
                attempt_id: "attempt_expired".into(),
            };
            let target: alien_core::sync::TargetDeployment = serde_json::from_value(json!({
                "releaseInfo": {"releaseId": "rel_current", "stack": {"id": "receipt", "resources": {}}},
                "config": {"deploymentName": "receipt", "environmentVariables": {"variables": [], "hash": "", "createdAt": "2026-01-01T00:00:00Z"}, "externalBindings": {}, "stackSettings": {"deploymentModel": "pull"}, "managerUrl": "https://manager.example.com"}
            })).unwrap();
            db.set_sync_execution("session_expired", Some(&claim), Some(&target))
                .await
                .unwrap();
            let state = OperatorState {
                config: OperatorConfig::builder()
                    .platform(Platform::Aws)
                    .operator_permission("diagnostics")
                    .data_dir(directory.path().to_str().unwrap())
                    .encryption_key(TEST_ENCRYPTION_KEY)
                    .build(),
                db: Arc::new(db),
                service_provider: None,
                operations_sync_handler: None,
                pod_log_collection: false,
                cancel: CancellationToken::new(),
            };
            let client = create_authenticated_client("ax_dep_test").unwrap();
            let error = sync_with_manager(&state, &client, &url, false, None)
                .await
                .unwrap_err();
            assert_eq!(error.code, code);
            let reopened = OperatorDb::new(directory.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap();
            let saved = reopened.get_sync_execution().await.unwrap().unwrap();
            assert_eq!(
                serde_json::to_value(reopened.get_deployment_state().await.unwrap().unwrap())
                    .unwrap(),
                serde_json::to_value(&current).unwrap()
            );
            if matches!(
                code,
                "DEPLOYMENT_LEASE_LOST" | "DEPLOYMENT_UPDATE_CLAIM_LOST"
            ) {
                assert!(
                    saved.claim.is_none(),
                    "Rejected claim must be discarded: {code}"
                );
                assert!(saved.target.is_none());
                assert_ne!(saved.session, "session_expired");
                sync_with_manager(&state, &client, &url, false, None)
                    .await
                    .unwrap();
                let requests = requests.lock().unwrap();
                assert_eq!(requests.len(), 2);
                assert!(requests[1].get("executionClaim").is_none());
                assert_eq!(requests[1]["session"], saved.session);
                drop(requests);
                assert_eq!(
                    reopened
                        .get_sync_execution()
                        .await
                        .unwrap()
                        .unwrap()
                        .claim
                        .unwrap()
                        .attempt_id,
                    "attempt_fresh"
                );
            } else {
                assert_eq!(saved.session, "session_expired");
                assert_eq!(saved.claim, Some(claim));
                assert_eq!(
                    serde_json::to_value(saved.target).unwrap(),
                    serde_json::to_value(Some(target)).unwrap()
                );
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn ecs_diagnostics_operator_reports_the_configured_application_release() {
        let body = captured_sync_request(|data_dir, sync| SyncFixture {
            config: OperatorConfig::builder()
                .platform(Platform::Aws)
                .operator_permission("diagnostics")
                .app_version("2026.09.1")
                .sync(sync)
                .data_dir(data_dir)
                .encryption_key(TEST_ENCRYPTION_KEY)
                .build(),
            status: DeploymentStatus::Running,
            pending_inventory: vec![],
            service_provider: None,
        })
        .await;

        assert_eq!(body["deploymentId"], "dep_remote");
        assert_eq!(
            body["currentState"]["currentRelease"]["version"],
            "2026.09.1"
        );
        assert_eq!(
            body["currentState"]["currentRelease"]["releaseId"],
            Value::Null
        );
        assert!(body.get("observedInventoryBatches").is_none());
        assert!(body.get("application").is_none());
    }

    #[tokio::test]
    async fn kubernetes_remote_operator_reports_chart_and_image_digests_it_observes() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let provider =
            stub_kubernetes_api(&format!("registry.example.com/shop/api@{digest}")).await;

        let body = captured_sync_request(|data_dir, sync| SyncFixture {
            config: OperatorConfig::builder()
                .platform(Platform::Kubernetes)
                .operator_permission("observe")
                .namespace("shop")
                .sync(sync)
                .data_dir(data_dir)
                .encryption_key(TEST_ENCRYPTION_KEY)
                .build(),
            status: DeploymentStatus::Running,
            pending_inventory: earlier_tick_inventory(),
            service_provider: Some(provider),
        })
        .await;

        let mut application = body["application"].clone();
        let observed_at = application
            .as_object_mut()
            .and_then(|report| report.remove("observedAt"))
            .expect("application report carries observedAt");
        assert!(observed_at.as_str().is_some_and(|at| at.starts_with("20")));
        assert_eq!(
            application,
            json!({
                "source": "kubernetes",
                "chartName": "shop",
                "chartVersion": "1.4.0",
                "images": [{
                    "workload": "apps/v1:Deployment:shop:api",
                    "container": "api",
                    "image": "registry.example.com/shop/api:1.4.0",
                    "digest": digest,
                }],
                "complete": true,
            })
        );
    }

    #[test]
    fn reports_versioned_operation_command_support_declared_by_the_receiver() {
        let capability = operation_command_address_capability(true);
        assert_eq!(capability.key, "operations.command-address-v1");
        assert_eq!(capability.state, OperatorCapabilityState::Granted);
    }

    #[test]
    fn does_not_report_versioned_command_support_without_receiver_opt_in() {
        let capability = operation_command_address_capability(false);
        assert_eq!(capability.key, "operations.command-address-v1");
        assert_eq!(capability.state, OperatorCapabilityState::Unavailable);
    }

    #[test]
    fn claims_dynamic_containers_only_when_the_chart_bound_their_role() {
        let config = |platform: Platform, namespace: Option<&str>, dynamic_containers: bool| {
            OperatorConfig::builder()
                .platform(platform)
                .maybe_namespace(namespace.map(str::to_string))
                .dynamic_containers(dynamic_containers)
                .data_dir("unused")
                .encryption_key(TEST_ENCRYPTION_KEY)
                .build()
        };
        let state = |config: OperatorConfig| {
            let capability = dynamic_containers_capability(&config);
            assert_eq!(capability.key, "dynamic-containers-v1");
            capability.state
        };

        assert_eq!(
            state(config(Platform::Kubernetes, Some("customer"), true)),
            OperatorCapabilityState::Granted
        );
        // A namespace install without the Role must not receive container targets.
        assert_eq!(
            state(config(Platform::Kubernetes, Some("customer"), false)),
            OperatorCapabilityState::Unavailable
        );
        assert_eq!(
            state(config(Platform::Kubernetes, None, true)),
            OperatorCapabilityState::Unavailable
        );
        assert_eq!(
            state(config(Platform::Aws, Some("customer"), true)),
            OperatorCapabilityState::Unavailable
        );
    }

    #[tokio::test]
    async fn completed_retention_survives_operator_restart_and_later_erase() {
        type Exchange = Arc<Mutex<(Value, Vec<Value>)>>;
        async fn serve(
            State(exchange): State<Exchange>,
            Json(request): Json<Value>,
        ) -> Json<Value> {
            let mut exchange = exchange.lock().unwrap();
            exchange.1.push(request["currentState"].clone());
            Json(exchange.0.clone())
        }
        let local = DeploymentState {
            platform: Platform::Test,
            status: DeploymentStatus::RetentionRequired,
            current_release: None,
            target_release: None,
            stack_state: None,
            environment_info: None,
            runtime_metadata: Some(alien_core::RuntimeMetadata::default()),
            error: None,
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        let mut completed = local.clone();
        completed.status = DeploymentStatus::Retained;
        completed
            .runtime_metadata
            .as_mut()
            .unwrap()
            .vault_credentials_revoked = true;
        let exchange: Exchange =
            Arc::new(Mutex::new((json!({"currentState": completed}), Vec::new())));
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v1/sync", post(serve))
            .with_state(exchange.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let dir = tempfile::tempdir().unwrap();
        let sync = SyncConfig {
            url: format!("http://{address}").parse().unwrap(),
            token: "ax_dep_test".into(),
        };
        let config = OperatorConfig::builder()
            .platform(Platform::Test)
            .sync(sync.clone())
            .data_dir(dir.path().to_str().unwrap())
            .encryption_key(TEST_ENCRYPTION_KEY)
            .build();
        let db = Arc::new(
            OperatorDb::new(&config.data_dir, TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        db.set_deployment_id("dep_retained").await.unwrap();
        db.set_deployment_state(&local).await.unwrap();
        let state = OperatorState {
            config,
            db,
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let client = create_authenticated_client(&sync.token).unwrap();
        sync_with_manager(&state, &client, sync.url.as_str(), false, None)
            .await
            .unwrap();
        let reopened = OperatorDb::new(&state.config.data_dir, TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(reopened.get_deployment_state().await.unwrap().unwrap()).unwrap(),
            serde_json::to_value(&completed).unwrap()
        );
        let restarted = OperatorState {
            db: Arc::new(reopened),
            ..state
        };
        sync_with_manager(&restarted, &client, sync.url.as_str(), false, None)
            .await
            .unwrap();
        {
            let exchange = exchange.lock().unwrap();
            assert_eq!(exchange.1.len(), 2);
            assert_eq!(exchange.1[0]["status"], "retention-required");
            assert_eq!(exchange.1[1], serde_json::to_value(&completed).unwrap());
        }
        let mut erase = completed;
        erase.status = DeploymentStatus::DeletePending;
        erase.runtime_metadata.as_mut().unwrap().deletion_policy =
            alien_core::DeletionPolicy::Erase;
        exchange.lock().unwrap().0 = json!({"currentState": erase});
        sync_with_manager(&restarted, &client, sync.url.as_str(), false, None)
            .await
            .unwrap();
        let current = restarted.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(current.status, DeploymentStatus::DeletePending);
        let metadata = current.runtime_metadata.unwrap();
        assert_eq!(metadata.deletion_policy, alien_core::DeletionPolicy::Erase);
        assert!(metadata.vault_credentials_revoked);
        server.abort();
    }

    #[tokio::test]
    async fn protocol_upgrade_waits_for_persisted_manager_acknowledgement_across_restart() {
        type Response = Arc<Mutex<Value>>;
        async fn serve(
            State(response): State<Response>,
            Json(request): Json<Value>,
        ) -> Json<Value> {
            assert_eq!(
                request["currentState"]["protocolVersion"],
                alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION
            );
            assert_eq!(
                request["maxSupportedDeploymentProtocolVersion"],
                alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION
            );
            Json(response.lock().unwrap().clone())
        }
        let response: Response = Arc::new(Mutex::new(json!({})));
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v1/sync", post(serve))
            .with_state(response.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let dir = tempfile::tempdir().unwrap();
        let sync = SyncConfig {
            url: format!("http://{address}").parse().unwrap(),
            token: "ax_dep_test".into(),
        };
        let config = OperatorConfig::builder()
            .platform(Platform::Test)
            .sync(sync.clone())
            .data_dir(dir.path().to_str().unwrap())
            .encryption_key(TEST_ENCRYPTION_KEY)
            .build();
        let db = Arc::new(
            OperatorDb::new(&config.data_dir, TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        db.set_deployment_id("dep_protocol").await.unwrap();
        let mut checkpoint = DeploymentState {
            platform: Platform::Test,
            status: DeploymentStatus::Provisioning,
            current_release: None,
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: None,
            retry_requested: false,
            protocol_version: 1,
        };
        db.set_deployment_state(&checkpoint).await.unwrap();
        let state = OperatorState {
            config,
            db: db.clone(),
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let client = create_authenticated_client(&sync.token).unwrap();
        // A successful HTTP response with no acknowledgement cannot enable writers.
        sync_with_manager(&state, &client, sync.url.as_str(), false, None)
            .await
            .unwrap();
        assert_eq!(
            db.get_deployment_state()
                .await
                .unwrap()
                .unwrap()
                .protocol_version,
            1
        );
        checkpoint.protocol_version = alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION;
        *response.lock().unwrap() = json!({"currentState": checkpoint});
        sync_with_manager(&state, &client, sync.url.as_str(), false, None)
            .await
            .unwrap();
        let reopened = OperatorDb::new(&state.config.data_dir, TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        assert_eq!(
            reopened
                .get_deployment_state()
                .await
                .unwrap()
                .unwrap()
                .protocol_version,
            alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION
        );
        // A delayed reply from an old manager cannot lower the durable version.
        checkpoint.protocol_version = 1;
        *response.lock().unwrap() = json!({"currentState": checkpoint});
        sync_with_manager(&state, &client, sync.url.as_str(), false, None)
            .await
            .unwrap();
        assert_eq!(
            db.get_deployment_state()
                .await
                .unwrap()
                .unwrap()
                .protocol_version,
            alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION
        );
        server.abort();
    }

    /// The `logs` capability describes the Kubernetes log collector. Operators
    /// on other platforms have none, and their workloads send logs without the
    /// Operator, so they must not report it: clients read `unavailable` as "this
    /// deployment sends no logs".
    #[tokio::test]
    async fn reports_logs_only_for_the_kubernetes_log_collector() {
        let data_dir = tempfile::tempdir().unwrap();
        let directory = data_dir.path().to_str().unwrap();
        let db = Arc::new(
            OperatorDb::new(directory, TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        let reported_logs =
            |platform: Platform, collector_token: Option<&str>, pod_log_collection: bool| {
                let state = OperatorState {
                    config: OperatorConfig::builder()
                        .platform(platform)
                        .namespace("customer".to_string())
                        .maybe_collector_token(collector_token.map(str::to_string))
                        .data_dir(directory)
                        .encryption_key(TEST_ENCRYPTION_KEY)
                        .build(),
                    db: db.clone(),
                    service_provider: None,
                    operations_sync_handler: None,
                    pod_log_collection,
                    cancel: CancellationToken::new(),
                };
                report_operator_capabilities(&state, false)
                    .into_iter()
                    .find(|capability| capability.key == "logs")
                    .map(|capability| (capability.state, capability.detail))
            };

        // Collector off: no node collector token and no Pod log stream.
        assert_eq!(
            reported_logs(Platform::Kubernetes, None, false),
            Some((
                OperatorCapabilityState::Unavailable,
                Some("No log collector configured".to_string())
            ))
        );
        // nodeAgent mode: the chart mounts the collector token.
        assert_eq!(
            reported_logs(Platform::Kubernetes, Some("collector-secret"), false),
            Some((
                OperatorCapabilityState::Granted,
                Some("Pod logs sent by the node log collector".to_string())
            ))
        );
        // podApi mode: the chart sets the Pod log label and mounts no token.
        assert_eq!(
            reported_logs(Platform::Kubernetes, None, true),
            Some((
                OperatorCapabilityState::Granted,
                Some("Pod logs read through the Kubernetes API".to_string())
            ))
        );

        // Cloud and local Operators have no log collector to report on.
        for platform in [
            Platform::Aws,
            Platform::Gcp,
            Platform::Azure,
            Platform::Local,
        ] {
            assert_eq!(reported_logs(platform, None, false), None, "{platform}");
        }
    }

    #[test]
    fn recognizes_empty_pending_state_as_uninitialized() {
        let state = DeploymentState {
            platform: Platform::Kubernetes,
            status: DeploymentStatus::Pending,
            current_release: None,
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: None,
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };

        assert!(is_uninitialized_deployment_state(&state));
    }

    #[test]
    fn recognizes_non_pending_state_as_initialized() {
        let state = DeploymentState {
            platform: Platform::Kubernetes,
            status: DeploymentStatus::Provisioning,
            current_release: None,
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: None,
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };

        assert!(!is_uninitialized_deployment_state(&state));
    }

    #[test]
    fn applies_manager_retry_request_to_failed_local_state() {
        let mut local_state = DeploymentState {
            platform: Platform::Local,
            status: DeploymentStatus::ProvisioningFailed,
            current_release: None,
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: None,
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        let manager_state = DeploymentState {
            retry_requested: true,
            ..local_state.clone()
        };

        assert!(apply_manager_control_state(
            &mut local_state,
            &manager_state
        ));
        assert!(local_state.retry_requested);
    }

    #[test]
    fn takes_the_managers_setup_authorization_until_the_update_ran() {
        let authorization = alien_core::SetupUpdateAuthorization {
            nonce: "n".into(),
            baseline_frozen_digest: "a".into(),
            target_frozen_digest: "b".into(),
            release_id: "rel_2".into(),
            setup_target: "helm".into(),
            setup_fingerprint: "fp".into(),
            setup_fingerprint_version: 1,
        };
        let release = |id: &str| alien_core::ReleaseInfo {
            release_id: Some(id.to_string()),
            version: None,
            description: None,
            stack: alien_core::Stack::new("s".to_string()).build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        let local = |current: &str| DeploymentState {
            platform: Platform::Local,
            status: DeploymentStatus::UpdateFailed,
            current_release: Some(release(current)),
            target_release: Some(release("rel_2")),
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: Some(alien_core::RuntimeMetadata::default()),
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        let manager_state = DeploymentState {
            runtime_metadata: Some(alien_core::RuntimeMetadata {
                setup_update_authorization: Some(authorization.clone()),
                ..Default::default()
            }),
            ..local("rel_1")
        };

        let mut waiting = local("rel_1");
        assert!(apply_manager_control_state(&mut waiting, &manager_state));
        assert_eq!(
            waiting.runtime_metadata.unwrap().setup_update_authorization,
            Some(authorization)
        );
        // Already taken: nothing to write again.
        let mut again = manager_state.clone();
        assert!(!apply_manager_control_state(&mut again, &manager_state));

        // The authorized release already runs: the grant is spent.
        let mut done = local("rel_2");
        assert!(!apply_manager_control_state(&mut done, &manager_state));
        assert!(done
            .runtime_metadata
            .unwrap()
            .setup_update_authorization
            .is_none());
    }

    #[test]
    fn copies_manager_erase_policy_into_existing_runtime_metadata() {
        let local_metadata = alien_core::RuntimeMetadata {
            last_synced_env_vars_hash: Some("local-checkpoint".to_string()),
            ..Default::default()
        };
        let mut local_state = DeploymentState {
            platform: Platform::Local,
            status: DeploymentStatus::Running,
            current_release: None,
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: Some(local_metadata),
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        let manager_state = DeploymentState {
            status: DeploymentStatus::DeletePending,
            runtime_metadata: Some(alien_core::RuntimeMetadata {
                deletion_policy: alien_core::DeletionPolicy::Erase,
                ..Default::default()
            }),
            ..local_state.clone()
        };

        assert!(apply_manager_control_state(
            &mut local_state,
            &manager_state
        ));
        assert_eq!(local_state.status, DeploymentStatus::DeletePending);
        let metadata = local_state.runtime_metadata.unwrap();
        assert_eq!(metadata.deletion_policy, alien_core::DeletionPolicy::Erase);
        assert_eq!(
            metadata.last_synced_env_vars_hash.as_deref(),
            Some("local-checkpoint")
        );
    }

    #[test]
    fn a_protected_install_deletes_on_the_managers_say_but_keeps_its_retain_policy() {
        let mut local_state = DeploymentState {
            platform: Platform::Kubernetes,
            status: DeploymentStatus::Running,
            current_release: None,
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: Some(alien_core::RuntimeMetadata::default()),
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        let manager_state = DeploymentState {
            status: DeploymentStatus::DeletePending,
            runtime_metadata: Some(alien_core::RuntimeMetadata {
                deletion_policy: alien_core::DeletionPolicy::Erase,
                ..Default::default()
            }),
            ..local_state.clone()
        };

        assert!(apply_manager_control_signals(
            &mut local_state,
            &manager_state
        ));
        assert_eq!(local_state.status, DeploymentStatus::DeletePending);
        assert_eq!(
            local_state.runtime_metadata.unwrap().deletion_policy,
            alien_core::DeletionPolicy::Retain
        );
    }

    mod setup_import_adoption {
        use super::*;
        use alien_core::{ResourceLifecycle, ResourceStatus, ServiceAccount};

        fn authorization(release: &str) -> alien_core::SetupUpdateAuthorization {
            alien_core::SetupUpdateAuthorization {
                nonce: "n".into(),
                baseline_frozen_digest: "a".into(),
                target_frozen_digest: "b".into(),
                release_id: release.into(),
                setup_target: "terraform".into(),
                setup_fingerprint: "fp".into(),
                setup_fingerprint_version: 1,
            }
        }

        fn release(id: &str) -> alien_core::ReleaseInfo {
            alien_core::ReleaseInfo {
                release_id: Some(id.to_string()),
                version: None,
                description: None,
                stack: alien_core::Stack::new("s".to_string()).build(),
                signed: None,
                signer_lists: Vec::new(),
            }
        }

        fn entry(
            status: ResourceStatus,
            lifecycle: Option<ResourceLifecycle>,
            controller_state: serde_json::Value,
        ) -> alien_core::StackResourceState {
            let mut entry = alien_core::StackResourceState::builder()
                .resource_type("service-account".to_string())
                .status(status)
                .config(alien_core::Resource::new(
                    ServiceAccount::new("worker-sa".to_string()).build(),
                ))
                .internal_state(controller_state)
                .build();
            entry.lifecycle = lifecycle;
            entry
        }

        fn creating_role() -> serde_json::Value {
            json!({"type": "AwsServiceAccountController", "state": "creatingRole", "roleArn": null})
        }

        fn ready() -> serde_json::Value {
            json!({
                "type": "AwsServiceAccountController",
                "state": "ready",
                "roleArn": "arn:aws:iam::123456789012:role/worker-sa",
                "roleName": "worker-sa",
                "runtimeCreated": false
            })
        }

        fn deployment(
            resources: Vec<(&str, alien_core::StackResourceState)>,
            authorization: Option<alien_core::SetupUpdateAuthorization>,
        ) -> DeploymentState {
            let mut stack = alien_core::StackState::new(Platform::Aws);
            for (id, resource) in resources {
                stack.resources.insert(id.to_string(), resource);
            }
            DeploymentState {
                platform: Platform::Aws,
                status: DeploymentStatus::UpdatePending,
                current_release: Some(release("rel_1")),
                target_release: Some(release("rel_2")),
                stack_state: Some(stack),
                error: None,
                environment_info: None,
                runtime_metadata: Some(alien_core::RuntimeMetadata {
                    setup_update_authorization: authorization,
                    ..Default::default()
                }),
                retry_requested: false,
                protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            }
        }

        fn setup_entry() -> alien_core::StackResourceState {
            entry(
                ResourceStatus::Running,
                Some(ResourceLifecycle::Frozen),
                ready(),
            )
        }

        fn local_with(
            local: Option<alien_core::StackResourceState>,
        ) -> (DeploymentState, DeploymentState) {
            let local_resources: Vec<_> = local.into_iter().map(|e| ("worker-sa", e)).collect();
            let local_state = deployment(local_resources, None);
            let manager_state = deployment(
                vec![("worker-sa", setup_entry())],
                Some(authorization("rel_2")),
            );
            (local_state, manager_state)
        }

        fn worker_sa(state: &DeploymentState) -> &alien_core::StackResourceState {
            &state.stack_state.as_ref().unwrap().resources["worker-sa"]
        }

        #[test]
        fn a_provisioning_local_entry_is_replaced_by_the_setups_finished_one() {
            let (mut local, manager) = local_with(Some(entry(
                ResourceStatus::Provisioning,
                Some(ResourceLifecycle::Frozen),
                creating_role(),
            )));
            assert!(apply_manager_control_state(&mut local, &manager));
            let adopted = worker_sa(&local);
            assert_eq!(adopted.status, ResourceStatus::Running);
            assert_eq!(adopted.internal_state, Some(ready()));
        }

        #[test]
        fn the_authorization_and_the_entries_arriving_in_one_response_adopt_in_that_response() {
            // The Operator holds no authorization yet: the manager's response carries the
            // authorization and the setup entries together. The authorization is applied first
            // inside `apply_manager_control_state`, so the same call adopts.
            let (mut local, manager) = local_with(Some(entry(
                ResourceStatus::Provisioning,
                Some(ResourceLifecycle::Frozen),
                creating_role(),
            )));
            assert!(local
                .runtime_metadata
                .as_ref()
                .unwrap()
                .setup_update_authorization
                .is_none());
            assert!(apply_manager_control_state(&mut local, &manager));
            assert!(local
                .runtime_metadata
                .as_ref()
                .unwrap()
                .setup_update_authorization
                .is_some());
            assert_eq!(worker_sa(&local).internal_state, Some(ready()));
        }

        #[test]
        fn a_failed_local_entry_is_replaced() {
            let (mut local, manager) = local_with(Some(entry(
                ResourceStatus::ProvisionFailed,
                Some(ResourceLifecycle::Frozen),
                creating_role(),
            )));
            assert!(apply_manager_control_state(&mut local, &manager));
            assert_eq!(worker_sa(&local).internal_state, Some(ready()));
        }

        /// A setup update that adds a frozen service account has no local entry.
        #[test]
        fn an_absent_local_entry_is_adopted() {
            let (mut local, manager) = local_with(None);
            assert!(apply_manager_control_state(&mut local, &manager));
            assert_eq!(worker_sa(&local).internal_state, Some(ready()));
        }

        #[test]
        fn a_running_local_entry_is_kept() {
            let newer = json!({"type": "AwsServiceAccountController", "state": "ready", "roleArn": "arn:newer"});
            let (mut local, manager) = local_with(Some(entry(
                ResourceStatus::Running,
                Some(ResourceLifecycle::Frozen),
                newer.clone(),
            )));
            apply_manager_control_state(&mut local, &manager); // takes the authorization
            assert_eq!(worker_sa(&local).internal_state, Some(newer));
            assert!(!apply_manager_control_state(&mut local, &manager));
        }

        #[test]
        fn a_newer_release_reusing_the_authorization_adopts_too() {
            // The authorization names rel_3, the Operator targets rel_2 (a different release
            // than the one that recorded it): the setup is the same, so the entries are taken.
            let (mut local, mut manager) = local_with(Some(entry(
                ResourceStatus::Provisioning,
                Some(ResourceLifecycle::Frozen),
                creating_role(),
            )));
            manager
                .runtime_metadata
                .as_mut()
                .unwrap()
                .setup_update_authorization = Some(authorization("rel_3"));
            assert!(apply_manager_control_state(&mut local, &manager));
            assert_eq!(worker_sa(&local).internal_state, Some(ready()));
        }

        #[test]
        fn nothing_is_adopted_without_an_authorization_from_the_manager() {
            // The manager holds no authorization at all.
            let (mut local, mut manager) = local_with(None);
            manager
                .runtime_metadata
                .as_mut()
                .unwrap()
                .setup_update_authorization = None;
            assert!(!apply_manager_control_state(&mut local, &manager));
            assert!(!local
                .stack_state
                .as_ref()
                .unwrap()
                .resources
                .contains_key("worker-sa"));
        }

        #[test]
        fn entries_of_a_run_in_progress_stay() {
            for status in [
                ResourceStatus::Updating,
                ResourceStatus::UpdateFailed,
                ResourceStatus::Deleting,
                ResourceStatus::DeleteFailed,
                ResourceStatus::TeardownRequired,
                ResourceStatus::Deleted,
            ] {
                let (mut local, manager) = local_with(Some(entry(
                    status,
                    Some(ResourceLifecycle::Frozen),
                    creating_role(),
                )));
                apply_manager_control_state(&mut local, &manager);
                assert_eq!(worker_sa(&local).status, status);
                assert_eq!(worker_sa(&local).internal_state, Some(creating_role()));
            }
        }

        #[test]
        fn a_runtime_managed_frozen_type_is_never_taken() {
            // compute-cluster is Frozen but the runtime reconciles it (updates, cleanup).
            for status in [ResourceStatus::Updating, ResourceStatus::Provisioning] {
                let mut own = entry(status, Some(ResourceLifecycle::Frozen), creating_role());
                own.resource_type = "compute-cluster".to_string();
                let (mut local, mut manager) = local_with(Some(own));
                manager
                    .stack_state
                    .as_mut()
                    .unwrap()
                    .resources
                    .get_mut("worker-sa")
                    .unwrap()
                    .resource_type = "compute-cluster".to_string();
                apply_manager_control_state(&mut local, &manager);
                assert_eq!(worker_sa(&local).status, status);
            }
        }

        #[test]
        fn a_second_sync_changes_nothing() {
            let (mut local, manager) = local_with(Some(entry(
                ResourceStatus::Provisioning,
                Some(ResourceLifecycle::Frozen),
                creating_role(),
            )));
            assert!(apply_manager_control_state(&mut local, &manager));
            let after_first = serde_json::to_value(&local).unwrap();
            assert!(!apply_manager_control_state(&mut local, &manager));
            assert_eq!(serde_json::to_value(&local).unwrap(), after_first);
        }

        #[test]
        fn only_finished_frozen_setup_entries_are_taken_and_live_is_untouched() {
            let (mut local, mut manager) = local_with(Some(entry(
                ResourceStatus::Provisioning,
                Some(ResourceLifecycle::Live),
                creating_role(),
            )));
            // A Live local entry is not replaced, even by a finished frozen one.
            assert!(apply_manager_control_state(&mut local, &manager)); // authorization only
            assert_eq!(worker_sa(&local).internal_state, Some(creating_role()));

            // A setup entry that is itself unfinished or Live is not taken.
            for imported in [
                entry(
                    ResourceStatus::Provisioning,
                    Some(ResourceLifecycle::Frozen),
                    creating_role(),
                ),
                entry(
                    ResourceStatus::Running,
                    Some(ResourceLifecycle::Live),
                    ready(),
                ),
            ] {
                let (mut local, _) = local_with(None);
                manager
                    .stack_state
                    .as_mut()
                    .unwrap()
                    .resources
                    .insert("worker-sa".into(), imported);
                apply_manager_control_state(&mut local, &manager);
                assert!(!local
                    .stack_state
                    .as_ref()
                    .unwrap()
                    .resources
                    .contains_key("worker-sa"));
            }
        }
    }

    #[test]
    fn a_protected_install_takes_no_setup_update_authorization_from_the_manager() {
        let local_state = DeploymentState {
            platform: Platform::Kubernetes,
            status: DeploymentStatus::UpdateFailed,
            current_release: None,
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: Some(alien_core::RuntimeMetadata::default()),
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        let manager_state = DeploymentState {
            runtime_metadata: Some(alien_core::RuntimeMetadata {
                setup_update_authorization: Some(alien_core::SetupUpdateAuthorization {
                    nonce: "n".into(),
                    baseline_frozen_digest: "a".into(),
                    target_frozen_digest: "b".into(),
                    release_id: "rel_2".into(),
                    setup_target: "helm".into(),
                    setup_fingerprint: "fp".into(),
                    setup_fingerprint_version: 1,
                }),
                ..Default::default()
            }),
            ..local_state.clone()
        };

        let mut protected = local_state.clone();
        assert!(!apply_manager_control_signals(
            &mut protected,
            &manager_state
        ));
        assert!(protected
            .runtime_metadata
            .unwrap()
            .setup_update_authorization
            .is_none());

        // An unprotected Operator takes it, so the assertion above is the
        // protected path's own refusal.
        let mut unprotected = local_state;
        assert!(apply_manager_control_state(
            &mut unprotected,
            &manager_state
        ));
    }

    #[test]
    fn ignores_manager_retry_request_for_active_local_state() {
        let mut local_state = DeploymentState {
            platform: Platform::Local,
            status: DeploymentStatus::Provisioning,
            current_release: None,
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: None,
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        let manager_state = DeploymentState {
            status: DeploymentStatus::ProvisioningFailed,
            retry_requested: true,
            ..local_state.clone()
        };

        assert!(!apply_manager_control_state(
            &mut local_state,
            &manager_state
        ));
        assert!(!local_state.retry_requested);
    }

    #[test]
    fn applies_manager_delete_request_to_running_local_state() {
        let mut local_state = DeploymentState {
            platform: Platform::Local,
            status: DeploymentStatus::Running,
            current_release: None,
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: None,
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        let manager_state = DeploymentState {
            status: DeploymentStatus::DeletePending,
            target_release: None,
            ..local_state.clone()
        };

        assert!(apply_manager_control_state(
            &mut local_state,
            &manager_state
        ));
        assert_eq!(local_state.status, DeploymentStatus::DeletePending);
    }

    #[test]
    fn does_not_rewind_local_delete_progress_from_manager_state() {
        let mut local_state = DeploymentState {
            platform: Platform::Local,
            status: DeploymentStatus::Deleting,
            current_release: None,
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: None,
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        let manager_state = DeploymentState {
            status: DeploymentStatus::DeletePending,
            ..local_state.clone()
        };

        assert!(!apply_manager_control_state(
            &mut local_state,
            &manager_state
        ));
        assert_eq!(local_state.status, DeploymentStatus::Deleting);
    }

    /// A refused target is reported as a failed update so the manager stops
    /// offering it, and nothing else about the deployment changes.
    #[tokio::test]
    async fn a_refused_target_is_reported_as_a_failed_update() {
        let data_dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        let installed = ReleaseInfo {
            release_id: Some("rel_installed".into()),
            version: None,
            description: None,
            stack: Stack::new("shop".into()).build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        let running = DeploymentState {
            platform: Platform::Kubernetes,
            status: DeploymentStatus::Running,
            current_release: Some(installed.clone()),
            target_release: Some(installed.clone()),
            stack_state: Some(alien_core::StackState::with_resource_prefix(
                Platform::Kubernetes,
                "shop".into(),
            )),
            environment_info: None,
            runtime_metadata: None,
            error: None,
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        db.set_deployment_state(&running).await.unwrap();
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Kubernetes)
                .data_dir(data_dir.path().to_str().unwrap())
                .encryption_key(TEST_ENCRYPTION_KEY)
                .release_signing(crate::protected::test_signing("shop"))
                .build(),
            db,
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let unsigned = alien_core::sync::TargetDeployment {
            signed_config: None,
            release_info: ReleaseInfo {
                release_id: Some("rel_unsigned".into()),
                ..installed.clone()
            },
            config: alien_core::DeploymentConfig::builder()
                .stack_settings(Default::default())
                .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                    variables: vec![],
                    hash: String::new(),
                    created_at: String::new(),
                })
                .allow_frozen_changes(false)
                .external_bindings(Default::default())
                .build(),
        };

        assert!(super::protect_target(&state, &unsigned)
            .await
            .unwrap()
            .is_none());
        let reported = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(reported.status, DeploymentStatus::UpdateFailed);
        assert_eq!(reported.error.unwrap().code, "RELEASE_REFUSED");
        assert_eq!(reported.current_release, Some(installed.clone()));
        assert_eq!(reported.target_release, Some(installed));
    }

    /// A newer signed config reaches the installed release with no new
    /// release; the same config again changes nothing.
    #[tokio::test]
    async fn a_refused_target_does_not_block_a_newer_signed_config() {
        use crate::protected::tests as fixtures;
        let data_dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Kubernetes)
                .data_dir(data_dir.path().to_str().unwrap())
                .encryption_key(TEST_ENCRYPTION_KEY)
                .release_signing(crate::protected::test_signing("shop"))
                .build(),
            db: db.clone(),
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let release = fixtures::signed_release(5, &fixtures::stack(&fixtures::pinned()));
        let installed = super::protect_target(&state, &fixtures::target(release.clone(), vec![]))
            .await
            .unwrap()
            .expect("the signed release is accepted");
        super::accept_target(&state, &installed, false)
            .await
            .unwrap();
        let mut deployed = db.get_deployment_state().await.unwrap().unwrap();
        deployed.status = DeploymentStatus::Running;
        deployed.current_release = deployed.target_release.clone();
        db.set_deployment_state(&deployed).await.unwrap();

        // The manager sends an unsigned target: refused, the release keeps running.
        let mut unsigned = release;
        unsigned.signed = None;
        assert!(
            super::protect_target(&state, &fixtures::target(unsigned, vec![]))
                .await
                .unwrap()
                .is_none()
        );
        let refused = db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(refused.status, DeploymentStatus::UpdateFailed);
        // A finished update clears the stored configuration; the last
        // target the manager sent is what remains.
        db.clear_deployment_config().await.unwrap();
        db.set_sync_execution("pull-operator-test", None, Some(&installed))
            .await
            .unwrap();

        let config = fixtures::signed_config(
            3,
            &fixtures::this_install(),
            serde_json::json!({"inputs": {"logLevel": "warn"}}),
        );
        assert!(super::reapply_with_signed_config(&state, Some(config))
            .await
            .unwrap());
        let applied = db.get_deployment_config().await.unwrap().unwrap();
        assert!(applied
            .environment_variables
            .variables
            .iter()
            .any(|variable| variable.name == "LOG_LEVEL" && variable.value == "warn"));
    }

    #[tokio::test]
    async fn a_newer_signed_config_may_drop_a_configurable_variable() {
        use crate::protected::tests as fixtures;
        let data_dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Kubernetes)
                .data_dir(data_dir.path().to_str().unwrap())
                .encryption_key(TEST_ENCRYPTION_KEY)
                .release_signing(crate::protected::test_signing("shop"))
                .build(),
            db: db.clone(),
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let release = fixtures::release_with(
            5,
            &fixtures::stack(&fixtures::pinned()),
            alien_core::release_statement::ReleaseOptions {
                channel: "production".to_string(),
                configurable_env: vec!["FEATURE_FLAGS".to_string()],
                ..Default::default()
            },
            "ci",
        );
        let installed = super::protect_target(&state, &fixtures::target(release, vec![]))
            .await
            .unwrap()
            .expect("the signed release is accepted");
        super::accept_target(&state, &installed, false)
            .await
            .unwrap();
        let finish = || async {
            let mut deployed = db.get_deployment_state().await.unwrap().unwrap();
            deployed.status = DeploymentStatus::Running;
            deployed.current_release = deployed.target_release.clone();
            db.set_deployment_state(&deployed).await.unwrap();
        };
        let flags = || async {
            db.get_deployment_config()
                .await
                .unwrap()
                .unwrap()
                .environment_variables
                .variables
                .into_iter()
                .find(|variable| variable.name == "FEATURE_FLAGS")
                .map(|variable| variable.value)
        };
        finish().await;

        let set = fixtures::signed_config(
            3,
            &fixtures::this_install(),
            serde_json::json!({"env": {"FEATURE_FLAGS": "beta"}}),
        );
        assert!(super::reapply_with_signed_config(&state, Some(set))
            .await
            .unwrap());
        assert_eq!(flags().await.as_deref(), Some("beta"));
        finish().await;

        // The next config drops the variable. The applied configuration
        // still carries it, which must not refuse the new config.
        let dropped = fixtures::signed_config(4, &fixtures::this_install(), serde_json::json!({}));
        assert!(super::reapply_with_signed_config(&state, Some(dropped))
            .await
            .unwrap());
        assert_eq!(flags().await, None);
    }

    #[tokio::test]
    async fn a_newer_signed_config_applies_the_installed_release_again() {
        use crate::protected::tests as fixtures;
        let data_dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Kubernetes)
                .data_dir(data_dir.path().to_str().unwrap())
                .encryption_key(TEST_ENCRYPTION_KEY)
                .release_signing(crate::protected::test_signing("shop"))
                .build(),
            db: db.clone(),
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let release = fixtures::signed_release(5, &fixtures::stack(&fixtures::pinned()));
        let installed = super::protect_target(&state, &fixtures::target(release, vec![]))
            .await
            .unwrap()
            .expect("the signed release is accepted");
        super::accept_target(&state, &installed, false)
            .await
            .unwrap();
        let finish = || async {
            let mut deployed = db.get_deployment_state().await.unwrap().unwrap();
            deployed.status = DeploymentStatus::Running;
            deployed.current_release = deployed.target_release.clone();
            db.set_deployment_state(&deployed).await.unwrap();
        };
        finish().await;

        let config = fixtures::signed_config(
            3,
            &fixtures::this_install(),
            serde_json::json!({"inputs": {"logLevel": "warn"}}),
        );
        assert!(
            super::reapply_with_signed_config(&state, Some(config.clone()))
                .await
                .unwrap()
        );
        let applied = db.get_deployment_config().await.unwrap().unwrap();
        assert!(
            applied
                .environment_variables
                .variables
                .iter()
                .any(|variable| variable.name == "LOG_LEVEL" && variable.value == "warn"),
            "{:?}",
            applied.environment_variables.variables
        );
        finish().await;
        assert!(!super::reapply_with_signed_config(&state, Some(config))
            .await
            .unwrap());
    }

    fn container_receiver(id: &str, reads_capability_file: bool) -> alien_core::Container {
        let mut container = alien_core::Container::new(id.to_string())
            .code(alien_core::ContainerCode::Image {
                image: "container:latest".to_string(),
            })
            .cpu(alien_core::ResourceSpec {
                min: "0.5".to_string(),
                desired: "1".to_string(),
            })
            .memory(alien_core::ResourceSpec {
                min: "512Mi".to_string(),
                desired: "1Gi".to_string(),
            })
            .port(8080)
            .permissions("container-execution".to_string())
            .commands_enabled(true)
            .build();
        container.commands_capability_file = reads_capability_file;
        container
    }

    /// A config saved before the Operator enrolled has no commands key for a
    /// receiver built before capability files, and the manager sends the
    /// release again when the Operator asks. The Operator asks for it, settled
    /// or still applying that release, so the receiver gets its key on the
    /// next sync. A config that already has the manager's audience, or a
    /// release with no such receiver, needs nothing.
    #[tokio::test]
    async fn a_config_saved_before_enrollment_is_asked_for_again_when_a_receiver_needs_the_key() {
        let directory = tempfile::tempdir().unwrap();
        let db = Arc::new(
            OperatorDb::new(directory.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        db.set_deployment_id("dep_k8s").await.unwrap();
        db.write_daily_identity(&crate::daily_identity::DailyIdentityState {
            manager_url: "https://manager.example.com".into(),
            audience: "https://manager.example.com".into(),
            deployment_id: "dep_k8s".into(),
            current: "ax_day_v1_fixture".into(),
            pending: None,
            pending_started_at: None,
            expires_at: chrono::Utc::now() + chrono::Duration::hours(24),
            enrolled_code_hash: None,
            collects_host: false,
            pending_enrollment: None,
            previous: None,
            store_version: Default::default(),
        })
        .await
        .unwrap();
        let state = OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Kubernetes)
                .data_dir(directory.path().to_str().unwrap())
                .encryption_key(TEST_ENCRYPTION_KEY)
                .build(),
            db,
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        // A settled deployment, or one applying the same release as a target
        // (the previous pod accepted it before it was replaced).
        let deployment_state_with = |status: DeploymentStatus, receiver_marked: bool| {
            let release = ReleaseInfo {
                release_id: Some("rel_settled".to_string()),
                version: None,
                description: None,
                stack: Stack::new("app".to_string())
                    .add(
                        container_receiver("api", receiver_marked),
                        alien_core::ResourceLifecycle::Live,
                    )
                    .build(),
                signed: None,
                signer_lists: Vec::new(),
            };
            let applying = status == DeploymentStatus::UpdatePending;
            DeploymentState {
                platform: Platform::Kubernetes,
                status,
                current_release: Some(release.clone()),
                target_release: applying.then_some(release),
                stack_state: None,
                error: None,
                environment_info: None,
                runtime_metadata: None,
                retry_requested: false,
                protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            }
        };
        let deployment_state = |receiver_marked: bool| {
            deployment_state_with(DeploymentStatus::Running, receiver_marked)
        };
        let applying_state = |receiver_marked: bool| {
            deployment_state_with(DeploymentStatus::UpdatePending, receiver_marked)
        };
        let states: [&dyn Fn(bool) -> DeploymentState; 2] = [&deployment_state, &applying_state];
        let saved_config = |audience: Option<&str>| {
            let mut config = alien_core::DeploymentConfig::builder()
                .base_platform(Platform::Aws)
                .stack_settings(Default::default())
                .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                    variables: Vec::new(),
                    hash: String::new(),
                    created_at: String::new(),
                })
                .allow_frozen_changes(false)
                .external_bindings(Default::default())
                .build();
            config.runtime_identity_audience = audience.map(str::to_string);
            config
        };

        // A config with no audience, and a receiver that needs the key: the
        // release must be applied again, whether settled or in flight.
        state
            .db
            .set_deployment_config(&saved_config(None))
            .await
            .unwrap();
        for state_of in states {
            assert_eq!(
                super::installed_config(&state, &state_of(false))
                    .await
                    .unwrap(),
                InstalledConfig::WithoutCommandsKey
            );
            assert_eq!(
                super::installed_config(&state, &state_of(true))
                    .await
                    .unwrap(),
                InstalledConfig::Usable
            );
        }

        state
            .db
            .set_deployment_config(&saved_config(Some("https://manager.example.com")))
            .await
            .unwrap();
        for state_of in states {
            assert_eq!(
                super::installed_config(&state, &state_of(false))
                    .await
                    .unwrap(),
                InstalledConfig::Usable
            );
        }

        // No config at all: the release is refreshed in place, unless a
        // receiver needs the key, which only an update gives it.
        state.db.clear_deployment_config().await.unwrap();
        for state_of in states {
            assert_eq!(
                super::installed_config(&state, &state_of(true))
                    .await
                    .unwrap(),
                InstalledConfig::Missing
            );
            assert_eq!(
                super::installed_config(&state, &state_of(false))
                    .await
                    .unwrap(),
                InstalledConfig::WithoutCommandsKey
            );
        }
    }

    /// Domain metadata for the live-merge tests: one resource with a primary
    /// hostname, one endpoint and one alias.
    fn domain_fixture(status: alien_core::CertificateStatus) -> alien_core::DomainMetadata {
        let issued = status == alien_core::CertificateStatus::Issued;
        let managed = |fqdn: &str| alien_core::ManagedDomainInfo {
            fqdn: fqdn.to_string(),
            certificate_id: "cert_1".to_string(),
            certificate_status: status,
            dns_status: if issued {
                alien_core::DnsRecordStatus::Active
            } else {
                alien_core::DnsRecordStatus::Pending
            },
            dns_error: None,
            certificate_chain: issued.then(|| "CHAIN".to_string()),
            private_key: issued.then(|| "KEY".to_string()),
            issued_at: issued.then(|| "2026-01-01T00:00:00Z".to_string()),
        };
        let primary = managed("api.k8f2j3.example.test");
        alien_core::DomainMetadata {
            base_domain: "example.test".to_string(),
            public_subdomain: "k8f2j3".to_string(),
            hosted_zone_id: "zone".to_string(),
            resources: std::collections::HashMap::from([(
                "api".to_string(),
                alien_core::ResourceDomainInfo {
                    fqdn: primary.fqdn.clone(),
                    certificate_id: primary.certificate_id.clone(),
                    certificate_status: primary.certificate_status,
                    dns_status: primary.dns_status,
                    dns_error: None,
                    certificate_chain: primary.certificate_chain.clone(),
                    private_key: primary.private_key.clone(),
                    issued_at: primary.issued_at.clone(),
                    endpoints: std::collections::HashMap::from([(
                        "web".to_string(),
                        managed("web.k8f2j3.example.test"),
                    )]),
                    aliases: vec![managed("alias.k8f2j3.example.test")],
                },
            )]),
        }
    }

    #[test]
    fn live_merge_copies_the_live_fields_of_known_hostnames() {
        let mut stored = domain_fixture(alien_core::CertificateStatus::Pending);
        let live = domain_fixture(alien_core::CertificateStatus::Issued);
        assert!(merge_live_domain_status(&mut stored, &live));
        assert_eq!(stored, live);
        let resource = &stored.resources["api"];
        assert_eq!(resource.private_key.as_deref(), Some("KEY"));
        assert_eq!(
            resource.endpoints["web"].private_key.as_deref(),
            Some("KEY")
        );
        assert_eq!(resource.aliases[0].private_key.as_deref(), Some("KEY"));
        // Nothing left to change.
        assert!(!merge_live_domain_status(&mut stored, &live));
    }

    #[test]
    fn live_merge_never_changes_structure() {
        let pending = domain_fixture(alien_core::CertificateStatus::Pending);
        let issued = domain_fixture(alien_core::CertificateStatus::Issued);
        let changes: Vec<(&str, Box<dyn Fn(&mut alien_core::DomainMetadata)>)> = vec![
            (
                "primary fqdn",
                Box::new(|m| m.resources.get_mut("api").unwrap().fqdn = "evil.example.test".into()),
            ),
            (
                "base domain",
                Box::new(|m| m.base_domain = "evil.test".into()),
            ),
            (
                "subdomain",
                Box::new(|m| m.public_subdomain = "other".into()),
            ),
            (
                "hosted zone",
                Box::new(|m| m.hosted_zone_id = "other".into()),
            ),
            (
                "certificate id",
                Box::new(|m| m.resources.get_mut("api").unwrap().certificate_id = "cert_2".into()),
            ),
            (
                "added resource",
                Box::new(|m| {
                    let extra = m.resources["api"].clone();
                    m.resources.insert("extra".into(), extra);
                }),
            ),
            (
                "removed resource",
                Box::new(|m| {
                    m.resources.clear();
                }),
            ),
            (
                "endpoint fqdn",
                Box::new(|m| {
                    m.resources
                        .get_mut("api")
                        .unwrap()
                        .endpoints
                        .get_mut("web")
                        .unwrap()
                        .fqdn = "evil.example.test".into()
                }),
            ),
            (
                "renamed endpoint",
                Box::new(|m| {
                    let r = m.resources.get_mut("api").unwrap();
                    let endpoint = r.endpoints.remove("web").unwrap();
                    r.endpoints.insert("other".into(), endpoint);
                }),
            ),
            (
                "added endpoint",
                Box::new(|m| {
                    let r = m.resources.get_mut("api").unwrap();
                    let endpoint = r.endpoints["web"].clone();
                    r.endpoints.insert("extra".into(), endpoint);
                }),
            ),
            (
                "alias fqdn",
                Box::new(|m| {
                    m.resources.get_mut("api").unwrap().aliases[0].fqdn = "evil.example.test".into()
                }),
            ),
            (
                "added alias",
                Box::new(|m| {
                    let r = m.resources.get_mut("api").unwrap();
                    let mut alias = r.aliases[0].clone();
                    alias.fqdn = "new.example.test".into();
                    r.aliases.push(alias);
                }),
            ),
            (
                "removed alias",
                Box::new(|m| m.resources.get_mut("api").unwrap().aliases.clear()),
            ),
        ];
        for (name, change) in &changes {
            // The live side differs structurally and also carries live fields.
            let mut live = issued.clone();
            change(&mut live);
            let mut stored = pending.clone();
            merge_live_domain_status(&mut stored, &live);
            let mut stripped_stored = json!({ "domainMetadata": stored });
            let mut stripped_pending = json!({ "domainMetadata": pending });
            strip_live_domain_status(&mut stripped_stored);
            strip_live_domain_status(&mut stripped_pending);
            assert_eq!(
                stripped_stored, stripped_pending,
                "{name}: structure changed"
            );
        }
        // Live fields of a hostname the store does not have are not merged.
        let mut live = issued.clone();
        live.resources.get_mut("api").unwrap().aliases[0].fqdn = "new.example.test".into();
        live.resources
            .get_mut("api")
            .unwrap()
            .endpoints
            .get_mut("web")
            .unwrap()
            .fqdn = "new-web.example.test".into();
        let mut stored = pending.clone();
        merge_live_domain_status(&mut stored, &live);
        let resource = &stored.resources["api"];
        assert_eq!(resource.aliases[0].private_key, None);
        assert_eq!(resource.endpoints["web"].private_key, None);
        // A primary fqdn that moved takes none of the live fields either.
        let mut live = issued.clone();
        live.resources.get_mut("api").unwrap().fqdn = "evil.example.test".into();
        let mut stored = pending.clone();
        merge_live_domain_status(&mut stored, &live);
        assert_eq!(stored.resources["api"].private_key, None);
        assert_eq!(
            stored.resources["api"].certificate_status,
            alien_core::CertificateStatus::Pending
        );
    }

    fn approval_inputs(
        metadata: alien_core::DomainMetadata,
    ) -> (ReleaseInfo, alien_core::DeploymentConfig) {
        let release = ReleaseInfo {
            release_id: Some("rel_1".to_string()),
            version: Some("1.0.0".to_string()),
            description: None,
            stack: Stack::new("approval".to_string()).build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        let config = alien_core::DeploymentConfig::builder()
            .stack_settings(Default::default())
            .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                variables: Vec::new(),
                hash: String::new(),
                created_at: String::new(),
            })
            .allow_frozen_changes(false)
            .external_bindings(Default::default())
            .domain_metadata(metadata)
            .build();
        (release, config)
    }

    #[test]
    fn same_target_ignores_only_live_domain_fields() {
        let (release, stored) =
            approval_inputs(domain_fixture(alien_core::CertificateStatus::Pending));
        let same = |metadata: alien_core::DomainMetadata| {
            let (_, incoming) = approval_inputs(metadata);
            same_target(Some(&release), &stored, &release, &incoming)
        };
        assert!(same(domain_fixture(alien_core::CertificateStatus::Pending)));
        assert!(
            same(domain_fixture(alien_core::CertificateStatus::Issued)),
            "only live fields differ"
        );

        let issued = domain_fixture(alien_core::CertificateStatus::Issued);
        let mut changed = issued.clone();
        changed.resources.get_mut("api").unwrap().fqdn = "evil.example.test".into();
        assert!(!same(changed));
        let mut changed = issued.clone();
        changed.resources.get_mut("api").unwrap().aliases[0].fqdn = "evil.example.test".into();
        assert!(!same(changed));
        let mut changed = issued.clone();
        changed.resources.get_mut("api").unwrap().aliases.clear();
        assert!(!same(changed));
        let mut changed = issued.clone();
        changed.resources.get_mut("api").unwrap().endpoints.clear();
        assert!(!same(changed));
        let mut changed = issued.clone();
        changed
            .resources
            .get_mut("api")
            .unwrap()
            .endpoints
            .get_mut("web")
            .unwrap()
            .fqdn = "evil.example.test".into();
        assert!(!same(changed));
        let mut changed = issued.clone();
        let extra = changed.resources["api"].clone();
        changed.resources.insert("extra".into(), extra);
        assert!(!same(changed));
        let mut changed = issued.clone();
        changed.base_domain = "evil.test".into();
        assert!(!same(changed));
    }

    /// A protected Operator takes no domain metadata from a manager.
    #[tokio::test]
    async fn a_protected_operator_ignores_domain_metadata_from_the_manager() {
        type Response = Arc<Mutex<Value>>;
        async fn serve(State(response): State<Response>) -> Json<Value> {
            Json(response.lock().unwrap().clone())
        }
        let vault_dir = tempfile::tempdir().unwrap();
        std::env::set_var("TEST_VAULT_DATA_DIR", vault_dir.path());
        let response: Response = Arc::new(Mutex::new(json!({})));
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/v1/sync", post(serve))
            .with_state(response.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let data_dir = tempfile::tempdir().unwrap();
        let directory = data_dir.path().to_str().unwrap();
        let db = OperatorDb::new(directory, TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        db.set_deployment_id("dep_protected_domain").await.unwrap();
        let mut config = OperatorConfig::builder()
            .platform(Platform::Test)
            .data_dir(directory)
            .encryption_key(TEST_ENCRYPTION_KEY)
            .build();
        config.release_signing = Some(crate::protected::test_signing("shop"));
        assert!(config.is_protected());
        let state = OperatorState {
            config,
            db: Arc::new(db),
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        };
        let (_, stored) = approval_inputs(domain_fixture(alien_core::CertificateStatus::Pending));
        state.db.set_deployment_config(&stored).await.unwrap();
        let before = serde_json::to_value(&stored).unwrap();

        let mut evil = domain_fixture(alien_core::CertificateStatus::Issued);
        evil.resources.get_mut("api").unwrap().fqdn = "evil.example.test".into();
        *response.lock().unwrap() = json!({ "domainMetadata": evil });
        let client = create_authenticated_client("ax_dep_test").unwrap();
        let _ = sync_with_manager(&state, &client, &format!("http://{address}"), false, None).await;

        let after = state.db.get_deployment_config().await.unwrap().unwrap();
        assert_eq!(serde_json::to_value(&after).unwrap(), before);
        server.abort();
        std::env::remove_var("TEST_VAULT_DATA_DIR");
    }
}

/// A release's extension bundles reach the Operator's cache, checked, before the release does.
#[cfg(test)]
mod extension_bundle_tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use alien_core::{
        DeploymentState, DeploymentStatus, Platform, CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
    };
    use alien_infra::extension_bundle::{host_target, testing::TestBundle};
    use axum::body::Body;
    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::{json, Value};
    use tokio_util::sync::CancellationToken;

    use super::{create_authenticated_client, sync_with_manager};
    use crate::{db::OperatorDb, OperatorConfig, OperatorState};

    const TEST_ENCRYPTION_KEY: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// How the manager serves one bundle object.
    #[derive(Clone)]
    enum Object {
        Whole(Vec<u8>),
        /// Half the bytes, then the connection fails.
        CutShort(Vec<u8>),
    }

    #[derive(Clone, Default)]
    struct Manager {
        sync: Arc<Mutex<Value>>,
        /// The body of each sync request, in order
        reports: Arc<Mutex<Vec<Value>>>,
        objects: Arc<Mutex<HashMap<String, Object>>>,
        hits: Arc<Mutex<HashMap<String, usize>>>,
    }

    async fn sync(State(manager): State<Manager>, Json(report): Json<Value>) -> Json<Value> {
        manager.reports.lock().unwrap().push(report);
        Json(manager.sync.lock().unwrap().clone())
    }

    async fn object(
        State(manager): State<Manager>,
        Path(name): Path<String>,
        headers: axum::http::HeaderMap,
    ) -> Response {
        // The bundle route is the manager's own: the Operator's token reaches it.
        if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer ax_dep_test")
        {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        *manager
            .hits
            .lock()
            .unwrap()
            .entry(name.clone())
            .or_default() += 1;
        match manager.objects.lock().unwrap().get(&name).cloned() {
            Some(Object::Whole(bytes)) => bytes.into_response(),
            Some(Object::CutShort(bytes)) => {
                let half = bytes[..bytes.len() / 2].to_vec();
                let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
                    vec![Ok(half), Err(std::io::Error::other("connection lost"))];
                // The failure waits, so the headers and the first half reach the Operator.
                let stream =
                    futures::StreamExt::then(futures::stream::iter(chunks), |chunk| async {
                        if chunk.is_err() {
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        }
                        chunk
                    });
                Body::from_stream(stream).into_response()
            }
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }

    impl Manager {
        async fn start(self) -> String {
            let app = Router::new()
                .route("/v1/sync", post(sync))
                .route("/v1/extensions/bundles/{digest}", get(object))
                .with_state(self);
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await });
            url
        }

        fn serve(&self, name: &str, object: Object) {
            self.objects
                .lock()
                .unwrap()
                .insert(name.to_string(), object);
        }

        fn hits(&self, name: &str) -> usize {
            self.hits.lock().unwrap().get(name).copied().unwrap_or(0)
        }

        /// The manager offers `release`, whose stack lists `bundle`.
        fn offer(&self, release: &str, bundle: &TestBundle) {
            *self.sync.lock().unwrap() = json!({
                "target": {
                    "releaseInfo": {
                        "releaseId": release,
                        "stack": {"id": "app", "resources": {}, "extensions": [bundle.manifest]}
                    },
                    "config": {"environmentVariables": {"variables": [], "hash": "", "createdAt": "now"}}
                }
            });
        }
    }

    /// The digest the manager serves a controller binary under.
    fn digest_of(bytes: &[u8]) -> String {
        format!("sha256:{:x}", <sha2::Sha256 as sha2::Digest>::digest(bytes))
    }

    fn host() -> alien_core::BinaryTarget {
        host_target().expect("tests run on a machine with a controller target")
    }

    async fn operator(data_dir: &std::path::Path) -> OperatorState {
        let db = OperatorDb::new(data_dir.to_str().unwrap(), TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        db.set_deployment_id("dep_ext").await.unwrap();
        OperatorState {
            config: OperatorConfig::builder()
                .platform(Platform::Aws)
                .operator_permission("diagnostics")
                .data_dir(data_dir.to_str().unwrap())
                .encryption_key(TEST_ENCRYPTION_KEY)
                .build(),
            db: Arc::new(db),
            service_provider: None,
            operations_sync_handler: None,
            pod_log_collection: false,
            cancel: CancellationToken::new(),
        }
    }

    fn folder(data_dir: &std::path::Path, bundle: &TestBundle) -> Vec<String> {
        let hex = bundle.manifest.digest.strip_prefix("sha256:").unwrap();
        let dir = data_dir
            .join("synced-extensions")
            .join(format!("{}@sha256-{hex}", bundle.manifest.name));
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(error) => panic!("{error}"),
        };
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }

    fn target_release(state: &DeploymentState) -> Option<&str> {
        state
            .target_release
            .as_ref()
            .and_then(|release| release.release_id.as_deref())
    }

    /// The manager's own state of the deployment, as it sends it with each sync: its target is
    /// the release it offers.
    fn manager_state(
        status: DeploymentStatus,
        current: Option<&Value>,
        target: Option<&Value>,
        error: Option<&Value>,
    ) -> Value {
        serde_json::to_value(DeploymentState {
            platform: Platform::Aws,
            status,
            current_release: current.map(|v| serde_json::from_value(v.clone()).unwrap()),
            target_release: target.map(|v| serde_json::from_value(v.clone()).unwrap()),
            stack_state: None,
            error: error.map(|v| serde_json::from_value(v.clone()).unwrap()),
            environment_info: None,
            runtime_metadata: None,
            retry_requested: false,
            protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        })
        .unwrap()
    }

    /// Adds the manager's state to its next answers, with the release it offers as the target.
    fn with_manager_state(
        manager: &Manager,
        status: DeploymentStatus,
        current: Option<&Value>,
        error: Option<&Value>,
    ) {
        let mut response = manager.sync.lock().unwrap().clone();
        let target = response["target"]["releaseInfo"].clone();
        response["currentState"] = manager_state(status, current, Some(&target), error);
        *manager.sync.lock().unwrap() = response;
    }

    fn last_report(manager: &Manager) -> Value {
        manager.reports.lock().unwrap().last().unwrap()["currentState"].clone()
    }

    /// A protected Operator offered a target that lists an extension downloads no bundle and
    /// doesn't take the target.
    #[tokio::test]
    async fn a_protected_operator_downloads_no_bundle_and_refuses_the_target() {
        let data_dir = tempfile::tempdir().unwrap();
        let bundle = TestBundle::new("acme", "1.0.0", &[(host(), b"controller")]);
        let manager = Manager::default();
        let url = manager.clone().start().await;
        manager.serve(&bundle.manifest.digest, Object::Whole(bundle.zip.clone()));
        manager.offer("rel_1", &bundle);
        let mut state = operator(data_dir.path()).await;
        state.config.release_signing = Some(crate::protected::test_signing("shop"));
        let client = create_authenticated_client("ax_dep_test").unwrap();

        // The sync itself succeeds: the target is refused, not the manager.
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();

        assert_eq!(manager.hits(&bundle.manifest.digest), 0);
        assert!(folder(data_dir.path(), &bundle).is_empty());
        let deployment = state.db.get_deployment_state().await.unwrap();
        assert_eq!(
            deployment.as_ref().and_then(target_release),
            None,
            "{deployment:?}"
        );
    }

    /// The Operator runs release `rel_1`, with `v1`'s bundle downloaded, and the manager offers
    /// `rel_2` with `v2`'s.
    async fn running_v1_offered_v2(
        data_dir: &std::path::Path,
        v2_core: impl FnOnce(&TestBundle) -> Object,
    ) -> (OperatorState, Manager, String, TestBundle, TestBundle) {
        let v1 = TestBundle::new("acme", "1.0.0", &[(host(), b"controller v1")]);
        let v2 = TestBundle::new("acme", "2.0.0", &[(host(), b"controller v2")]);
        let manager = Manager::default();
        let url = manager.clone().start().await;
        manager.serve(&v1.manifest.digest, Object::Whole(v1.zip.clone()));
        manager.offer("rel_1", &v1);
        let state = operator(data_dir).await;
        let client = create_authenticated_client("ax_dep_test").unwrap();
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let mut running = state.db.get_deployment_state().await.unwrap().unwrap();
        running.current_release = running.target_release.take();
        running.status = DeploymentStatus::Running;
        state.db.set_deployment_state(&running).await.unwrap();

        manager.serve(&v2.manifest.digest, v2_core(&v2));
        manager.offer("rel_2", &v2);
        (state, manager, url, v1, v2)
    }

    #[tokio::test]
    async fn downloads_a_new_digest_once_into_its_own_folder_before_accepting_the_release() {
        let directory = tempfile::tempdir().unwrap();
        let bundle = TestBundle::new("acme", "1.0.0", &[(host(), b"controller v1")]);
        let manager = Manager::default();
        let url = manager.clone().start().await;
        manager.serve(&bundle.manifest.digest, Object::Whole(bundle.zip.clone()));
        manager.serve(
            &digest_of(b"controller v1"),
            Object::Whole(b"controller v1".to_vec()),
        );
        manager.offer("rel_1", &bundle);
        let state = operator(directory.path()).await;
        let client = create_authenticated_client("ax_dep_test").unwrap();

        for _ in 0..2 {
            sync_with_manager(&state, &client, &url, false, None)
                .await
                .unwrap();
        }

        assert_eq!(folder(directory.path(), &bundle), ["core.zip"]);
        assert_eq!(
            manager.hits(&bundle.manifest.digest),
            1,
            "a digest it has is not downloaded again"
        );
        assert_eq!(
            manager.hits(&digest_of(b"controller v1")),
            0,
            "the controller binary the bundle pins for this machine is never downloaded"
        );
        let deployment = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(target_release(&deployment), Some("rel_1"));
    }

    #[tokio::test]
    async fn refuses_a_wrong_sha256_keeps_the_release_it_runs_and_reports_the_refusal() {
        let directory = tempfile::tempdir().unwrap();
        let (state, manager, url, v1, v2) = running_v1_offered_v2(directory.path(), |_| {
            Object::Whole(TestBundle::new("acme", "2.0.0", &[]).zip)
        })
        .await;
        let client = create_authenticated_client("ax_dep_test").unwrap();

        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();

        let deployment = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(target_release(&deployment), None, "rel_2 is not accepted");
        assert_eq!(deployment.status, DeploymentStatus::Running);
        assert_eq!(
            deployment
                .current_release
                .as_ref()
                .and_then(|release| release.release_id.as_deref()),
            Some("rel_1")
        );
        assert_eq!(folder(directory.path(), &v2), Vec::<String>::new());
        assert_eq!(folder(directory.path(), &v1), ["core.zip"]);
        // The deployment loop still runs rel_1 with its extension loaded.
        let provider = crate::extension_bundles::provider_for(
            None,
            &crate::extension_bundles::cache(directory.path().to_str().unwrap()),
            &deployment,
            "dep_ext",
            &alien_core::ClientConfig::Test,
        )
        .await
        .unwrap()
        .expect("rel_1 lists an extension");
        assert!(provider.extensions().is_some());

        // A health pass clears the deployment's error; the next sync still reports the refusal,
        // as the failed update to rel_2, and does not download the refused bundle again.
        let mut healthy = deployment.clone();
        healthy.error = None;
        state.db.set_deployment_state(&healthy).await.unwrap();
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let report = manager.reports.lock().unwrap().last().unwrap()["currentState"].clone();
        assert_eq!(report["status"], "update-failed", "{report}");
        assert_eq!(report["targetRelease"]["releaseId"], "rel_2");
        assert_eq!(report["currentRelease"]["releaseId"], "rel_1");
        assert_eq!(
            report["error"]["code"], "EXTENSION_BUNDLE_REFUSED",
            "{report}"
        );
        let message = report["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("Extension 'acme'") && message.contains("sha256"),
            "{message}"
        );
        assert_eq!(manager.hits(&v2.manifest.digest), 1);
        let deployment = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(deployment.status, DeploymentStatus::Running);
        assert_eq!(target_release(&deployment), None);
    }

    /// With no new target, a bundle of the release the deployment runs that fails its check
    /// fails the sync with the refusal: there is no update to fail instead.
    #[tokio::test]
    async fn a_refused_bundle_of_the_running_release_fails_the_sync() {
        let directory = tempfile::tempdir().unwrap();
        let (state, manager, url, v1, _v2) =
            running_v1_offered_v2(directory.path(), |v2| Object::Whole(v2.zip.clone())).await;
        *manager.sync.lock().unwrap() = json!({});
        let hex = v1.manifest.digest.strip_prefix("sha256:").unwrap();
        std::fs::remove_dir_all(
            directory
                .path()
                .join("synced-extensions")
                .join(format!("acme@sha256-{hex}")),
        )
        .unwrap();
        manager.serve(
            &v1.manifest.digest,
            Object::Whole(TestBundle::new("acme", "1.0.1", &[]).zip),
        );
        let client = create_authenticated_client("ax_dep_test").unwrap();

        let error = sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap_err();
        assert_eq!(error.code, "EXTENSION_BUNDLE_REFUSED", "{error}");
        assert!(!error.retryable);
    }

    /// A refusal holds for the claim that sent the target. A new claim for it is a new attempt,
    /// which downloads the bundle again, so a manager that now serves the pinned bytes gets the
    /// update.
    #[tokio::test]
    async fn a_new_claim_retries_a_refused_target() {
        let directory = tempfile::tempdir().unwrap();
        let (state, manager, url, _v1, v2) = running_v1_offered_v2(directory.path(), |_| {
            Object::Whole(TestBundle::new("acme", "2.0.0", &[]).zip)
        })
        .await;
        let client = create_authenticated_client("ax_dep_test").unwrap();
        let claimed = |attempt: &str| {
            let mut response = manager.sync.lock().unwrap().clone();
            response["executionClaim"] = json!({ "operationId": "op_1", "attemptId": attempt });
            *manager.sync.lock().unwrap() = response;
        };

        claimed("att_1");
        for _ in 0..2 {
            sync_with_manager(&state, &client, &url, false, None)
                .await
                .unwrap();
        }
        assert_eq!(
            manager.hits(&v2.manifest.digest),
            1,
            "one download per claim"
        );

        manager.serve(&v2.manifest.digest, Object::Whole(v2.zip.clone()));
        claimed("att_2");
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        assert_eq!(manager.hits(&v2.manifest.digest), 2);
        let deployment = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(target_release(&deployment), Some("rel_2"));
    }

    /// A delete the manager asks for after it sent a refused target still names that target in
    /// its state. The delete takes the configuration and runs with the release the deployment
    /// runs, whose extension is loaded; the refused release never becomes its target.
    #[tokio::test]
    async fn a_deployment_deletes_after_its_update_was_refused() {
        let directory = tempfile::tempdir().unwrap();
        let (state, manager, url, _v1, _v2) = running_v1_offered_v2(directory.path(), |_| {
            Object::Whole(TestBundle::new("acme", "2.0.0", &[]).zip)
        })
        .await;
        let client = create_authenticated_client("ax_dep_test").unwrap();
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        state.db.clear_deployment_config().await.unwrap();

        let running = state.db.get_deployment_state().await.unwrap().unwrap();
        let current = serde_json::to_value(running.current_release.as_ref().unwrap()).unwrap();
        with_manager_state(
            &manager,
            DeploymentStatus::DeletePending,
            Some(&current),
            None,
        );
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();

        let deleting = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(deleting.status, DeploymentStatus::DeletePending);
        assert_eq!(target_release(&deleting), Some("rel_1"));
        assert!(state.db.get_deployment_config().await.unwrap().is_some());
        // The delete reports itself, not the refused update.
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        assert_eq!(last_report(&manager)["status"], "delete-pending");
        let provider = crate::extension_bundles::provider_for(
            None,
            &crate::extension_bundles::cache(directory.path().to_str().unwrap()),
            &deleting,
            "dep_ext",
            &alien_core::ClientConfig::Test,
        )
        .await
        .unwrap()
        .expect("rel_1 lists an extension");
        assert!(provider.extensions().is_some());
    }

    /// A target whose bundle the manager doesn't hold fails the sync with an error a retry won't
    /// clear, since a release uploads its bundles before it is published, but the manager's
    /// control state still applies: a delete reaches the deployment and runs with the release it
    /// runs.
    #[tokio::test]
    async fn a_delete_reaches_the_deployment_while_its_target_cannot_download() {
        let directory = tempfile::tempdir().unwrap();
        let (state, manager, url, _v1, v2) =
            running_v1_offered_v2(directory.path(), |v2| Object::Whole(v2.zip.clone())).await;
        manager.objects.lock().unwrap().remove(&v2.manifest.digest);
        state.db.clear_deployment_config().await.unwrap();
        let running = state.db.get_deployment_state().await.unwrap().unwrap();
        let current = serde_json::to_value(running.current_release.as_ref().unwrap()).unwrap();
        with_manager_state(
            &manager,
            DeploymentStatus::DeletePending,
            Some(&current),
            None,
        );
        let client = create_authenticated_client("ax_dep_test").unwrap();

        let error = sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap_err();
        assert!(!error.retryable, "{error}");
        let deleting = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(deleting.status, DeploymentStatus::DeletePending);
        assert_eq!(target_release(&deleting), Some("rel_1"));
        assert!(state.db.get_deployment_config().await.unwrap().is_some());
    }

    /// The manager's state on a first install carries the target it offers. A target whose bundle
    /// fails its check is refused rather than taken from that state, its failure is reported, and
    /// a fixed release that follows is accepted.
    #[tokio::test]
    async fn a_first_install_refuses_the_target_the_managers_state_carries() {
        let directory = tempfile::tempdir().unwrap();
        let bad = TestBundle::new("acme", "1.0.0", &[(host(), b"controller v1")]);
        let manager = Manager::default();
        let url = manager.clone().start().await;
        manager.serve(
            &bad.manifest.digest,
            Object::Whole(TestBundle::new("acme", "1.0.0", &[]).zip),
        );
        manager.offer("rel_1", &bad);
        with_manager_state(&manager, DeploymentStatus::Pending, None, None);
        let state = operator(directory.path()).await;
        let client = create_authenticated_client("ax_dep_test").unwrap();

        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let deployment = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(target_release(&deployment), None, "rel_1 is not accepted");

        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let report = last_report(&manager);
        assert_eq!(report["status"], "provisioning-failed", "{report}");
        assert_eq!(report["targetRelease"]["releaseId"], "rel_1");
        assert_eq!(report["error"]["code"], "EXTENSION_BUNDLE_REFUSED");

        // The manager saves the failure and sends it back; the report still names the refusal.
        let refusal = report["error"].clone();
        with_manager_state(
            &manager,
            DeploymentStatus::ProvisioningFailed,
            None,
            Some(&refusal),
        );
        for _ in 0..2 {
            sync_with_manager(&state, &client, &url, false, None)
                .await
                .unwrap();
        }
        let report = last_report(&manager);
        assert_eq!(report["status"], "provisioning-failed", "{report}");
        assert_eq!(report["error"]["code"], "EXTENSION_BUNDLE_REFUSED");
        assert_eq!(manager.hits(&bad.manifest.digest), 1);

        let fixed = TestBundle::new("acme", "1.0.1", &[(host(), b"controller v2")]);
        manager.serve(&fixed.manifest.digest, Object::Whole(fixed.zip.clone()));
        manager.offer("rel_2", &fixed);
        with_manager_state(
            &manager,
            DeploymentStatus::ProvisioningFailed,
            None,
            Some(&refusal),
        );
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();
        let deployment = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(target_release(&deployment), Some("rel_2"));
        assert_eq!(deployment.status, DeploymentStatus::Pending);
    }

    /// A failure of the deployment's own, such as a failed health check, is reported as it is: a
    /// refused update does not replace it. Retention reports itself the same way.
    #[tokio::test]
    async fn a_refused_update_does_not_hide_the_deployments_own_status() {
        let directory = tempfile::tempdir().unwrap();
        let (state, manager, url, _v1, _v2) = running_v1_offered_v2(directory.path(), |_| {
            Object::Whole(TestBundle::new("acme", "2.0.0", &[]).zip)
        })
        .await;
        let client = create_authenticated_client("ax_dep_test").unwrap();
        sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap();

        for (status, reported) in [
            (DeploymentStatus::RefreshFailed, "refresh-failed"),
            (DeploymentStatus::Retained, "retained"),
        ] {
            let mut local = state.db.get_deployment_state().await.unwrap().unwrap();
            local.status = status;
            local.error = (status == DeploymentStatus::RefreshFailed).then(|| {
                alien_error::AlienError::new(alien_error::GenericError {
                    message: "health check failed".to_string(),
                })
            });
            state.db.set_deployment_state(&local).await.unwrap();
            sync_with_manager(&state, &client, &url, false, None)
                .await
                .unwrap();
            assert_eq!(last_report(&manager)["status"], reported);
        }
    }

    /// A bundle of the running release that fails its check fails the sync, but only after a new
    /// target has had its turn, so the fixed release is still accepted.
    #[tokio::test]
    async fn a_refused_running_bundle_does_not_block_a_fixed_target() {
        let directory = tempfile::tempdir().unwrap();
        let (state, manager, url, v1, _v2) =
            running_v1_offered_v2(directory.path(), |v2| Object::Whole(v2.zip.clone())).await;
        let hex = v1.manifest.digest.strip_prefix("sha256:").unwrap();
        std::fs::remove_dir_all(
            directory
                .path()
                .join("synced-extensions")
                .join(format!("acme@sha256-{hex}")),
        )
        .unwrap();
        manager.serve(
            &v1.manifest.digest,
            Object::Whole(TestBundle::new("acme", "1.0.1", &[]).zip),
        );
        let client = create_authenticated_client("ax_dep_test").unwrap();

        let error = sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap_err();
        assert_eq!(error.code, "EXTENSION_BUNDLE_REFUSED", "{error}");
        let deployment = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(target_release(&deployment), Some("rel_2"));
    }

    #[tokio::test]
    async fn a_download_cut_short_leaves_nothing_behind() {
        let directory = tempfile::tempdir().unwrap();
        let (state, _manager, url, _v1, v2) =
            running_v1_offered_v2(directory.path(), |v2| Object::CutShort(v2.zip.clone())).await;
        let client = create_authenticated_client("ax_dep_test").unwrap();

        let error = sync_with_manager(&state, &client, &url, false, None)
            .await
            .unwrap_err();

        assert!(
            error.message.contains("Extension 'acme'"),
            "{}",
            error.message
        );
        assert!(folder(directory.path(), &v2).is_empty());
        let deployment = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(target_release(&deployment), None);
    }

    #[tokio::test]
    async fn the_deployment_loop_refuses_a_release_whose_bundle_is_not_downloaded() {
        let directory = tempfile::tempdir().unwrap();
        let bundle = TestBundle::new("acme", "1.0.0", &[]);
        let deployment: DeploymentState = serde_json::from_value(json!({
            "platform": "aws", "status": "pending", "protocolVersion": CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            "targetRelease": {"releaseId": "rel_1", "stack": {"id": "app", "resources": {}, "extensions": [bundle.manifest]}}
        }))
        .unwrap();

        let error = crate::extension_bundles::provider_for(
            None,
            &crate::extension_bundles::cache(directory.path().to_str().unwrap()),
            &deployment,
            "dep_ext",
            &alien_core::ClientConfig::Test,
        )
        .await
        .err()
        .expect("nothing is downloaded");

        assert!(
            error.message.contains("Extension 'acme'") && error.message.contains("not downloaded"),
            "{}",
            error.message
        );
    }

    /// Writes `bundle` into the Operator's cache, as a finished download leaves it.
    fn cached(data_dir: &std::path::Path, bundle: &TestBundle) {
        let hex = bundle.manifest.digest.strip_prefix("sha256:").unwrap();
        let dir = data_dir
            .join("synced-extensions")
            .join(format!("{}@sha256-{hex}", bundle.manifest.name));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("core.zip"), &bundle.zip).unwrap();
    }

    #[tokio::test]
    async fn an_update_that_adds_an_extension_also_loads_the_release_it_moves_from() {
        let directory = tempfile::tempdir().unwrap();
        let acme = TestBundle::new("acme", "1.0.0", &[]);
        let beta = TestBundle::new("beta", "1.0.0", &[]);
        cached(directory.path(), &acme);
        cached(directory.path(), &beta);
        let state = |current: Vec<&TestBundle>, target: Vec<&TestBundle>| -> DeploymentState {
            let stack = |bundles: Vec<&TestBundle>| json!({"id": "app", "resources": {}, "extensions": bundles.iter().map(|b| &b.manifest).collect::<Vec<_>>()});
            serde_json::from_value(json!({
                "platform": "aws", "status": "update-pending", "protocolVersion": CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                "currentRelease": {"releaseId": "rel_1", "stack": stack(current)},
                "targetRelease": {"releaseId": "rel_2", "stack": stack(target)}
            }))
            .unwrap()
        };
        let cache = crate::extension_bundles::cache(directory.path().to_str().unwrap());

        let adds = crate::extension_bundles::provider_for(
            None,
            &cache,
            &state(vec![&acme], vec![&acme, &beta]),
            "dep_ext",
            &alien_core::ClientConfig::Test,
        )
        .await
        .unwrap()
        .unwrap();
        let same = crate::extension_bundles::provider_for(
            None,
            &cache,
            &state(vec![&acme], vec![&acme]),
            "dep_ext",
            &alien_core::ClientConfig::Test,
        )
        .await
        .unwrap()
        .unwrap();

        assert!(
            adds.for_current_release().is_some(),
            "an add-only update loads the current release"
        );
        assert!(same.for_current_release().is_none());
    }

    /// A manager that issues no claims: the manager's own sync route over its SQLite store. Bundle
    /// objects come from `bundles`, which counts each download.
    struct ClaimlessManager {
        store: Arc<dyn alien_manager::traits::DeploymentStore>,
        deployment_id: String,
        /// The ids of `rel_1` and `rel_2`.
        releases: Vec<String>,
        url: String,
        bundles: Manager,
    }

    impl ClaimlessManager {
        /// A pull deployment that runs `rel_1`, whose stack lists `v1`, with `rel_2`, whose stack
        /// lists `v2`, as its update.
        async fn start(dir: &std::path::Path, v1: &TestBundle, v2: &TestBundle) -> Self {
            use alien_manager::auth::Subject;
            use alien_manager::stores::sqlite::{
                SqliteDatabase, SqliteDeploymentStore, SqliteReleaseStore, SqliteTokenStore,
            };
            use alien_manager::traits::{
                CreateDeploymentGroupParams, CreateImportedDeploymentParams, CreateReleaseParams,
                DeploymentStore, ReleaseStore,
            };

            let db = Arc::new(
                SqliteDatabase::new(&dir.join("manager.db").to_string_lossy())
                    .await
                    .unwrap(),
            );
            let store: Arc<dyn DeploymentStore> = Arc::new(SqliteDeploymentStore::new(db.clone()));
            let releases: Arc<dyn ReleaseStore> = Arc::new(SqliteReleaseStore::new(db.clone()));
            let mut release_ids = Vec::new();
            for bundle in [v1, v2] {
                let stack: alien_core::Stack = serde_json::from_value(
                    json!({"id": "app", "resources": {}, "extensions": [bundle.manifest]}),
                )
                .unwrap();
                let release = releases
                    .create_release(
                        &Subject::system(),
                        CreateReleaseParams {
                            project_id: "default".to_string(),
                            stacks: HashMap::from([(Platform::Kubernetes, stack)]),
                            git_commit_sha: None,
                            git_commit_ref: None,
                            git_commit_message: None,
                            signed_stacks: Default::default(),
                            setup_templates: Default::default(),
                        },
                    )
                    .await
                    .unwrap();
                release_ids.push(release.id);
            }
            let group = store
                .create_deployment_group(
                    &Subject::system(),
                    CreateDeploymentGroupParams {
                        name: "group".to_string(),
                        max_deployments: 1,
                        setup: Default::default(),
                    },
                )
                .await
                .unwrap();
            let deployment = store
                .create_with_state(
                    &Subject::system(),
                    CreateImportedDeploymentParams {
                        name: "site".to_string(),
                        deployment_group_id: group.id,
                        platform: Platform::Kubernetes,
                        deployment_protocol_version: CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                        base_platform: None,
                        stack_settings: alien_core::StackSettings {
                            deployment_model: alien_core::DeploymentModel::Pull,
                            ..Default::default()
                        },
                        stack_state: alien_core::StackState::new(Platform::Kubernetes),
                        environment_info: None,
                        runtime_metadata: alien_core::RuntimeMetadata::default(),
                        status: "update-pending".to_string(),
                        current_release_id: Some(release_ids[0].clone()),
                        desired_release_id: Some(release_ids[1].clone()),
                        import_source: None,
                        setup_metadata: None,
                        setup_target: "test".to_string(),
                        setup_fingerprint: "test".to_string(),
                        setup_fingerprint_version: 1,
                        deployment_token: None,
                        management_config: None,
                        input_values: Default::default(),
                    },
                )
                .await
                .unwrap();

            let kv: Arc<dyn alien_bindings::traits::Kv> = Arc::new(
                alien_bindings::providers::kv::local::LocalKv::new(dir.join("kv"))
                    .await
                    .unwrap(),
            );
            let command_storage: Arc<dyn alien_bindings::traits::Storage> = Arc::new(
                alien_bindings::providers::storage::local::LocalStorage::new(
                    dir.join("storage").to_string_lossy().to_string(),
                )
                .unwrap(),
            );
            let state = alien_manager::routes::AppState {
                deployment_store: store.clone(),
                release_store: releases,
                project_store: Arc::new(alien_manager::providers::SingleWorkspaceProjects),
                token_store: Arc::new(SqliteTokenStore::new(db)),
                auth_validator: Arc::new(
                    alien_manager::providers::permissive_auth::PermissiveAuthValidator::new(),
                ),
                authz: Arc::new(alien_manager::providers::OssAuthz),
                telemetry_backend: Arc::new(alien_manager::providers::NullTelemetryBackend),
                credential_resolver: Arc::new(
                    alien_manager::providers::local_credentials::LocalCredentialResolver::new(
                        dir.to_path_buf(),
                    ),
                ),
                command_server: Arc::new(alien_commands::server::CommandServer::new(
                    kv.clone(),
                    command_storage,
                    Arc::new(alien_commands::dispatchers::NullCommandDispatcher),
                    Arc::new(alien_commands::InMemoryCommandRegistry::default()),
                    "http://localhost:0/v1".to_string(),
                    b"test-signing-key".to_vec(),
                )),
                config: Arc::new(alien_manager::ManagerConfig::default()),
                bindings_provider: None,
                target_bindings_providers: HashMap::new(),
                kv,
                http_client: reqwest::Client::new(),
                credential_cache: Arc::new(
                    alien_manager::routes::registry_proxy::CredentialCache::new(),
                ),
                pull_validation_cache: Arc::new(
                    alien_manager::routes::registry_proxy::PullValidationCache::new(),
                ),
                registry_routing_table: Arc::new(
                    alien_manager::routes::registry_proxy::RegistryRoutingTable::new(vec![])
                        .unwrap(),
                ),
                host_registrations: alien_infra::HostRegistrations::NONE,
                charts: None,
                runtime_identity: None,
                release_channels: None,
                bundle_signing_key: None,
                bundle_sources: None,
                extension_bundles: None,
                log_buffer: Arc::new(alien_manager::LogBuffer::new()),
                values: None,
                value_access: None,
                verify_limiter: Arc::new(alien_manager::values::VerifyLimiter::default()),
                signing: None,
            };

            let bundles = Manager::default();
            let app = alien_manager::routes::sync::router()
                .with_state(state)
                .merge(
                    Router::new()
                        .route("/v1/extensions/bundles/{digest}", get(object))
                        .with_state(bundles.clone()),
                );
            let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await });
            Self {
                store,
                deployment_id: deployment.id,
                releases: release_ids,
                url,
                bundles,
            }
        }

        async fn deployment(&self) -> alien_manager::traits::DeploymentRecord {
            self.store
                .get_deployment(&alien_manager::auth::Subject::system(), &self.deployment_id)
                .await
                .unwrap()
                .unwrap()
        }

        /// What the Retry action does.
        async fn retry(&self) {
            self.store
                .set_retry_requested(&alien_manager::auth::Subject::system(), &self.deployment_id)
                .await
                .unwrap();
        }
    }

    /// A manager that issues no claims sends the target with every sync, so a refusal holds
    /// until Retry. Each Retry downloads the refused bundle once more: still wrong, the target is
    /// refused again and reported; fixed, it is adopted.
    #[tokio::test]
    async fn each_retry_downloads_a_refused_target_once_from_a_manager_that_issues_no_claims() {
        let directory = tempfile::tempdir().unwrap();
        let v1 = TestBundle::new("acme", "1.0.0", &[(host(), b"controller v1")]);
        let v2 = TestBundle::new("acme", "2.0.0", &[(host(), b"controller v2")]);
        let manager = ClaimlessManager::start(directory.path(), &v1, &v2).await;
        manager
            .bundles
            .serve(&v1.manifest.digest, Object::Whole(v1.zip.clone()));
        manager.bundles.serve(
            &v2.manifest.digest,
            Object::Whole(TestBundle::new("acme", "2.0.0", &[]).zip),
        );
        let state = operator(&directory.path().join("operator")).await;
        state
            .db
            .set_deployment_id(&manager.deployment_id)
            .await
            .unwrap();
        state
            .db
            .set_deployment_state(
                &serde_json::from_value(json!({
                    "platform": "kubernetes", "status": "running",
                    "protocolVersion": CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                    "currentRelease": {
                        "releaseId": manager.releases[0],
                        "stack": {"id": "app", "resources": {}, "extensions": [v1.manifest]}
                    }
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let client = create_authenticated_client("ax_dep_test").unwrap();
        let syncs = |count: usize| {
            let (state, client, url) = (&state, &client, manager.url.clone());
            async move {
                for _ in 0..count {
                    sync_with_manager(state, client, &url, false, None)
                        .await
                        .unwrap();
                }
            }
        };
        let refused = |record: &alien_manager::traits::DeploymentRecord| {
            record.status == "update-failed"
                && !record.retry_requested
                && record
                    .error
                    .as_ref()
                    .is_some_and(|error| error.to_string().contains("EXTENSION_BUNDLE_REFUSED"))
        };

        syncs(4).await;
        assert_eq!(manager.bundles.hits(&v2.manifest.digest), 1);
        let record = manager.deployment().await;
        assert!(refused(&record), "{record:?}");

        for attempt in 2..=3 {
            manager.retry().await;
            syncs(4).await;
            assert_eq!(
                manager.bundles.hits(&v2.manifest.digest),
                attempt,
                "one download per Retry, not one per sync"
            );
            let record = manager.deployment().await;
            assert!(refused(&record), "{record:?}");
        }

        manager
            .bundles
            .serve(&v2.manifest.digest, Object::Whole(v2.zip.clone()));
        manager.retry().await;
        syncs(4).await;
        assert_eq!(manager.bundles.hits(&v2.manifest.digest), 4);
        let deployment = state.db.get_deployment_state().await.unwrap().unwrap();
        assert_eq!(
            target_release(&deployment),
            Some(manager.releases[1].as_str())
        );
    }

    #[tokio::test]
    async fn a_deployment_whose_releases_list_no_extensions_keeps_the_operators_provider() {
        let directory = tempfile::tempdir().unwrap();
        let deployment: DeploymentState = serde_json::from_value(json!({
            "platform": "aws", "status": "pending", "protocolVersion": CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            "targetRelease": {"releaseId": "rel_1", "stack": {"id": "app", "resources": {}}}
        }))
        .unwrap();
        let operators: Arc<dyn alien_infra::PlatformServiceProvider> =
            Arc::new(alien_infra::DefaultPlatformServiceProvider::default());

        let provider = crate::extension_bundles::provider_for(
            Some(operators.clone()),
            &crate::extension_bundles::cache(directory.path().to_str().unwrap()),
            &deployment,
            "dep_ext",
            &alien_core::ClientConfig::Test,
        )
        .await
        .unwrap()
        .unwrap();

        assert!(Arc::ptr_eq(&provider, &operators));
        assert!(!directory.path().join("synced-extensions").exists());
    }
}
