//! Alien Deployment - Unified deployment system
//!
//! This crate provides a single, resumable state machine for deploying infrastructure
//! across all platforms. It provides one function: `step()` that performs incremental
//! deployment steps.

mod ai_access_check;
mod deleting;
mod disk_loss;
pub use deleting::{delete_access_lost, destroy_without_runtime, installed_durable_resource_ids};
mod error;
mod helpers;
mod idle_pools;
mod initial_setup;
mod membership;
pub use initial_setup::{
    carry_selection_into_imported_state, retry_failed_setup_resources, setup_run_has_pending_update,
};
pub use membership::{membership_tick_wanted, run_membership_tick, sync_membership};
pub mod delete_client_config;
pub mod loop_contract;
pub mod manager_api_transport;
mod observe;
mod pending;
pub mod persisted_digest_key;
pub use pending::{
    enforce_frozen_gate_fixity, frozen_gating_inputs, prepare_direct_setup_update,
    prepare_imported_setup_retry, resolve_frozen_gate_answers,
    resolve_frozen_gate_answers_from_presence, strip_declined_live_resources,
    strip_frozen_declines, strip_frozen_declines_with_compute_settings, FrozenGateFixityCheck,
};
mod provisioning;
pub mod runner;
mod running;
pub mod setup_teardown;
#[cfg(any(test, feature = "test-utils"))]
pub mod testing;
pub mod transport;
mod updating;
pub use updating::adopt_applied_setup;

pub use error::{ErrorData, ResourceError, Result};
// Re-export types from alien-core
pub use alien_core::{
    AwsEnvironmentInfo, AzureEnvironmentInfo, DeploymentConfig, DeploymentState, DeploymentStatus,
    DeploymentStepResult, EnvironmentInfo, GcpEnvironmentInfo, Stack,
};

// Re-export helper functions
pub use ai_access_check::check_declared_ai_models;
pub use helpers::create_aggregated_error_from_stack_state;
pub use helpers::deployment_headline_error_from_state;
pub use helpers::deployment_state_error_from_headline;
pub use helpers::{
    check_deployer_secrets, collect_environment_info, environment_snapshot_hash,
    inject_monitoring_environment_variables, redact_held_values, redact_planned_values,
    redact_values_by_content, restore_held_values, secrets_digest_key_is_set,
    set_ephemeral_secrets_digest_key, set_secrets_digest_key, set_secrets_digest_key_if_unset,
    value_digest,
};
pub use observe::run_observe_pass;

use tracing::{debug, info, warn};

/// Resolve the GCP project number if the client config is GCP and project_number is not yet set.
/// GCP IAM condition expressions use project number (numeric) in resource.name, not project ID.
async fn resolve_gcp_project_number(
    client_config: alien_core::ClientConfig,
) -> alien_core::ClientConfig {
    if let alien_core::ClientConfig::Gcp(mut gcp_config) = client_config {
        if gcp_config.project_number.is_none() {
            let rm_client = alien_gcp_clients::ResourceManagerClient::new(
                reqwest::Client::new(),
                *gcp_config.clone(),
            );
            match alien_gcp_clients::ResourceManagerApi::get_project_metadata(
                &rm_client,
                gcp_config.project_id.clone(),
            )
            .await
            {
                Ok(project) => {
                    gcp_config.project_number = project.project_number;
                }
                Err(e) => {
                    warn!(error = %e, "Failed to resolve GCP project number; IAM conditions may not work");
                }
            }
        }
        alien_core::ClientConfig::Gcp(gcp_config)
    } else {
        client_config
    }
}

/// Execute one deployment step based on the current deployment state.
///
/// This function:
/// - Takes the current deployment state (which includes target release with stack)
/// - Takes the deployment configuration (management config, capabilities, env vars)
/// - Takes cloud credentials for executing the deployment
/// - Takes an optional service provider for platform services (real clients when `None`; a
///   deployment whose release lists extensions needs the provider that loaded them)
/// - Does ONE incremental step based on `current.status`
/// - Returns the complete next state (not a delta)
/// - Works identically whether called from CLI, controller, or manager
///
/// The caller is responsible for:
/// - Acquiring a lock on the deployment before calling
/// - Saving the returned state
/// - Releasing the lock after updating
///
/// # Arguments
/// * `current` - Current deployment state (includes current_release and target_release)
/// * `config` - Deployment configuration (management config, capabilities, env vars)
/// * `client_config` - Cloud credentials for deployment execution
/// * `service_provider` - Platform service provider; real clients when `None`, which a
///   deployment with extensions refuses
///
/// # Returns
/// `DeploymentStepResult` containing the complete next state and platform hints
pub async fn step(
    current: DeploymentState,
    config: DeploymentConfig,
    client_config: alien_core::ClientConfig,
    service_provider: Option<std::sync::Arc<dyn alien_infra::PlatformServiceProvider>>,
) -> Result<DeploymentStepResult> {
    let mut current = current;

    // Refuse an older control plane before project discovery or any cloud writes.
    let min_protocol =
        if config.base_platform.unwrap_or(current.platform) == alien_core::Platform::Gcp {
            alien_core::GCP_FEDERATION_DEPLOYMENT_PROTOCOL_VERSION
        } else {
            alien_core::MIN_SUPPORTED_DEPLOYMENT_PROTOCOL_VERSION
        };
    if current.protocol_version < min_protocol
        || current.protocol_version > alien_core::MAX_SUPPORTED_DEPLOYMENT_PROTOCOL_VERSION
    {
        return Err(alien_error::AlienError::new(
            ErrorData::IncompatibleDeploymentProtocol {
                found_version: current.protocol_version,
                min_supported_version: min_protocol,
                current_version: alien_core::MAX_SUPPORTED_DEPLOYMENT_PROTOCOL_VERSION,
                repair:
                    "Upgrade the management service and deployment actor before retrying setup."
                        .to_string(),
            },
        ));
    }

    // This step does no discovery, controller deserialization or mutation. The
    // runner must durably reconcile it before executing the next step. An old
    // manager rejects the report, leaving the old checkpoint usable by old actors.
    if current.protocol_version < alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION {
        current.protocol_version = alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION;
        return Ok(DeploymentStepResult {
            state: current,
            suggested_delay_ms: None,
            update_heartbeat: false,
            heartbeats: vec![],
            observed_inventory_batches: vec![],
        });
    }

    // If a deployment resumes after cleanup, invalidate the receipt durably
    // before any handler can restore public access or lifecycle rules. Clearing
    // it inside a mutating handler would lose the reset when that handler fails.
    if matches!(
        current.status,
        DeploymentStatus::Pending
            | DeploymentStatus::InitialSetup
            | DeploymentStatus::InitialSetupFailed
            | DeploymentStatus::PreflightsFailed
            | DeploymentStatus::Provisioning
            | DeploymentStatus::ProvisioningFailed
            | DeploymentStatus::WaitingForMachines
            | DeploymentStatus::WaitingForSecrets
            | DeploymentStatus::Running
            | DeploymentStatus::RefreshFailed
            | DeploymentStatus::UpdatePending
            | DeploymentStatus::Updating
            | DeploymentStatus::UpdateFailed
    ) {
        if let Some(metadata) = current.runtime_metadata.as_mut() {
            if metadata.retained_storage_protection_hash.is_some()
                || metadata.retained_storage_protection_confirmed_at.is_some()
                || metadata.retained_data_protection_started_at.is_some()
            {
                metadata.retained_data_protection_started_at = None;
                metadata.retained_storage_protection_hash = None;
                metadata.retained_storage_protection_confirmed_at = None;
                return Ok(DeploymentStepResult {
                    state: current,
                    suggested_delay_ms: None,
                    update_heartbeat: false,
                    heartbeats: vec![],
                    observed_inventory_batches: vec![],
                });
            }
        }
    }

    if current.status == DeploymentStatus::Running
        && current.target_release.as_ref().is_some_and(|target| {
            current
                .current_release
                .as_ref()
                .and_then(|release| release.release_id.as_ref())
                != target.release_id.as_ref()
        })
    {
        info!("A newer target release is available; starting update reconciliation");
        // An authorization recorded for an earlier release is stale. One issued for this
        // target is what lets its setup change through, and the manager sends it only once.
        let target_release_id = current
            .target_release
            .as_ref()
            .and_then(|target| target.release_id.clone());
        if let Some(metadata) = current.runtime_metadata.as_mut() {
            if metadata
                .setup_update_authorization
                .as_ref()
                .is_some_and(|authorization| {
                    target_release_id.as_deref() != Some(authorization.release_id.as_str())
                })
            {
                metadata.setup_update_authorization = None;
            }
        }
        current.status = DeploymentStatus::UpdatePending;
    }

    info!(
        "Executing deployment step (status: {:?}, platform: {:?})",
        current.status, current.platform
    );

    if let Some(stack_state) = current.stack_state.as_mut() {
        helpers::adopt_unkeyed_hashes(
            stack_state,
            &config.environment_variables,
            config.monitoring.as_ref(),
        )?;
    }

    // Resolve GCP project number for IAM condition expressions
    let client_config = resolve_gcp_project_number(client_config).await;

    // Extract target stack from target_release (optional — only required by
    // Pending, UpdatePending, Delete*, and *Failed handlers that receive the
    // stack directly; InitialSetup/Provisioning/Running/Updating get it from
    // runtime_metadata.prepared_stack instead).
    let target_stack = current.target_release.as_ref().map(|r| r.stack.clone());

    let service_provider = helpers::service_provider_for(&current, service_provider)?;

    // Dispatch to appropriate handler based on status
    // Mutation and injection strategy:
    // - Pending: Applies mutations, stores prepared_stack in runtime_metadata, validates env var injection
    // - UpdatePending: Applies mutations, stores prepared_stack in runtime_metadata
    // - InitialSetup: Use prepared_stack, deploy setup-owned Frozen resources
    // - Provisioning/Updating: Use prepared_stack with env vars injected for Alien-owned Live resources
    // - Running: Use prepared_stack with env vars for health checks (read-only, no config changes)
    // - Delete phases: Use prepared_stack for deletion (no env var injection needed)
    //
    // This ensures:
    // 1. Mutations are applied once per deployment phase (in Pending/UpdatePending)
    // 2. Env vars are only injected when deploying resources that use them (functions/services)
    // 3. Health checks and deletions don't modify resource configurations
    // Helper to require target_stack for handlers that need it
    let require_target_stack = || -> Result<Stack> {
        target_stack.clone().ok_or_else(|| {
            alien_error::AlienError::new(ErrorData::MissingConfiguration {
                message: "Target release required for deployment".to_string(),
            })
        })
    };

    // Each handler's future is boxed: unboxed, a debug build gives every one of them its own slot
    // in this poll's stack frame, more than a bounded Tokio worker stack holds.
    let update = match current.status {
        DeploymentStatus::Pending => {
            Box::pin(pending::handle_pending(
                current,
                require_target_stack()?,
                config,
                client_config,
                service_provider,
            ))
            .await?
        }
        DeploymentStatus::PreflightsFailed => {
            if !current.retry_requested {
                debug!("Deployment preflights failed and no retry is requested, no action");
                DeploymentStepResult {
                    state: current,
                    suggested_delay_ms: None,
                    update_heartbeat: false,
                    heartbeats: vec![],
                    observed_inventory_batches: vec![],
                }
            } else {
                let mut retry_state = current;
                retry_state.status = DeploymentStatus::Pending;
                retry_state.error = None;
                retry_state.retry_requested = false;
                Box::pin(pending::handle_pending(
                    retry_state,
                    require_target_stack()?,
                    config,
                    client_config,
                    service_provider,
                ))
                .await?
            }
        }
        DeploymentStatus::InitialSetup => {
            Box::pin(initial_setup::handle_initial_setup(
                current,
                config,
                client_config,
                service_provider,
            ))
            .await?
        }
        DeploymentStatus::Provisioning => {
            Box::pin(provisioning::handle_provisioning(
                current,
                config,
                client_config,
                service_provider,
            ))
            .await?
        }
        DeploymentStatus::WaitingForMachines | DeploymentStatus::WaitingForSecrets => {
            // A prepared target identifies an update. Initial setup can already have
            // a current release after import, before its workloads finish provisioning.
            let has_pending_target = current
                .runtime_metadata
                .as_ref()
                .is_some_and(|metadata| metadata.pending_prepared_stack.is_some());
            if has_pending_target {
                Box::pin(updating::handle_updating(
                    current,
                    config,
                    client_config,
                    service_provider,
                ))
                .await?
            } else {
                Box::pin(provisioning::handle_provisioning(
                    current,
                    config,
                    client_config,
                    service_provider,
                ))
                .await?
            }
        }
        DeploymentStatus::Running => {
            Box::pin(running::handle_running(
                current,
                config,
                client_config,
                service_provider,
            ))
            .await?
        }
        DeploymentStatus::UpdatePending => {
            Box::pin(updating::handle_update_pending(
                current,
                require_target_stack()?,
                config,
                client_config,
                service_provider,
            ))
            .await?
        }
        DeploymentStatus::Updating => {
            Box::pin(updating::handle_updating(
                current,
                config,
                client_config,
                service_provider,
            ))
            .await?
        }
        DeploymentStatus::DeletePending => {
            Box::pin(deleting::handle_delete_pending(
                current,
                config,
                client_config,
                service_provider,
            ))
            .await?
        }
        DeploymentStatus::Deleting => {
            Box::pin(deleting::handle_deleting(
                current,
                config,
                client_config,
                service_provider,
            ))
            .await?
        }
        DeploymentStatus::TeardownRequired => {
            Box::pin(deleting::handle_teardown_required(current)).await?
        }
        // Failed states - retry failed resources and transition back to active status
        DeploymentStatus::InitialSetupFailed => {
            Box::pin(initial_setup::handle_initial_setup_failed(
                current,
                require_target_stack()?,
                config,
                client_config,
                service_provider,
            ))
            .await?
        }
        DeploymentStatus::ProvisioningFailed => {
            Box::pin(provisioning::handle_provisioning_failed(
                current,
                require_target_stack()?,
                config,
                client_config,
                service_provider,
            ))
            .await?
        }
        DeploymentStatus::UpdateFailed => {
            Box::pin(updating::handle_update_failed(
                current,
                require_target_stack()?,
                config,
                client_config,
                service_provider,
            ))
            .await?
        }
        DeploymentStatus::DeleteFailed => {
            Box::pin(deleting::handle_delete_failed(
                current,
                config,
                client_config,
                service_provider,
            ))
            .await?
        }
        DeploymentStatus::TeardownFailed => {
            debug!("Deployment setup teardown failed, no normal deployment action");
            DeploymentStepResult {
                state: current,
                suggested_delay_ms: None,
                update_heartbeat: false,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
            }
        }
        DeploymentStatus::RefreshFailed => {
            Box::pin(running::handle_refresh_failed(
                current,
                config,
                client_config,
                service_provider,
            ))
            .await?
        }
        DeploymentStatus::RetentionRequired
        | DeploymentStatus::Retained
        | DeploymentStatus::Deleted => {
            debug!("Deployment is deleted, no action");
            DeploymentStepResult {
                state: current,
                suggested_delay_ms: None,
                update_heartbeat: false,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
            }
        }
        DeploymentStatus::Error => {
            debug!("Deployment is in error state, no action");
            DeploymentStepResult {
                state: current,
                suggested_delay_ms: None,
                update_heartbeat: false,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
            }
        }
    };

    Ok(update)
}
