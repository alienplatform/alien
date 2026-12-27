use crate::{
    DeploymentConfig, DeploymentState, DeploymentStatus, DeploymentStepResult, ErrorData, Result,
};
use alien_core::{
    InitialSetupAuthority, ResourceLifecycle, ResourceStatus, RuntimeMetadata, Stack, StackState,
    StackStatus,
};
use alien_error::{AlienError, Context};
use alien_infra::setup_scaffolding::{
    self, ScaffoldingProgress, SeedContext, SetupScaffoldingContext,
};
use alien_infra::{
    DeploymentRegistries, HostRegistrations, RunningResourcePolicy, StackExecutor, StackStateExt,
};
use std::collections::HashSet;
use tracing::{debug, info, warn};

/// Handle InitialSetup status (deploy setup-owned Frozen resources)
///
/// This step:
/// 1. Uses the prepared stack from runtime_metadata (mutated in Pending phase)
/// 2. Under direct setup, advances the setup scaffolding of runtime-owned resources
/// 3. Executes one deployment step for Frozen resources, then seeds the scaffolded resources'
///    controller state once their scaffolding is done
/// 4. Updates stack state with the result
/// 5. Transitions to Provisioning when Frozen resources are deployed and scaffolding is done
///
/// Note: Stack settings are set during Pending phase and should not change mid-deployment.
pub async fn handle_initial_setup(
    current: DeploymentState,
    config: DeploymentConfig,
    client_config: alien_core::ClientConfig,
    service_provider: std::sync::Arc<dyn alien_infra::PlatformServiceProvider>,
) -> Result<DeploymentStepResult> {
    info!("Handling InitialSetup status");

    // Clone current first before moving any fields
    let current_cloned = current.clone();

    // Stack state is required
    let mut stack_state = current.stack_state.ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: "Stack state required for initial setup".to_string(),
        })
    })?;

    // Get runtime metadata (must exist from Pending phase). Mutable because
    // sync_secrets_to_vault updates the last-synced hash.
    let mut runtime_metadata = current.runtime_metadata.ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: "Runtime metadata with prepared stack required for initial setup".to_string(),
        })
    })?;

    // An imported install's stack was prepared at registration without cloud credentials, so
    // its pools hold the catalog default machine. Pick from the subscription's free quota
    // before the cluster's controller has started. Selection is a step of its own: the pick
    // and the cleared marker are saved at once, before any resource work, so a failure later
    // cannot persist the marker again and re-pick against quota that half-created machines use.
    let first_import = runtime_metadata.first_setup_machines_unselected;
    if take_first_setup_selection(&mut runtime_metadata, current.platform) {
        let release_stack = current
            .target_release
            .as_ref()
            .map(|release| &release.stack);
        if let (Some(prepared), Some(release_stack)) =
            (runtime_metadata.prepared_stack.as_ref(), release_stack)
        {
            let (selected, results) = alien_preflights::runner::PreflightRunner::new()
                .select_first_setup_machines(
                    release_stack,
                    prepared,
                    &stack_state,
                    &config,
                    &client_config,
                )
                .await
                .context(ErrorData::PreflightChecksFailed)?;
            for result in &results {
                for warning in &result.warnings {
                    warn!(%warning, "First-setup machine selection");
                }
            }
            if let Some(selected) = selected {
                carry_selection_into_imported_state(&mut stack_state, &selected);
                runtime_metadata.prepared_stack = Some(selected);
            }
        } else {
            warn!("First-setup machine selection skipped: the deployment has no prepared stack or target release");
        }
        lower_idle_pools_of_import(&mut runtime_metadata, &mut stack_state, current.platform);
        return Ok(first_setup_selection_result(
            current_cloned,
            stack_state,
            runtime_metadata,
        ));
    }
    if first_import {
        lower_idle_pools_of_import(&mut runtime_metadata, &mut stack_state, current.platform);
    }

    let target_stack =
        crate::helpers::injected_target_stack(&runtime_metadata, &config, current.platform)?;

    // Sync secrets to vault if the vault is already Running (from a previous
    // step). The executor checks dependencies against the pre-step state, so a
    // vault that became Running in step N won't unblock dependents until step
    // N+1 — giving us this window to sync secrets before any function starts.
    let vault_is_running = stack_state
        .resources
        .get("secrets")
        .map(|r| r.status == ResourceStatus::Running)
        .unwrap_or(false);

    if vault_is_running {
        let synced = crate::helpers::sync_secrets_to_vault(
            &target_stack,
            &stack_state,
            &client_config,
            &config,
            &mut runtime_metadata,
        )
        .await?;

        if synced {
            info!("Secrets synced to vault during InitialSetup");
        }
    }

    // Deploy setup-owned resources during initial setup. Live resources are
    // created later in Provisioning using the permissions granted by setup.
    info!("Deploying frozen resources in initial setup");
    let client_config_for_scaffolding = client_config.clone();
    let executor = StackExecutor::builder(&target_stack, client_config)
        .deployment_config(&config)
        .maybe_rollout_id(
            current
                .target_release
                .as_ref()
                .and_then(|release| release.release_id.clone()),
        )
        .service_provider(service_provider.clone())
        .initial_setup_authority(runtime_metadata.initial_setup_authority)
        .lifecycle_filter(vec![ResourceLifecycle::Frozen])
        // Imported keys must establish availability before dependent setup work can advance.
        .running_resource_policy(RunningResourcePolicy::OptIn)
        // Resumed setup may contain unfinished Live work; only runtime may advance it.
        .step_out_of_scope_resources(false)
        .build()
        .context(ErrorData::StackExecutionFailed {
            message: "Failed to create stack executor for initial setup".to_string(),
        })?;

    let scaffolding = match runtime_metadata.initial_setup_authority {
        InitialSetupAuthority::DirectSetup => {
            match reconcile_setup_scaffolding(
                &target_stack,
                &stack_state,
                &client_config_for_scaffolding,
                service_provider.as_ref(),
                &mut runtime_metadata,
            )
            .await
            {
                Ok(progress) => progress,
                Err(error) => {
                    return Ok(failed_keeping_record(
                        current_cloned,
                        stack_state,
                        runtime_metadata,
                        error,
                    ))
                }
            }
        }
        // An imported setup created the scaffolding itself, from the template.
        InitialSetupAuthority::ImportedHandoff => ScaffoldingProgress::Done,
    };

    let pre_step_state = stack_state.clone();
    let mut step_result = match match runtime_metadata.initial_setup_authority {
        InitialSetupAuthority::DirectSetup => executor.step(stack_state).await,
        InitialSetupAuthority::ImportedHandoff => executor.continue_imported(stack_state).await,
    }
    .context(ErrorData::StackExecutionFailed {
        message: "Failed to execute deployment step".to_string(),
    }) {
        Ok(step_result) => step_result,
        Err(error) => {
            return Ok(failed_keeping_record(
                current_cloned,
                pre_step_state,
                runtime_metadata,
                error,
            ))
        }
    };

    // The handoff below requires Done, so no runtime controller starts from an unseeded state.
    if runtime_metadata.initial_setup_authority == InitialSetupAuthority::DirectSetup
        && scaffolding == ScaffoldingProgress::Done
    {
        if let Err(error) = seed_setup_scaffolding(
            &target_stack,
            &mut step_result.next_state,
            &config,
            &client_config_for_scaffolding,
            service_provider.as_ref(),
            &runtime_metadata,
        )
        .await
        {
            return Ok(failed_keeping_record(
                current_cloned,
                step_result.next_state,
                runtime_metadata,
                error,
            ));
        }
    }

    let pending_recovery_updates = match runtime_metadata.initial_setup_authority {
        InitialSetupAuthority::DirectSetup => match executor
            .pending_recovery_updates(&step_result.next_state)
            .context(ErrorData::StackExecutionFailed {
                message: "Failed to determine outstanding setup recovery updates".to_string(),
            }) {
            Ok(pending) => pending,
            Err(error) => {
                return Ok(failed_keeping_record(
                    current_cloned,
                    step_result.next_state.clone(),
                    runtime_metadata,
                    error,
                ));
            }
        },
        // An imported setup never plans an update, so its failures stand.
        InitialSetupAuthority::ImportedHandoff => HashSet::new(),
    };

    // Compute status only for Frozen resources. A stack with no Frozen
    // resources can hand off immediately to Provisioning.
    let mut stack_status = compute_lifecycle_status(
        &target_stack,
        &step_result.next_state,
        ResourceLifecycle::Frozen,
        &pending_recovery_updates,
    )
    .context(ErrorData::StackExecutionFailed {
        message: "Failed to compute initial setup status".to_string(),
    })?;

    if runtime_metadata.initial_setup_authority == InitialSetupAuthority::DirectSetup {
        // Removed resources are not part of the target lifecycle status. The planner
        // also excludes deletions already underway, so retain their completion gate.
        let mut removed_frozen =
            step_result
                .next_state
                .resources
                .iter()
                .filter(|(id, resource)| {
                    resource.lifecycle == Some(ResourceLifecycle::Frozen)
                        && !target_stack.resources.contains_key(*id)
                });
        if removed_frozen
            .clone()
            .any(|(_, resource)| resource.status == ResourceStatus::DeleteFailed)
        {
            stack_status = StackStatus::Failure;
        } else if stack_status == StackStatus::Running {
            // A dependency can become ready during this step, making a deferred
            // update actionable only now. Healthy old resources are not convergence.
            let plan = match executor.plan(&step_result.next_state).context(
                ErrorData::StackExecutionFailed {
                    message: "Failed to plan remaining initial setup work".to_string(),
                },
            ) {
                Ok(plan) => plan,
                Err(error) => {
                    return Ok(failed_keeping_record(
                        current_cloned,
                        step_result.next_state,
                        runtime_metadata,
                        error,
                    ));
                }
            };
            if !plan.creates.is_empty()
                || !plan.updates.is_empty()
                || !plan.deletes.is_empty()
                || removed_frozen.any(|(_, resource)| resource.status == ResourceStatus::Deleting)
            {
                stack_status = StackStatus::InProgress;
            }
        }
    }

    let result = if stack_status == StackStatus::Running && scaffolding == ScaffoldingProgress::Done
    {
        info!("Initial setup complete (frozen resources deployed), transitioning to Provisioning");

        // Debug: log all resources in stack state to diagnose external binding persistence
        for (res_id, res_state) in &step_result.next_state.resources {
            debug!(
                resource_id = %res_id,
                status = ?res_state.status,
                has_outputs = res_state.outputs.is_some(),
                lifecycle = ?res_state.lifecycle,
                "InitialSetup complete: resource in stack state"
            );
        }

        // Note: Cross-account access setup happens in the manager after this step
        // The manager has access to the artifact registry binding

        if config.setup_run {
            runtime_metadata.automatic_setup =
                config.stack_settings.setup_management == alien_core::SetupManagement::Automatic;
        }
        let mut next = current_cloned;
        next.status = DeploymentStatus::Provisioning;
        next.stack_state = Some(step_result.next_state);
        next.error = None;
        next.runtime_metadata = Some(runtime_metadata);

        // Add a short delay before starting Provisioning to allow AWS IAM inline
        // policies (applied during InitialSetup via ApplyingResourcePermissions) to
        // propagate. IAM eventual consistency can take up to ~60s, but typically
        // settles within 10s. Without this delay, Provisioning may start immediately
        // and hit AccessDenied on the management role for newly-attached policies.
        DeploymentStepResult {
            state: next,
            suggested_delay_ms: Some(10_000),
            update_heartbeat: false,
            heartbeats: vec![],
            observed_inventory_batches: vec![],
        }
    } else if stack_status == StackStatus::Failure {
        info!("Initial setup failed");

        let failed_resources: Vec<(String, String)> = step_result
            .next_state
            .resources
            .values()
            .filter(|r| !pending_recovery_updates.contains(r.config.id()))
            .filter(|r| {
                r.lifecycle == Some(ResourceLifecycle::Frozen)
                    && matches!(
                        r.status,
                        alien_core::ResourceStatus::ProvisionFailed
                            | alien_core::ResourceStatus::UpdateFailed
                            | alien_core::ResourceStatus::DeleteFailed
                            | alien_core::ResourceStatus::RefreshFailed
                    )
            })
            .map(|r| (r.config.id().to_string(), r.resource_type.clone()))
            .collect();
        let mut next_state = step_result.next_state;

        let failed_refs: Vec<(&str, &str)> = failed_resources
            .iter()
            .map(|(id, t)| (id.as_str(), t.as_str()))
            .collect();

        crate::helpers::interrupt_in_progress_resources(
            &mut next_state,
            &failed_refs,
            Some(ResourceLifecycle::Frozen),
        )?;

        let mut next = current_cloned;
        next.status = DeploymentStatus::InitialSetupFailed;
        next.stack_state = Some(next_state);
        next.error = None;
        next.runtime_metadata = Some(runtime_metadata);

        DeploymentStepResult {
            state: next,
            suggested_delay_ms: None,
            update_heartbeat: false,
            heartbeats: vec![],
            observed_inventory_batches: vec![],
        }
    } else {
        // Frozen resources may all be Running while scaffolding is not, and a step with no
        // delay of its own would then re-enter setup at once, ahead of IAM's read-after-write.
        let suggested_delay_ms = match scaffolding {
            ScaffoldingProgress::InProgress => step_result
                .suggested_delay_ms
                .or(Some(SCAFFOLDING_POLL_DELAY_MS)),
            ScaffoldingProgress::Done => step_result.suggested_delay_ms,
        };
        // Still in progress — log which Frozen resources are not yet running.
        let non_running =
            non_running_resources_for_lifecycle(&target_stack, &step_result.next_state);
        info!(
            "Initial setup in progress. Non-running resources: [{}]",
            non_running.join(", ")
        );

        let mut next = current_cloned;
        next.stack_state = Some(step_result.next_state);
        next.runtime_metadata = Some(runtime_metadata);

        DeploymentStepResult {
            state: next,
            suggested_delay_ms,
            update_heartbeat: false,
            heartbeats: step_result.heartbeats,
            observed_inventory_batches: vec![],
        }
    };

    Ok(result)
}

const SCAFFOLDING_POLL_DELAY_MS: u64 = 5_000;

/// True exactly once per imported Azure install: the marker set at registration is cleared
/// here, and the caller saves the cleared marker with the step result.
fn take_first_setup_selection(
    metadata: &mut alien_core::RuntimeMetadata,
    platform: alien_core::Platform,
) -> bool {
    let marked = std::mem::take(&mut metadata.first_setup_machines_unselected);
    marked
        && platform == alien_core::Platform::Azure
        && metadata.initial_setup_authority == InitialSetupAuthority::ImportedHandoff
}

/// Registration prepares an import as if every workload were on, so its setup digest does not
/// depend on the inputs. Before the cluster is created, the pools nothing runs on drop to zero.
fn lower_idle_pools_of_import(
    metadata: &mut alien_core::RuntimeMetadata,
    stack_state: &mut StackState,
    platform: alien_core::Platform,
) {
    if let Some(prepared) = metadata.prepared_stack.as_mut() {
        if crate::idle_pools::lower_idle_pools(prepared, platform, None) {
            carry_selection_into_imported_state(stack_state, prepared);
        }
    }
}

/// The same for a platform that records the imported release as current: its first rollout starts
/// at UpdatePending, and InitialSetup never runs. The marker stays set on such an install, so what
/// tells a first rollout apart is a cluster that was registered and not created yet. An install
/// whose cluster runs keeps its machines. An automatic setup goes on to InitialSetup.
///
/// Only the registered cluster changes. A setup update is authorized for the digest of the stored
/// stack, which includes its counts.
pub(crate) fn lower_idle_pools_of_first_rollout(
    metadata: &alien_core::RuntimeMetadata,
    stack_state: &mut StackState,
    platform: alien_core::Platform,
) {
    if !metadata.first_setup_machines_unselected || metadata.automatic_setup {
        return;
    }
    let Some(mut prepared) = metadata.prepared_stack.clone() else {
        return;
    };
    let created = stack_state.resources.values().any(|resource| {
        resource
            .config
            .downcast_ref::<alien_core::ComputeCluster>()
            .is_some()
            && !matches!(
                resource.status,
                ResourceStatus::Pending | ResourceStatus::Provisioning
            )
    });
    if !created && crate::idle_pools::lower_idle_pools(&mut prepared, platform, None) {
        carry_selection_into_imported_state(stack_state, &prepared);
    }
}

/// The imported state registers each cluster with the machines the stack was prepared with, and
/// the next step refuses state that differs from the stack it plans from. A pick therefore also
/// goes into the registered cluster, for the groups that have no machines yet: the whole
/// group (machine, profile, counts), as the pick wrote it.
pub fn carry_selection_into_imported_state(stack_state: &mut StackState, selected: &Stack) {
    use alien_core::ComputeCluster;
    for (id, entry) in &selected.resources {
        let Some(chosen) = entry.config.downcast_ref::<ComputeCluster>() else {
            continue;
        };
        let Some(registered) = stack_state.resources.get_mut(id) else {
            continue;
        };
        if !matches!(
            registered.status,
            ResourceStatus::Pending | ResourceStatus::Provisioning
        ) {
            continue;
        }
        let Some(cluster) = registered.config.downcast_mut::<ComputeCluster>() else {
            continue;
        };
        for group in cluster.capacity_groups.iter_mut() {
            if let Some(pick) = chosen
                .capacity_groups
                .iter()
                .find(|pick| pick.group_id == group.group_id)
            {
                *group = pick.clone();
            }
        }
    }
}

/// The result of the selecting step: the pick and the cleared marker are saved with the state
/// as it was, and nothing is planned or created. The next step plans from the saved pick.
fn first_setup_selection_result(
    mut state: DeploymentState,
    stack_state: StackState,
    runtime_metadata: alien_core::RuntimeMetadata,
) -> DeploymentStepResult {
    state.stack_state = Some(stack_state);
    state.runtime_metadata = Some(runtime_metadata);
    DeploymentStepResult {
        state,
        suggested_delay_ms: None,
        update_heartbeat: false,
        heartbeats: vec![],
        observed_inventory_batches: vec![],
    }
}

/// Setup scaffolding records each object in `runtime_metadata` as it is created, and the runner's
/// failure path would persist the state from before the step, dropping those records. So once
/// scaffolding has run, a step fails itself with the record it holds.
fn failed_keeping_record(
    current: DeploymentState,
    stack_state: StackState,
    runtime_metadata: alien_core::RuntimeMetadata,
    error: AlienError<ErrorData>,
) -> DeploymentStepResult {
    let mut next = current;
    next.status = DeploymentStatus::InitialSetupFailed;
    next.stack_state = Some(stack_state);
    next.error = Some(error.into_generic());
    next.retry_requested = false;
    next.runtime_metadata = Some(runtime_metadata);
    DeploymentStepResult {
        state: next,
        suggested_delay_ms: None,
        update_heartbeat: false,
        heartbeats: vec![],
        observed_inventory_batches: vec![],
    }
}

async fn reconcile_setup_scaffolding(
    target_stack: &Stack,
    stack_state: &StackState,
    client_config: &alien_core::ClientConfig,
    service_provider: &dyn alien_infra::PlatformServiceProvider,
    runtime_metadata: &mut alien_core::RuntimeMetadata,
) -> Result<ScaffoldingProgress> {
    let ctx = SetupScaffoldingContext {
        client_config,
        service_provider,
        resource_prefix: &stack_state.resource_prefix,
    };
    setup_scaffolding::reconcile(
        &ctx,
        target_stack,
        stack_state,
        &mut runtime_metadata.setup_scaffolding,
        &mut runtime_metadata.gcp_sandbox_scaffolding,
    )
    .await
    .context(ErrorData::StackExecutionFailed {
        message: "Failed to create setup scaffolding".to_string(),
    })
}

/// Hands each scaffolded resource the facts a template setup would have registered for it.
async fn seed_setup_scaffolding(
    target_stack: &Stack,
    stack_state: &mut StackState,
    config: &DeploymentConfig,
    client_config: &alien_core::ClientConfig,
    service_provider: &dyn alien_infra::PlatformServiceProvider,
    runtime_metadata: &alien_core::RuntimeMetadata,
) -> Result<()> {
    let seeds = setup_scaffolding::seeds(
        &SetupScaffoldingContext {
            client_config,
            service_provider,
            resource_prefix: &stack_state.resource_prefix,
        },
        target_stack,
        stack_state,
        &runtime_metadata.setup_scaffolding,
    )
    .context(ErrorData::StackExecutionFailed {
        message: "Failed to resolve setup scaffolding seeds".to_string(),
    })?;
    let extensions = alien_infra::LoadedExtensions::from_provider(target_stack, service_provider)
        .context(ErrorData::StackExecutionFailed {
        message: "Failed to load the stack's extensions for setup scaffolding".to_string(),
    })?;
    let (stack, settings, management_config, mut seeded) = (
        target_stack.clone(),
        config.stack_settings.clone(),
        config.management_config.clone(),
        stack_state.clone(),
    );
    *stack_state = alien_infra::run_hooks(move || {
        let registries =
            DeploymentRegistries::for_stack(&stack, &HostRegistrations::NONE, &extensions);
        setup_scaffolding::apply_seeds(
            &SeedContext {
                registry: &registries.importers,
                stack_settings: &settings,
                management_config: management_config.as_ref(),
            },
            &stack,
            &mut seeded,
            seeds,
        )
        .map(|()| seeded)
    })
    .await
    .and_then(|seeded| seeded)
    .context(ErrorData::StackExecutionFailed {
        message: "Failed to seed resources from setup scaffolding".to_string(),
    })?;
    Ok(())
}

fn compute_lifecycle_status(
    stack: &Stack,
    stack_state: &StackState,
    lifecycle: ResourceLifecycle,
    pending_recovery_updates: &HashSet<&str>,
) -> alien_core::Result<StackStatus> {
    let statuses: Vec<ResourceStatus> = stack
        .resources()
        .filter(|(_, entry)| entry.lifecycle == lifecycle)
        .map(|(resource_id, _)| {
            if pending_recovery_updates.contains(resource_id.as_str()) {
                return ResourceStatus::Updating;
            }
            stack_state
                .resources
                .get(resource_id)
                .map(|resource| resource.status)
                .unwrap_or(ResourceStatus::Pending)
        })
        .collect();

    if statuses.is_empty() {
        return Ok(StackStatus::Running);
    }

    StackState::compute_stack_status_from_resources(&statuses)
}

fn non_running_resources_for_lifecycle(stack: &Stack, stack_state: &StackState) -> Vec<String> {
    stack
        .resources()
        .filter(|(_, entry)| entry.lifecycle == ResourceLifecycle::Frozen)
        .filter_map(|(resource_id, _)| {
            let status = stack_state
                .resources
                .get(resource_id)
                .map(|resource| resource.status)
                .unwrap_or(ResourceStatus::Pending);

            (status != ResourceStatus::Running).then(|| format!("{resource_id}({status:?})"))
        })
        .collect()
}

/// Prepares the failed setup-owned resources of `stack_state` for another setup attempt
/// against the stack prepared in `runtime_metadata`.
///
/// An imported setup continues the controller states its importer registered, so every
/// failed one resumes its saved checkpoint. A direct setup resumes a failed resource only
/// when the setup stack still declares it with the config it failed with. One whose config
/// changed stays failed, so the setup executor plans its update or replaces it: resuming a
/// failed create with a new config would finish it with a mix of both. One the stack no
/// longer declares stays failed too, and the executor deletes it. Failed deletes always
/// resume, because the planner does not restart a delete that has failed.
pub fn retry_failed_setup_resources(
    stack_state: &mut StackState,
    runtime_metadata: &RuntimeMetadata,
    config: &DeploymentConfig,
) -> Result<Vec<String>> {
    if runtime_metadata.initial_setup_authority == InitialSetupAuthority::ImportedHandoff {
        return stack_state
            .retry_failed_with_lifecycle_filter(&[ResourceLifecycle::Frozen])
            .context(ErrorData::StackExecutionFailed {
                message: "Failed to retry failed setup-owned resources".to_string(),
            });
    }

    let target_stack =
        crate::helpers::injected_target_stack(runtime_metadata, config, stack_state.platform)?;
    // A replace whose delete was denied waits for this explicit retry.
    alien_infra::allow_denied_replaces_to_retry(stack_state);
    Ok(
        crate::helpers::resume_unchanged_failed_resources(
            stack_state,
            &target_stack,
            |resource| resource.lifecycle == Some(ResourceLifecycle::Frozen),
        )?
        .retried,
    )
}

/// Whether a setup run has an update to apply to a deployment, judged from the
/// status and release pointers its manager reports.
///
/// A setup run on an installed deployment re-enters `InitialSetup` and hands
/// the deployment back at `Provisioning`, where the manager applies the
/// desired release. An installed deployment that is running, or whose last
/// refresh failed, with no desired release has nothing for that handoff to
/// apply. A manager that runs only pending updates never takes it, so the
/// deployment would stay in `Provisioning` with nothing driving it.
pub fn setup_run_has_pending_update(
    status: DeploymentStatus,
    has_installed_release: bool,
    desired_release_id: Option<&str>,
) -> bool {
    let settled = matches!(
        status,
        DeploymentStatus::Running | DeploymentStatus::RefreshFailed
    );
    !(settled && has_installed_release && desired_release_id.is_none())
}

/// Handle InitialSetupFailed status - retry failed resources and transition back to InitialSetup
///
/// This step:
/// 1. Checks if retry_requested flag is set
/// 2. Retries failed Frozen resources without changing Live runtime state
/// 3. Transitions back to InitialSetup status
/// 4. Sets clear_retry_requested flag to clear the retry marker
pub async fn handle_initial_setup_failed(
    current: DeploymentState,
    target_stack: Stack,
    config: DeploymentConfig,
    client_config: alien_core::ClientConfig,
    service_provider: std::sync::Arc<dyn alien_infra::PlatformServiceProvider>,
) -> Result<DeploymentStepResult> {
    info!("Handling InitialSetupFailed status");

    // Clone current first before moving any fields
    let mut next = current.clone();

    // Check if retry was requested
    if !current.retry_requested {
        info!("No retry requested, staying in InitialSetupFailed status");
        return Ok(DeploymentStepResult {
            state: current,
            suggested_delay_ms: None,
            update_heartbeat: false,
            heartbeats: vec![],
            observed_inventory_batches: vec![],
        });
    }

    // An installed automatic grant permits retrying against a corrective release.
    // Reprepare it before resetting controllers so changed/removed resources do not
    // resume the failed release's configuration. Manual setup keeps its saved target.
    if current
        .runtime_metadata
        .as_ref()
        .is_some_and(|metadata| metadata.automatic_setup)
    {
        return crate::updating::handle_update_pending(
            current,
            target_stack,
            config,
            client_config,
            service_provider,
        )
        .await;
    }

    // A Helm install runs manual setup: its frozen resources belong to the
    // installed chart. A corrective release with the same frozen setup is
    // prepared here, as an automatic install does; the compatibility check
    // against the installed setup refuses one that changes it, and the way
    // out is `helm upgrade` to that release's chart.
    if current.platform == alien_core::Platform::Kubernetes
        && current.runtime_metadata.as_ref().is_some_and(|metadata| {
            metadata.initial_setup_authority == alien_core::InitialSetupAuthority::ImportedHandoff
        })
    {
        let mut stack_state = current.stack_state.clone().ok_or_else(|| {
            AlienError::new(ErrorData::MissingConfiguration {
                message: "Stack state required for retry".to_string(),
            })
        })?;
        let existing = current.runtime_metadata.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::MissingConfiguration {
                message: "Runtime metadata with prepared stack required for setup retry"
                    .to_string(),
            })
        })?;
        let mut metadata = crate::pending::prepare_imported_setup_retry(
            target_stack,
            &stack_state,
            &config,
            &client_config,
            existing,
        )
        .await
        .context(ErrorData::StackExecutionFailed {
            message: "The pinned release changes setup that the installed Helm chart provides. \
                      Run `helm upgrade` to the chart for that release, then retry"
                .to_string(),
        })?;
        metadata.pending_prepared_release_id = current
            .target_release
            .as_ref()
            .and_then(|release| release.release_id.clone());
        retry_failed_setup_resources(&mut stack_state, &metadata, &config)?;
        next.status = DeploymentStatus::InitialSetup;
        next.stack_state = Some(stack_state);
        next.runtime_metadata = Some(metadata);
        next.error = None;
        next.retry_requested = false;
        return Ok(DeploymentStepResult {
            state: next,
            suggested_delay_ms: None,
            update_heartbeat: false,
            heartbeats: vec![],
            observed_inventory_batches: vec![],
        });
    }

    info!("Retrying failed resources");

    let mut stack_state = current.stack_state.ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: "Stack state required for retry".to_string(),
        })
    })?;

    // A direct setup retries against the release the deployment now wants, so a
    // corrective release replaces the one whose setup failed.
    if next.runtime_metadata.as_ref().is_some_and(|metadata| {
        metadata.initial_setup_authority == alien_core::InitialSetupAuthority::DirectSetup
    }) {
        let metadata = next.runtime_metadata.as_ref().ok_or_else(|| {
            AlienError::new(ErrorData::MissingConfiguration {
                message: "Direct local setup metadata is required for retry".to_string(),
            })
        })?;
        next.runtime_metadata = Some(
            crate::pending::prepare_direct_setup_update(
                target_stack,
                &stack_state,
                &config,
                &client_config,
                metadata,
            )
            .await?,
        );
    }
    if let Some(metadata) = next.runtime_metadata.as_mut().filter(|metadata| {
        metadata.initial_setup_authority == alien_core::InitialSetupAuthority::DirectSetup
    }) {
        metadata.pending_prepared_release_id = next
            .target_release
            .as_ref()
            .and_then(|release| release.release_id.clone());
    }
    let runtime_metadata = next.runtime_metadata.as_ref().ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: "Runtime metadata with prepared stack required for setup retry".to_string(),
        })
    })?;
    let retried = retry_failed_setup_resources(&mut stack_state, runtime_metadata, &config)?;

    info!("Retried {} failed resources: {:?}", retried.len(), retried);

    // Transition back to InitialSetup to continue deployment
    next.status = DeploymentStatus::InitialSetup;
    next.stack_state = Some(stack_state);
    next.error = None;
    next.retry_requested = false; // Clear retry flag directly

    Ok(DeploymentStepResult {
        state: next,
        suggested_delay_ms: None,
        update_heartbeat: false,
        heartbeats: vec![],
        observed_inventory_batches: vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_aws_clients::iam::{
        CreateRoleResponse, CreateRoleResult, GetRoleResponse, GetRoleResult,
        ListAttachedRolePoliciesResponse, ListAttachedRolePoliciesResult, ListRolePoliciesResponse,
        ListRolePoliciesResult, MockIamApi, PolicyNames,
    };
    use alien_aws_clients::kms::{DescribeKeyResponse, KeyMetadata, MockKmsApi};
    use alien_aws_clients::lambda_microvms::{
        CreateMicrovmImageResponse, MicrovmImage, MicrovmImageVersion, MockLambdaMicrovmsApi,
    };
    use alien_aws_clients::AwsClientConfigExt as _;
    use alien_azure_clients::azure::sandbox_data_plane::{
        DiskImage, DiskImageStatus, MockSandboxDataPlaneApi,
    };
    use alien_azure_clients::AzureClientConfigExt as _;
    use alien_bindings::{BindingsProvider, BindingsProviderApi};
    use alien_core::{
        ClientConfig, EnvironmentVariablesSnapshot, Platform, ResourceRef, RuntimeMetadata,
        SetupScaffolding, StackSettings, Storage, Worker, WorkerCode,
    };
    use alien_infra::{
        DefaultPlatformServiceProvider, MockPlatformServiceProvider, StackResourceStateExt,
    };
    use std::collections::BTreeMap;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    #[test]
    fn a_registered_import_is_marked_for_selection_and_a_stored_one_is_not() {
        // Existing deployments were stored without the marker: they never select.
        let stored: RuntimeMetadata = serde_json::from_str("{}").unwrap();
        assert!(!stored.first_setup_machines_unselected);
        let marked = RuntimeMetadata {
            first_setup_machines_unselected: true,
            ..RuntimeMetadata::default()
        };
        let back: RuntimeMetadata =
            serde_json::from_value(serde_json::to_value(&marked).unwrap()).unwrap();
        assert!(back.first_setup_machines_unselected);

        // Selection runs once: the first step takes the marker, a later step never selects.
        let mut metadata = marked.clone();
        assert!(take_first_setup_selection(&mut metadata, Platform::Azure));
        assert!(!metadata.first_setup_machines_unselected);
        assert!(!take_first_setup_selection(&mut metadata, Platform::Azure));
        let mut stored = stored;
        assert!(!take_first_setup_selection(&mut stored, Platform::Azure));
        let mut other = marked.clone();
        assert!(!take_first_setup_selection(&mut other, Platform::Aws));
        let mut direct = marked;
        direct.initial_setup_authority = InitialSetupAuthority::DirectSetup;
        assert!(!take_first_setup_selection(&mut direct, Platform::Azure));
    }

    #[test]
    fn the_next_step_plans_from_the_saved_pick() {
        use alien_core::{CapacityGroup, ComputeCluster};
        let group = |machine: &str| CapacityGroup {
            group_id: "general".to_string(),
            instance_type: Some(machine.to_string()),
            profile: None,
            min_size: 1,
            max_size: 1,
            scale_policy: None,
            nested_virtualization: None,
            data_disk_gib_range: None,
        };
        let stack_with = |machine: &str| {
            Stack::new("azure".to_string())
                .add(
                    ComputeCluster::new("compute".to_string())
                        .capacity_group(group(machine))
                        .build(),
                    ResourceLifecycle::Frozen,
                )
                .build()
        };
        // What this step saves with its result is what the next step reads back.
        let mut saved = RuntimeMetadata::default();
        saved.prepared_stack = Some(stack_with("Standard_D8s_v6"));
        let next = crate::helpers::injected_target_stack(&saved, &config(), Platform::Azure)
            .expect("target stack");
        let machine = next
            .resources
            .values()
            .filter_map(|entry| entry.config.downcast_ref::<ComputeCluster>())
            .flat_map(|cluster| cluster.capacity_groups.iter())
            .map(|g| g.instance_type.clone())
            .next()
            .flatten();
        assert_eq!(machine.as_deref(), Some("Standard_D8s_v6"));
    }

    fn config() -> DeploymentConfig {
        DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(alien_core::ExternalBindings::default())
            .allow_frozen_changes(false)
            .build()
    }

    async fn setup_with_unfinished_live(status: ResourceStatus) -> DeploymentState {
        let live = Storage::new("live".to_string()).build();
        let stack = Stack::new("test".to_string())
            .add(live.clone(), ResourceLifecycle::Live)
            .build();
        let config = config();
        let executor = StackExecutor::builder(&stack, ClientConfig::Test)
            .deployment_config(&config)
            .build()
            .unwrap();
        let mut state = executor
            .step(StackState::new(Platform::Test))
            .await
            .unwrap()
            .next_state;
        assert_eq!(state.resources["live"].status, ResourceStatus::Provisioning);
        if status != ResourceStatus::Provisioning {
            for _ in 0..4 {
                state = executor.step(state).await.unwrap().next_state;
            }
            assert_eq!(state.resources["live"].status, ResourceStatus::Running);
            let resource = state.resources.get_mut("live").unwrap();
            let mut controller = resource.get_internal_controller().unwrap().unwrap();
            match status {
                ResourceStatus::Updating => controller.transition_to_update().unwrap(),
                ResourceStatus::Deleting => controller.transition_to_delete_start().unwrap(),
                _ => panic!("unsupported fixture status"),
            }
            resource.status = controller.get_status();
            resource.set_internal_controller(Some(controller)).unwrap();
        }
        assert_eq!(state.resources["live"].status, status);
        let mut target = Stack::new("test".to_string())
            .add(
                Storage::new("frozen".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        if status != ResourceStatus::Deleting {
            target
                .resources
                .insert("live".to_string(), stack.resources["live"].clone());
        }
        DeploymentState {
            status: DeploymentStatus::InitialSetup,
            platform: Platform::Test,
            current_release: None,
            target_release: None,
            stack_state: Some(state),
            error: None,
            environment_info: None,
            retry_requested: false,
            protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
            runtime_metadata: Some(RuntimeMetadata {
                prepared_stack: Some(target),
                initial_setup_authority: InitialSetupAuthority::DirectSetup,
                ..Default::default()
            }),
        }
    }

    #[tokio::test]
    async fn imported_key_health_unblocks_initial_setup_without_advancing_live_work() {
        const ARN: &str = "arn:aws:kms:us-east-1:123456789012:key/initial-setup";
        let key = alien_core::Key::new("key".to_string()).build();
        let storage = Storage::new("initial-key-dependent".to_string()).build();
        let seed_stack = Stack::new("test".to_string())
            .add(storage.clone(), ResourceLifecycle::Frozen)
            .build();
        // The test controller represents an imported Frozen resource whose runtime
        // management is unfinished, like a compute pool waiting to start its fleet.
        let mut registered = StackExecutor::builder(&seed_stack, ClientConfig::Test)
            .deployment_config(&config())
            .initial_setup_authority(InitialSetupAuthority::DirectSetup)
            .build()
            .unwrap()
            .step(StackState::new(Platform::Test))
            .await
            .unwrap()
            .next_state;
        let dependency = alien_core::ResourceRef::new(alien_core::Key::RESOURCE_TYPE, "key");
        let stack = Stack::new("test".to_string())
            .add(key, ResourceLifecycle::Frozen)
            .add_with_dependencies(storage, ResourceLifecycle::Frozen, vec![dependency.clone()])
            .add(
                Storage::new("live".to_string()).build(),
                ResourceLifecycle::Live,
            )
            .build();
        let dependent = registered
            .resources
            .get_mut("initial-key-dependent")
            .unwrap();
        dependent.dependencies = vec![dependency];
        dependent.controller_platform = Some(Platform::Aws);
        let original_dependent = dependent.clone();
        registered.platform = Platform::Aws;
        registered.resources.insert(
            "key".to_string(),
            alien_infra::ImporterRegistry::built_in()
                .run(
                    &alien_core::Key::RESOURCE_TYPE,
                    Platform::Aws,
                    serde_json::json!({"keyArn": ARN}),
                    &alien_core::import::ImportContext {
                        resource_id: "key",
                        platform: Platform::Aws,
                        region: "us-east-1",
                        stack_settings: &StackSettings::default(),
                        management_config: None,
                        resource: &stack.resources["key"],
                    },
                )
                .unwrap(),
        );
        let enabled = Arc::new(AtomicBool::new(false));
        let observed = enabled.clone();
        let mut kms = MockKmsApi::new();
        kms.expect_describe_key()
            .withf(|arn| arn == ARN)
            .returning(move |_| {
                let enabled = observed.load(Ordering::SeqCst);
                Ok(DescribeKeyResponse {
                    key_metadata: KeyMetadata {
                        arn: ARN.to_string(),
                        key_id: "initial-setup".to_string(),
                        enabled,
                        key_state: if enabled { "Enabled" } else { "Disabled" }.to_string(),
                        key_usage: "ENCRYPT_DECRYPT".to_string(),
                        key_spec: "SYMMETRIC_DEFAULT".to_string(),
                        origin: Some("AWS_KMS".to_string()),
                        deletion_date: None,
                    },
                })
            });
        let kms = Arc::new(kms);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_kms_client()
            .returning(move |_| Ok(kms.clone()));
        let provider = Arc::new(provider);
        let mut state = DeploymentState {
            status: DeploymentStatus::InitialSetup,
            platform: Platform::Aws,
            current_release: None,
            target_release: None,
            stack_state: Some(registered),
            error: None,
            environment_info: None,
            retry_requested: false,
            protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
            runtime_metadata: Some(RuntimeMetadata {
                prepared_stack: Some(stack),
                initial_setup_authority: InitialSetupAuthority::ImportedHandoff,
                ..Default::default()
            }),
        };
        for _ in 0..2 {
            state = handle_initial_setup(state, config(), aws_client_config(), provider.clone())
                .await
                .unwrap()
                .state;
            assert_eq!(state.status, DeploymentStatus::InitialSetup);
            let resources = &state.stack_state.as_ref().unwrap().resources;
            assert_eq!(
                resources["initial-key-dependent"].status,
                original_dependent.status
            );
            assert_eq!(
                resources["initial-key-dependent"].internal_state,
                original_dependent.internal_state
            );
            assert!(!resources.contains_key("live"));
        }
        enabled.store(true, Ordering::SeqCst);
        for _ in 0..4 {
            if state.status != DeploymentStatus::InitialSetup {
                break;
            }
            state = handle_initial_setup(state, config(), aws_client_config(), provider.clone())
                .await
                .unwrap()
                .state;
        }
        assert_eq!(
            state.status,
            DeploymentStatus::Provisioning,
            "{:?}",
            state.error
        );
        let resources = &state.stack_state.as_ref().unwrap().resources;
        assert_eq!(
            resources["initial-key-dependent"].status,
            ResourceStatus::Running
        );
        assert_eq!(
            resources["key"]
                .outputs
                .as_ref()
                .unwrap()
                .downcast_ref::<alien_core::KeyOutputs>()
                .unwrap()
                .available,
            Some(true)
        );
        assert!(!resources.contains_key("live"));
    }

    const BUILD_ROLE: &str = "test-agents-build";
    const BUNDLE_URI: &str = "s3://acme-artifacts/sandbox-bundle/f00dcafe/bundle.zip";

    fn live_sandbox_setup(authority: InitialSetupAuthority) -> DeploymentState {
        sandbox_setup(ResourceLifecycle::Live, authority)
    }

    fn sandbox_setup(
        lifecycle: ResourceLifecycle,
        authority: InitialSetupAuthority,
    ) -> DeploymentState {
        let sandbox = alien_core::Sandbox::new("agents".to_string())
            .code(alien_core::SandboxCode::Image {
                image: BUNDLE_URI.to_string(),
                bundled_from: None,
            })
            .egress(alien_core::SandboxEgress::Allow)
            .lifecycle(alien_core::SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .preview_ports(vec![8080])
            .build();
        let stack = Stack::new("test".to_string())
            .add(sandbox, lifecycle)
            .build();
        DeploymentState {
            status: DeploymentStatus::InitialSetup,
            platform: Platform::Aws,
            current_release: None,
            target_release: None,
            stack_state: Some(StackState::with_resource_prefix(
                Platform::Aws,
                "test".to_string(),
            )),
            error: None,
            environment_info: None,
            retry_requested: false,
            protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
            runtime_metadata: Some(RuntimeMetadata {
                prepared_stack: Some(stack),
                initial_setup_authority: authority,
                ..Default::default()
            }),
        }
    }

    fn aws_client_config() -> ClientConfig {
        ClientConfig::Aws(Box::new(alien_aws_clients::AwsClientConfig::mock()))
    }

    fn with_iam(iam: MockIamApi) -> Arc<MockPlatformServiceProvider> {
        let iam = Arc::new(iam);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(iam.clone()));
        Arc::new(provider)
    }

    fn created_role() -> alien_aws_clients::iam::Role {
        let trust = serde_json::json!({
            "Version": "2012-10-17",
            "Statement": [{
                "Effect": "Allow",
                "Principal": { "Service": "lambda.amazonaws.com" },
                "Action": "sts:AssumeRole",
                "Condition": { "StringEquals": { "aws:SourceAccount": "123456789012" } }
            }]
        });
        alien_aws_clients::iam::Role {
            path: "/".to_string(),
            role_name: BUILD_ROLE.to_string(),
            role_id: "AROAEXAMPLE".to_string(),
            arn: format!("arn:aws:iam::123456789012:role/{BUILD_ROLE}"),
            create_date: "2026-09-23T00:00:00Z".to_string(),
            assume_role_policy_document: Some(trust.to_string()),
            description: None,
            max_session_duration: None,
            permissions_boundary: None,
            tags: Some(alien_aws_clients::iam::Tags {
                member: alien_core::setup_resource_tags("test", "agents", "sandbox")
                    .into_iter()
                    .map(|(key, value)| alien_aws_clients::iam::Tag { key, value })
                    .collect(),
            }),
            role_last_used: None,
        }
    }

    /// The build role as this step created it, before or after its policy landed.
    fn present_role() -> MockIamApi {
        let mut present = MockIamApi::new();
        present.expect_get_role().returning(|_| {
            Ok(GetRoleResponse {
                get_role_result: GetRoleResult {
                    role: created_role(),
                },
            })
        });
        present.expect_list_role_policies().returning(|_| {
            Ok(ListRolePoliciesResponse {
                list_role_policies_result: ListRolePoliciesResult {
                    policy_names: None,
                    is_truncated: Some(false),
                    marker: None,
                },
            })
        });
        present.expect_list_attached_role_policies().returning(|_| {
            Ok(ListAttachedRolePoliciesResponse {
                list_attached_role_policies_result: ListAttachedRolePoliciesResult {
                    attached_policies: None,
                    is_truncated: Some(false),
                    marker: None,
                },
            })
        });
        present.expect_get_role_policy().returning(|_, policy| {
            Err(alien_error::AlienError::new(
                alien_aws_clients::ErrorData::RemoteResourceNotFound {
                    resource_type: "IAM Resource".to_string(),
                    resource_name: policy.to_string(),
                },
            ))
        });
        present
            .expect_put_role_policy()
            .withf(|role, policy, _| role == BUILD_ROLE && policy == "sandbox-image-build")
            .times(1)
            .returning(|_, _, _| Ok(()));
        present
    }

    /// The build role as a finished setup left it: its policy already reads back as setup's.
    fn ready_role() -> MockIamApi {
        let policy = serde_json::to_value(
            alien_core::sandbox_build_role::SandboxBuildRole::builder()
                .sandbox_id("agents")
                .partition("aws")
                .account_id("123456789012")
                .region("us-east-1")
                .bundle_uri(BUNDLE_URI)
                .runtime_built(true)
                .build()
                .policy()
                .unwrap(),
        )
        .unwrap();
        let mut ready = MockIamApi::new();
        ready.expect_get_role().returning(|_| {
            Ok(GetRoleResponse {
                get_role_result: GetRoleResult {
                    role: created_role(),
                },
            })
        });
        ready.expect_list_role_policies().returning(|_| {
            Ok(ListRolePoliciesResponse {
                list_role_policies_result: ListRolePoliciesResult {
                    policy_names: Some(PolicyNames {
                        member: vec!["sandbox-image-build".to_string()],
                    }),
                    is_truncated: Some(false),
                    marker: None,
                },
            })
        });
        ready.expect_list_attached_role_policies().returning(|_| {
            Ok(ListAttachedRolePoliciesResponse {
                list_attached_role_policies_result: ListAttachedRolePoliciesResult {
                    attached_policies: None,
                    is_truncated: Some(false),
                    marker: None,
                },
            })
        });
        ready.expect_get_role_policy().returning(move |role, name| {
            Ok(alien_aws_clients::iam::GetRolePolicyResponse {
                get_role_policy_result: alien_aws_clients::iam::GetRolePolicyResult {
                    role_name: role.to_string(),
                    policy_name: name.to_string(),
                    policy_document: policy.to_string(),
                },
            })
        });
        ready.expect_put_role_policy().never();
        ready
    }

    /// A Live sandbox is the only resource, so Frozen setup is finished at once; the build
    /// role is what holds the handoff until it exists and carries its policy.
    #[tokio::test]
    async fn direct_setup_hands_off_only_once_the_build_role_is_ready() {
        let mut absent = MockIamApi::new();
        absent.expect_get_role().times(1).returning(|name| {
            Err(alien_error::AlienError::new(
                alien_aws_clients::ErrorData::RemoteResourceNotFound {
                    resource_type: "IAM Resource".to_string(),
                    resource_name: name.to_string(),
                },
            ))
        });
        absent
            .expect_create_role()
            .withf(|request| request.role_name == BUILD_ROLE)
            .times(1)
            .returning(|_| {
                Ok(CreateRoleResponse {
                    create_role_result: CreateRoleResult {
                        role: created_role(),
                    },
                })
            });
        let first = handle_initial_setup(
            live_sandbox_setup(InitialSetupAuthority::DirectSetup),
            config(),
            aws_client_config(),
            with_iam(absent),
        )
        .await
        .unwrap();
        assert_eq!(first.state.status, DeploymentStatus::InitialSetup);
        assert_eq!(first.suggested_delay_ms, Some(SCAFFOLDING_POLL_DELAY_MS));
        let recorded = BTreeMap::from([(
            "agents".to_string(),
            SetupScaffolding::AwsSandbox {
                build_role_name: BUILD_ROLE.to_string(),
                egress: None,
                image_arn: None,
            },
        )]);
        assert_eq!(
            first
                .state
                .runtime_metadata
                .as_ref()
                .unwrap()
                .setup_scaffolding,
            recorded
        );

        assert!(
            !first
                .state
                .stack_state
                .as_ref()
                .unwrap()
                .resources
                .contains_key("agents"),
            "no controller state before its build role is ready"
        );

        let second = handle_initial_setup(
            first.state,
            config(),
            aws_client_config(),
            with_iam(present_role()),
        )
        .await
        .unwrap();
        assert_eq!(
            second.state.status,
            DeploymentStatus::InitialSetup,
            "the pass that applies the build policy does not also hand off"
        );

        let third = handle_initial_setup(
            second.state,
            config(),
            aws_client_config(),
            with_iam(ready_role()),
        )
        .await
        .unwrap();
        assert_eq!(third.state.status, DeploymentStatus::Provisioning);
        let seeded = &third.state.stack_state.as_ref().unwrap().resources["agents"];
        assert_eq!(seeded.status, ResourceStatus::Provisioning);
        let controller = seeded.internal_state.as_ref().unwrap();
        assert_eq!(controller["state"], "creatingImage");
        assert_eq!(
            controller["buildRoleArn"],
            format!("arn:aws:iam::123456789012:role/{BUILD_ROLE}")
        );
        assert_eq!(controller["bundleUri"], BUNDLE_URI);
        assert_eq!(controller["allowEgress"], true);
        assert_eq!(controller["previewPorts"], serde_json::json!([8080]));
        assert_eq!(
            third.state.runtime_metadata.unwrap().setup_scaffolding,
            recorded
        );
    }

    /// A role the step refuses to adopt must stop setup, not be read as done: handing off would
    /// let the controller pass that role to a build running a customer's Dockerfile.
    #[tokio::test]
    async fn a_refused_build_role_stops_setup_instead_of_handing_off() {
        let mut foreign = MockIamApi::new();
        foreign.expect_get_role().returning(|_| {
            Ok(GetRoleResponse {
                get_role_result: GetRoleResult {
                    role: created_role(),
                },
            })
        });
        foreign.expect_list_role_policies().returning(|_| {
            Ok(ListRolePoliciesResponse {
                list_role_policies_result: ListRolePoliciesResult {
                    policy_names: Some(PolicyNames {
                        member: vec!["admin".to_string()],
                    }),
                    is_truncated: Some(false),
                    marker: None,
                },
            })
        });
        foreign.expect_list_attached_role_policies().returning(|_| {
            Ok(ListAttachedRolePoliciesResponse {
                list_attached_role_policies_result: ListAttachedRolePoliciesResult {
                    attached_policies: None,
                    is_truncated: Some(false),
                    marker: None,
                },
            })
        });
        foreign.expect_put_role_policy().never();

        let result = handle_initial_setup(
            live_sandbox_setup(InitialSetupAuthority::DirectSetup),
            config(),
            aws_client_config(),
            with_iam(foreign),
        )
        .await
        .expect("a refusal is a failed setup, not a lost step");
        assert_eq!(
            result.state.status,
            DeploymentStatus::InitialSetupFailed,
            "a refused role must not let setup reach Provisioning"
        );
        let error = result.state.error.expect("the refusal is recorded");
        assert!(
            format!("{error:?}").contains("SETUP_SCAFFOLDING_NOT_ADOPTABLE"),
            "the refusal surfaces as itself: {error:?}"
        );
    }

    /// One step creates the first sandbox's build role and is then refused the second's. The
    /// created role must stay in the persisted record, or nothing owns it until a teardown
    /// happens to recover it.
    #[tokio::test]
    async fn a_refused_step_keeps_what_it_created_in_the_record() {
        let second = alien_core::Sandbox::new("zeta".to_string())
            .code(alien_core::SandboxCode::Image {
                image: BUNDLE_URI.to_string(),
                bundled_from: None,
            })
            .egress(alien_core::SandboxEgress::Allow)
            .lifecycle(alien_core::SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        let mut state = live_sandbox_setup(InitialSetupAuthority::DirectSetup);
        let metadata = state.runtime_metadata.as_mut().unwrap();
        let stack = metadata.prepared_stack.take().unwrap();
        metadata.prepared_stack = Some(
            Stack::new("test".to_string())
                .add(
                    stack.resources["agents"]
                        .config
                        .downcast_ref::<alien_core::Sandbox>()
                        .unwrap()
                        .clone(),
                    ResourceLifecycle::Live,
                )
                .add(second, ResourceLifecycle::Live)
                .build(),
        );

        let mut iam = MockIamApi::new();
        iam.expect_get_role().returning(|name| {
            if name == BUILD_ROLE {
                return Err(alien_error::AlienError::new(
                    alien_aws_clients::ErrorData::RemoteResourceNotFound {
                        resource_type: "IAM Resource".to_string(),
                        resource_name: name.to_string(),
                    },
                ));
            }
            // Someone else's role under the second sandbox's name: its ARN is not that name's.
            Ok(GetRoleResponse {
                get_role_result: GetRoleResult {
                    role: created_role(),
                },
            })
        });
        iam.expect_create_role()
            .withf(|request| request.role_name == BUILD_ROLE)
            .times(1)
            .returning(|_| {
                Ok(CreateRoleResponse {
                    create_role_result: CreateRoleResult {
                        role: created_role(),
                    },
                })
            });
        iam.expect_list_role_policies().returning(|_| {
            Ok(ListRolePoliciesResponse {
                list_role_policies_result: ListRolePoliciesResult {
                    policy_names: None,
                    is_truncated: Some(false),
                    marker: None,
                },
            })
        });
        iam.expect_list_attached_role_policies().returning(|_| {
            Ok(ListAttachedRolePoliciesResponse {
                list_attached_role_policies_result: ListAttachedRolePoliciesResult {
                    attached_policies: None,
                    is_truncated: Some(false),
                    marker: None,
                },
            })
        });

        let result = handle_initial_setup(state, config(), aws_client_config(), with_iam(iam))
            .await
            .expect("a refusal is a failed setup, not a lost step");

        assert_eq!(result.state.status, DeploymentStatus::InitialSetupFailed);
        assert!(
            format!("{:?}", result.state.error).contains("SETUP_SCAFFOLDING_NOT_ADOPTABLE"),
            "{:?}",
            result.state.error
        );
        assert_eq!(
            result.state.runtime_metadata.unwrap().setup_scaffolding,
            BTreeMap::from([(
                "agents".to_string(),
                SetupScaffolding::AwsSandbox {
                    build_role_name: BUILD_ROLE.to_string(),
                    egress: None,
                    image_arn: None,
                },
            )]),
        );
    }

    /// Scaffolding creates the build role, then the Frozen step fails on unreadable state. The
    /// role must stay recorded, or nothing owns it.
    #[tokio::test]
    async fn a_failed_frozen_step_keeps_the_scaffolding_it_follows() {
        let mut state = live_sandbox_setup(InitialSetupAuthority::DirectSetup);
        let mut unreadable = alien_core::StackResourceState::new_pending(
            "storage".to_string(),
            alien_core::Resource::new(Storage::new("store".to_string()).build()),
            Some(ResourceLifecycle::Frozen),
            vec![],
        );
        unreadable.internal_state = Some(serde_json::json!({}));
        state
            .stack_state
            .as_mut()
            .unwrap()
            .resources
            .insert("store".to_string(), unreadable);

        let mut absent = MockIamApi::new();
        absent.expect_get_role().returning(|name| {
            Err(alien_error::AlienError::new(
                alien_aws_clients::ErrorData::RemoteResourceNotFound {
                    resource_type: "IAM Resource".to_string(),
                    resource_name: name.to_string(),
                },
            ))
        });
        absent
            .expect_create_role()
            .withf(|request| request.role_name == BUILD_ROLE)
            .times(1)
            .returning(|_| {
                Ok(CreateRoleResponse {
                    create_role_result: CreateRoleResult {
                        role: created_role(),
                    },
                })
            });

        let result = handle_initial_setup(state, config(), aws_client_config(), with_iam(absent))
            .await
            .expect("a failed step is a failed setup, not a lost step");

        assert_eq!(result.state.status, DeploymentStatus::InitialSetupFailed);
        assert!(
            format!("{:?}", result.state.error).contains("Failed to execute deployment step"),
            "{:?}",
            result.state.error
        );
        assert_eq!(
            result.state.runtime_metadata.unwrap().setup_scaffolding,
            BTreeMap::from([(
                "agents".to_string(),
                SetupScaffolding::AwsSandbox {
                    build_role_name: BUILD_ROLE.to_string(),
                    egress: None,
                    image_arn: None,
                },
            )]),
        );
    }

    /// An imported setup's template already made the role; a provider with no expectations
    /// panics on any cloud call.
    #[tokio::test]
    async fn imported_setup_creates_no_scaffolding() {
        let result = handle_initial_setup(
            live_sandbox_setup(InitialSetupAuthority::ImportedHandoff),
            config(),
            aws_client_config(),
            Arc::new(MockPlatformServiceProvider::new()),
        )
        .await
        .unwrap();
        assert_eq!(result.state.status, DeploymentStatus::Provisioning);
        assert!(result
            .state
            .runtime_metadata
            .unwrap()
            .setup_scaffolding
            .is_empty());
    }

    const IMAGE_ARN: &str = "arn:aws:lambda:us-east-1:123456789012:microvm-image:test-agents";

    /// A template's setup built the Frozen image and registered it; handing off makes no cloud
    /// call, and a provider with no expectations panics on any.
    #[tokio::test]
    async fn imported_setup_neither_scaffolds_nor_builds_a_frozen_sandbox() {
        let mut deployment = sandbox_setup(
            ResourceLifecycle::Frozen,
            InitialSetupAuthority::ImportedHandoff,
        );
        let stack = deployment
            .runtime_metadata
            .as_ref()
            .unwrap()
            .prepared_stack
            .clone()
            .unwrap();
        let mut registered = alien_infra::ImporterRegistry::built_in()
            .run(
                &alien_core::Sandbox::RESOURCE_TYPE,
                Platform::Aws,
                serde_json::json!({
                    "imageIdentifier": IMAGE_ARN,
                    "imageArn": IMAGE_ARN,
                    "imageVersion": "1.0",
                    "allowEgress": true,
                    "previewPorts": [8080],
                }),
                &alien_core::import::ImportContext {
                    resource_id: "agents",
                    platform: Platform::Aws,
                    region: "us-east-1",
                    stack_settings: &StackSettings::default(),
                    management_config: None,
                    resource: &stack.resources["agents"],
                },
            )
            .unwrap();
        registered.controller_platform = Some(Platform::Aws);
        let before = serde_json::to_value(&registered).unwrap();
        deployment
            .stack_state
            .as_mut()
            .unwrap()
            .resources
            .insert("agents".to_string(), registered);

        let result = handle_initial_setup(
            deployment,
            config(),
            aws_client_config(),
            Arc::new(MockPlatformServiceProvider::new()),
        )
        .await
        .unwrap();

        assert_eq!(result.state.status, DeploymentStatus::Provisioning);
        assert!(result
            .state
            .runtime_metadata
            .unwrap()
            .setup_scaffolding
            .is_empty());
        assert_eq!(
            serde_json::to_value(&result.state.stack_state.unwrap().resources["agents"]).unwrap(),
            before,
            "the registered image is taken as it is"
        );
    }

    /// An imported Azure sandbox naming a registry image is built during setup, so the handoff
    /// only reaches Provisioning, where linked workloads deploy, with its binding published.
    #[tokio::test]
    async fn imported_setup_builds_an_azure_registry_image_before_handing_off() {
        const PYTHON: &str = "docker.io/library/python:3.14-slim";

        let sandbox = alien_core::Sandbox::new("agents".to_string())
            .code(alien_core::SandboxCode::Image {
                image: PYTHON.to_string(),
                bundled_from: None,
            })
            .egress(alien_core::SandboxEgress::Allow)
            .lifecycle(alien_core::SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        let stack = Stack::new("test".to_string())
            .add(sandbox, ResourceLifecycle::Frozen)
            .build();
        let mut registered = alien_infra::ImporterRegistry::built_in()
            .run(
                &alien_core::Sandbox::RESOURCE_TYPE,
                Platform::Azure,
                serde_json::json!({
                    "sandboxGroup": "test-agents",
                    "region": "westus2",
                    "resourceGroup": "rg",
                }),
                &alien_core::import::ImportContext {
                    resource_id: "agents",
                    platform: Platform::Azure,
                    region: "westus2",
                    stack_settings: &StackSettings::default(),
                    management_config: None,
                    resource: &stack.resources["agents"],
                },
            )
            .unwrap();
        registered.controller_platform = Some(Platform::Azure);
        let mut stack_state = StackState::with_resource_prefix(Platform::Azure, "test".to_string());
        stack_state
            .resources
            .insert("agents".to_string(), registered);
        let mut state = DeploymentState {
            status: DeploymentStatus::InitialSetup,
            platform: Platform::Azure,
            current_release: None,
            target_release: None,
            stack_state: Some(stack_state),
            error: None,
            environment_info: None,
            retry_requested: false,
            protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
            runtime_metadata: Some(RuntimeMetadata {
                prepared_stack: Some(stack),
                initial_setup_authority: InitialSetupAuthority::ImportedHandoff,
                ..Default::default()
            }),
        };

        let mut client = MockSandboxDataPlaneApi::new();
        client
            .expect_list_disk_images()
            .returning(|_| Ok(Vec::new()));
        client
            .expect_create_disk_image()
            .withf(|group, request| group == "test-agents" && request.base == PYTHON)
            .times(1)
            .returning(|_, request| {
                Ok(DiskImage {
                    id: "img-1".to_string(),
                    labels: request.labels,
                    status: Some(DiskImageStatus {
                        state: Some("Ready".to_string()),
                        error_message: None,
                    }),
                })
            });
        let client: Arc<dyn alien_azure_clients::azure::sandbox_data_plane::SandboxDataPlaneApi> =
            Arc::new(client);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_azure_sandbox_data_plane_client()
            .returning(move |_, _, _| Ok(client.clone()));
        let provider = Arc::new(provider);

        for _ in 0..6 {
            if state.status != DeploymentStatus::InitialSetup {
                break;
            }
            state = handle_initial_setup(
                state,
                config(),
                ClientConfig::Azure(Box::new(alien_azure_clients::AzureClientConfig::mock())),
                provider.clone(),
            )
            .await
            .unwrap()
            .state;
        }

        assert_eq!(
            state.status,
            DeploymentStatus::Provisioning,
            "{:?}",
            state.error
        );
        let sandbox = &state.stack_state.unwrap().resources["agents"];
        assert_eq!(sandbox.status, ResourceStatus::Running);
        let binding = sandbox
            .get_internal_controller()
            .unwrap()
            .expect("a sandbox has controller state")
            .get_binding_params()
            .unwrap()
            .expect("the built image is published before the handoff");
        assert_eq!(binding["diskImage"], PYTHON);
    }

    /// The binding a linked workload is handed, from the controller state as persisted.
    fn published_binding(sandbox: &alien_core::StackResourceState) -> serde_json::Value {
        sandbox
            .get_internal_controller()
            .unwrap()
            .expect("a sandbox has controller state")
            .get_binding_params()
            .unwrap()
            .expect("a sandbox with an ACTIVE image publishes a binding")
    }

    async fn load_binding(binding: &serde_json::Value) -> std::result::Result<(), String> {
        let env = std::collections::HashMap::from([
            (
                alien_core::ENV_ALIEN_DEPLOYMENT_TYPE.to_string(),
                Platform::Aws.as_str().to_string(),
            ),
            ("AWS_REGION".to_string(), "us-east-1".to_string()),
            ("AWS_ACCOUNT_ID".to_string(), "123456789012".to_string()),
            ("AWS_ACCESS_KEY_ID".to_string(), "test".to_string()),
            ("AWS_SECRET_ACCESS_KEY".to_string(), "test".to_string()),
            ("ALIEN_AGENTS_BINDING".to_string(), binding.to_string()),
        ]);
        BindingsProvider::from_env(env)
            .await
            .map_err(|error| error.to_string())?
            .load_sandbox("agents")
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn building_microvms() -> Arc<MockPlatformServiceProvider> {
        let built = Arc::new(std::sync::Mutex::new(false));
        let probe = built.clone();
        let mut microvms = MockLambdaMicrovmsApi::new();
        microvms.expect_get_microvm_image().returning(move |_| {
            if !*probe.lock().unwrap() {
                return Err(alien_error::AlienError::new(
                    alien_aws_clients::ErrorData::RemoteResourceNotFound {
                        resource_type: "Microvm".to_string(),
                        resource_name: "test-agents".to_string(),
                    },
                ));
            }
            Ok(MicrovmImage {
                description: None,
                image_identifier: None,
                image_arn: Some(IMAGE_ARN.to_string()),
                image_version: Some("1.0".to_string()),
                state: Some("CREATED".to_string()),
            })
        });
        microvms
            .expect_create_microvm_image()
            .withf(|request| {
                request.build_role_arn == format!("arn:aws:iam::123456789012:role/{BUILD_ROLE}")
                    && request.code_artifact.uri == BUNDLE_URI
            })
            .times(1)
            .returning(move |_| {
                *built.lock().unwrap() = true;
                Ok(CreateMicrovmImageResponse {
                    image_arn: Some(IMAGE_ARN.to_string()),
                    name: Some("test-agents".to_string()),
                    state: Some("CREATING".to_string()),
                    image_version: Some("1.0".to_string()),
                })
            });
        microvms
            .expect_get_microvm_image_version()
            .returning(|_, _| {
                Ok(MicrovmImageVersion {
                    image_arn: Some(IMAGE_ARN.to_string()),
                    image_version: Some("1.0".to_string()),
                    state: Some("SUCCESSFUL".to_string()),
                    status: Some("ACTIVE".to_string()),
                    state_reason: None,
                })
            });
        let microvms = Arc::new(microvms);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_microvms_client()
            .returning(move |_| Ok(microvms.clone()));
        Arc::new(provider)
    }

    /// Runtime provisioning continues from the seed rather than from a controller's defaults,
    /// which on this path would publish a binding with no connector and no open egress.
    #[tokio::test]
    async fn a_directly_set_up_sandbox_provisions_to_a_binding_the_runtime_loads() {
        let mut deployment = live_sandbox_setup(InitialSetupAuthority::DirectSetup);
        deployment
            .runtime_metadata
            .as_mut()
            .unwrap()
            .setup_scaffolding = BTreeMap::from([(
            "agents".to_string(),
            SetupScaffolding::AwsSandbox {
                build_role_name: BUILD_ROLE.to_string(),
                egress: None,
                image_arn: None,
            },
        )]);
        let mut state = handle_initial_setup(
            deployment,
            config(),
            aws_client_config(),
            with_iam(ready_role()),
        )
        .await
        .unwrap()
        .state;
        assert_eq!(state.status, DeploymentStatus::Provisioning);

        let provider = building_microvms();
        for _ in 0..20 {
            if state.status != DeploymentStatus::Provisioning {
                break;
            }
            state = crate::provisioning::handle_provisioning(
                state,
                config(),
                aws_client_config(),
                provider.clone(),
            )
            .await
            .unwrap()
            .state;
        }
        assert_eq!(state.status, DeploymentStatus::Running);

        let sandbox = &state.stack_state.as_ref().unwrap().resources["agents"];
        assert_eq!(sandbox.status, ResourceStatus::Running);
        let binding = &published_binding(sandbox);
        load_binding(binding)
            .await
            .unwrap_or_else(|error| panic!("the binding must load: {error}\n{binding}"));
        assert_eq!(binding["allowEgress"], true);
        assert_eq!(binding["previewPorts"], serde_json::json!([8080]));
    }

    /// A sandbox as a direct deploy left it before setup seeded one: serving, but with none of
    /// the registration's egress or preview facts.
    async fn with_serving_sandbox(mut deployment: DeploymentState) -> DeploymentState {
        let stack = deployment
            .runtime_metadata
            .as_ref()
            .unwrap()
            .prepared_stack
            .clone()
            .unwrap();
        let mut serving = alien_infra::ImporterRegistry::built_in()
            .run(
                &alien_core::Sandbox::RESOURCE_TYPE,
                Platform::Aws,
                serde_json::json!({
                    "imageIdentifier": IMAGE_ARN,
                    "imageArn": IMAGE_ARN,
                    "imageVersion": "1.0",
                }),
                &alien_core::import::ImportContext {
                    resource_id: "agents",
                    platform: Platform::Aws,
                    region: "us-east-1",
                    stack_settings: &StackSettings::default(),
                    management_config: None,
                    resource: &stack.resources["agents"],
                },
            )
            .unwrap();
        // This fixture represents persisted state from the earlier direct-deploy
        // path, which marked the image Ready despite missing registration facts.
        // Set and assert that historical serving state explicitly so changes to
        // fresh imports cannot weaken the precondition this regression exercises.
        serving.internal_state.as_mut().unwrap()["state"] = serde_json::json!("ready");
        serving.status = ResourceStatus::Running;
        serving.controller_platform = Some(Platform::Aws);
        assert_eq!(
            serving
                .get_internal_controller()
                .unwrap()
                .unwrap()
                .get_status(),
            ResourceStatus::Running,
            "the regression must start with an already serving sandbox"
        );
        assert!(
            load_binding(&published_binding(&serving)).await.is_err(),
            "the fixture must start from the binding the runtime refuses"
        );
        deployment
            .stack_state
            .as_mut()
            .unwrap()
            .resources
            .insert("agents".to_string(), serving);
        deployment
            .runtime_metadata
            .as_mut()
            .unwrap()
            .setup_scaffolding = BTreeMap::from([(
            "agents".to_string(),
            SetupScaffolding::AwsSandbox {
                build_role_name: BUILD_ROLE.to_string(),
                egress: None,
                image_arn: None,
            },
        )]);
        deployment
    }

    /// Setup runs again on a refresh. Registering the sandbox afresh would reset it to its create
    /// state and withdraw the binding of an image that is serving.
    #[tokio::test]
    async fn a_second_setup_pass_keeps_a_serving_sandbox_and_corrects_its_facts() {
        let result = handle_initial_setup(
            with_serving_sandbox(live_sandbox_setup(InitialSetupAuthority::DirectSetup)).await,
            config(),
            aws_client_config(),
            with_iam(ready_role()),
        )
        .await
        .unwrap();

        assert_eq!(result.state.status, DeploymentStatus::Provisioning);
        let sandbox = &result.state.stack_state.as_ref().unwrap().resources["agents"];
        assert_eq!(sandbox.status, ResourceStatus::Running);
        let controller = sandbox.internal_state.as_ref().unwrap();
        assert_eq!(controller["state"], "ready");
        assert_eq!(controller["imageArn"], IMAGE_ARN);
        assert_eq!(controller["activeVersion"], "1.0");
        assert_eq!(controller["allowEgress"], true);
        assert_eq!(controller["previewPorts"], serde_json::json!([8080]));
        let binding = &published_binding(sandbox);
        load_binding(binding)
            .await
            .unwrap_or_else(|error| panic!("the corrected binding must load: {error}\n{binding}"));
        assert_eq!(binding["imageVersion"], "1.0");
    }

    /// The fixture is the complete state and binding emitted by v3.3.34's real
    /// direct-setup/provisioning test at bec39e61d, using its public fake provider.
    #[tokio::test]
    async fn released_serving_legacy_state_survives_a_second_setup_pass_unchanged() {
        let captured: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/aws-serving-allow-3.3.34.json"
        ))
        .unwrap();
        let serving: alien_core::StackResourceState =
            serde_json::from_value(captured["state"].clone()).unwrap();
        assert_eq!(serving.status, ResourceStatus::Running);
        assert!(serving.progress.is_none());
        assert!(serving.display_name.is_none());
        assert!(serving.description.is_none());
        assert!(serde_json::to_value(&serving)
            .unwrap()
            .get("progress")
            .is_none());
        assert_eq!(published_binding(&serving), captured["binding"]);
        let mut deployment = live_sandbox_setup(InitialSetupAuthority::DirectSetup);
        deployment
            .stack_state
            .as_mut()
            .unwrap()
            .resources
            .insert("agents".into(), serving);
        deployment
            .runtime_metadata
            .as_mut()
            .unwrap()
            .setup_scaffolding = BTreeMap::from([(
            "agents".into(),
            SetupScaffolding::AwsSandbox {
                build_role_name: BUILD_ROLE.into(),
                egress: None,
                image_arn: None,
            },
        )]);
        let result = handle_initial_setup(
            deployment,
            config(),
            aws_client_config(),
            with_iam(ready_role()),
        )
        .await
        .unwrap();
        assert_eq!(result.state.status, DeploymentStatus::Provisioning);
        let sandbox = &result.state.stack_state.as_ref().unwrap().resources["agents"];
        assert_eq!(sandbox.status, ResourceStatus::Running);
        let controller = sandbox.internal_state.as_ref().unwrap();
        assert_eq!(controller["state"], "ready");
        assert!(controller["egressPublicKey"].is_null());
        assert_eq!(
            published_binding(sandbox),
            captured["binding"],
            "setup must not change a serving legacy binding"
        );
        load_binding(&captured["binding"]).await.unwrap();
    }

    #[test]
    fn only_explicit_internet_imports_wait_for_gateway_initialization() {
        let captured: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/aws-serving-allow-3.3.34.json"
        ))
        .unwrap();
        let registry = alien_infra::ImporterRegistry::built_in();
        for declaration in [
            serde_json::json!({"mode": "allow"}),
            serde_json::json!({"mode": "deny"}),
            serde_json::json!({"mode": "allowDomains", "domains": ["example.com"]}),
            serde_json::json!("none"),
            serde_json::json!("internet"),
        ] {
            for allow_egress in [false, true] {
                for lifecycle in [ResourceLifecycle::Live, ResourceLifecycle::Frozen] {
                    let mut deployment =
                        sandbox_setup(lifecycle, InitialSetupAuthority::DirectSetup);
                    let stack = deployment
                        .runtime_metadata
                        .as_mut()
                        .unwrap()
                        .prepared_stack
                        .as_mut()
                        .unwrap();
                    stack
                        .resources
                        .get_mut("agents")
                        .unwrap()
                        .config
                        .downcast_mut::<alien_core::Sandbox>()
                        .unwrap()
                        .egress = serde_json::from_value(declaration.clone()).unwrap();
                    let settings = StackSettings::default();
                    let ctx = alien_core::import::ImportContext {
                        resource_id: "agents",
                        platform: Platform::Aws,
                        region: "us-east-1",
                        stack_settings: &settings,
                        management_config: None,
                        resource: &stack.resources["agents"],
                    };
                    let imported = registry.run(
                        &alien_core::Sandbox::RESOURCE_TYPE, Platform::Aws,
                        serde_json::json!({"imageIdentifier": IMAGE_ARN, "imageArn": IMAGE_ARN,
                            "imageVersion": "1.0", "allowEgress": allow_egress, "previewPorts": [8080]}), &ctx,
                    ).unwrap();
                    let merged = registry
                        .merge_reimport(
                            &alien_core::Sandbox::RESOURCE_TYPE,
                            Platform::Aws,
                            serde_json::from_value(captured["state"].clone()).unwrap(),
                            imported.clone(),
                            &ctx,
                        )
                        .unwrap();
                    let internet = declaration == serde_json::json!("internet");
                    for state in [&imported, &merged] {
                        assert_eq!(state.status,
                            if internet { ResourceStatus::Provisioning } else { ResourceStatus::Running },
                            "declaration={declaration}, allowEgress={allow_egress}, lifecycle={lifecycle:?}");
                        assert_eq!(
                            state.internal_state.as_ref().unwrap()["state"],
                            if internet {
                                "initializingEgressKey"
                            } else {
                                "ready"
                            }
                        );
                        assert!(state.internal_state.as_ref().unwrap()["egressPublicKey"].is_null());
                    }
                    if declaration == serde_json::json!({"mode": "allow"}) && allow_egress {
                        assert_eq!(
                            published_binding(&merged),
                            captured["binding"],
                            "both Live and Frozen reimports preserve the released legacy binding"
                        );
                    }
                }
            }
        }
    }

    /// Corrupt runtime state must stop setup before handoff and retain the verified scaffolding.
    #[tokio::test]
    async fn corrupt_runtime_state_stops_setup_before_handoff() {
        let mut deployment =
            with_serving_sandbox(live_sandbox_setup(InitialSetupAuthority::DirectSetup)).await;
        let sandbox = deployment
            .stack_state
            .as_mut()
            .unwrap()
            .resources
            .get_mut("agents")
            .unwrap();
        sandbox.internal_state.as_mut().unwrap()["state"] = serde_json::json!("noSuchState");

        let result = handle_initial_setup(
            deployment,
            config(),
            aws_client_config(),
            with_iam(ready_role()),
        )
        .await
        .expect("invalid runtime state is a failed setup, not a lost step");
        assert_eq!(
            result.state.status,
            DeploymentStatus::InitialSetupFailed,
            "setup must not hand off an unseeded sandbox"
        );
        assert!(
            format!("{:?}", result.state.error).contains("noSuchState"),
            "the invalid controller state surfaces: {:?}",
            result.state.error
        );
        assert_eq!(
            result.state.runtime_metadata.unwrap().setup_scaffolding["agents"],
            SetupScaffolding::AwsSandbox {
                build_role_name: BUILD_ROLE.to_string(),
                egress: None,
                image_arn: None,
            },
            "the build role this step verified stays recorded"
        );
    }

    /// The build role and the MicroVM image as AWS holds them, and every mutating call in order.
    #[derive(Default)]
    struct FakeAws {
        role: bool,
        policy: Option<String>,
        image: bool,
        /// The newest version a create or roll minted.
        version: Option<String>,
        building_polls: u32,
        log: Vec<String>,
    }

    fn not_found(name: &str) -> alien_error::AlienError<alien_aws_clients::ErrorData> {
        alien_error::AlienError::new(alien_aws_clients::ErrorData::RemoteResourceNotFound {
            resource_type: "test".to_string(),
            resource_name: name.to_string(),
        })
    }

    /// IAM and MicroVMs over one [`FakeAws`]. A MicroVMs client may be fetched only once
    /// `microvms` is set, so a build that starts early fails the test.
    fn fake_aws(
        cloud: &Arc<std::sync::Mutex<FakeAws>>,
        microvms: bool,
    ) -> Arc<MockPlatformServiceProvider> {
        let mut iam = MockIamApi::new();
        let c = cloud.clone();
        iam.expect_get_role().returning(move |name| {
            if !c.lock().unwrap().role {
                return Err(not_found(name));
            }
            Ok(GetRoleResponse {
                get_role_result: GetRoleResult {
                    role: created_role(),
                },
            })
        });
        let c = cloud.clone();
        iam.expect_create_role().returning(move |request| {
            let mut cloud = c.lock().unwrap();
            cloud.role = true;
            cloud
                .log
                .push(format!("iam:CreateRole {}", request.role_name));
            Ok(CreateRoleResponse {
                create_role_result: CreateRoleResult {
                    role: created_role(),
                },
            })
        });
        let c = cloud.clone();
        iam.expect_list_role_policies().returning(move |_| {
            Ok(ListRolePoliciesResponse {
                list_role_policies_result: ListRolePoliciesResult {
                    policy_names: c.lock().unwrap().policy.as_ref().map(|_| PolicyNames {
                        member: vec!["sandbox-image-build".to_string()],
                    }),
                    is_truncated: Some(false),
                    marker: None,
                },
            })
        });
        iam.expect_list_attached_role_policies().returning(|_| {
            Ok(ListAttachedRolePoliciesResponse {
                list_attached_role_policies_result: ListAttachedRolePoliciesResult {
                    attached_policies: None,
                    is_truncated: Some(false),
                    marker: None,
                },
            })
        });
        let c = cloud.clone();
        iam.expect_get_role_policy().returning(move |role, name| {
            let policy = c
                .lock()
                .unwrap()
                .policy
                .clone()
                .ok_or_else(|| not_found(name))?;
            Ok(alien_aws_clients::iam::GetRolePolicyResponse {
                get_role_policy_result: alien_aws_clients::iam::GetRolePolicyResult {
                    role_name: role.to_string(),
                    policy_name: name.to_string(),
                    policy_document: policy,
                },
            })
        });
        let c = cloud.clone();
        iam.expect_put_role_policy()
            .returning(move |role, _, document| {
                let mut cloud = c.lock().unwrap();
                cloud.policy = Some(document.to_string());
                cloud.log.push(format!("iam:PutRolePolicy {role}"));
                Ok(())
            });

        let mut lambda = MockLambdaMicrovmsApi::new();
        let c = cloud.clone();
        lambda
            .expect_list_microvm_image_versions()
            .returning(move |_| {
                Ok(c.lock()
                    .unwrap()
                    .version
                    .iter()
                    .map(|version| MicrovmImage {
                        description: None,
                        image_identifier: None,
                        image_arn: Some(IMAGE_ARN.to_string()),
                        image_version: Some(version.clone()),
                        state: Some("SUCCESSFUL".to_string()),
                    })
                    .collect())
            });
        let c = cloud.clone();
        lambda.expect_get_microvm_image().returning(move |_| {
            if !c.lock().unwrap().image {
                return Err(not_found("test-agents"));
            }
            Ok(MicrovmImage {
                description: None,
                image_identifier: None,
                image_arn: Some(IMAGE_ARN.to_string()),
                image_version: c.lock().unwrap().version.clone(),
                state: Some("CREATED".to_string()),
            })
        });
        let c = cloud.clone();
        lambda
            .expect_create_microvm_image()
            .returning(move |request| {
                let mut cloud = c.lock().unwrap();
                cloud.image = true;
                cloud.version = Some("1.0".to_string());
                cloud.log.push(format!(
                    "lambda:CreateMicrovmImage {} {}",
                    request.build_role_arn, request.code_artifact.uri
                ));
                Ok(CreateMicrovmImageResponse {
                    image_arn: Some(IMAGE_ARN.to_string()),
                    name: Some("test-agents".to_string()),
                    state: Some("CREATING".to_string()),
                    image_version: Some("1.0".to_string()),
                })
            });
        let c = cloud.clone();
        lambda
            .expect_get_microvm_image_version()
            .returning(move |_, version| {
                let mut cloud = c.lock().unwrap();
                let active = cloud.building_polls == 0;
                cloud.building_polls = cloud.building_polls.saturating_sub(1);
                Ok(MicrovmImageVersion {
                    image_arn: Some(IMAGE_ARN.to_string()),
                    image_version: Some(version.to_string()),
                    state: Some(if active { "SUCCESSFUL" } else { "CREATING" }.to_string()),
                    status: active.then(|| "ACTIVE".to_string()),
                    state_reason: None,
                })
            });
        let c = cloud.clone();
        lambda
            .expect_update_microvm_image()
            .returning(move |_, request| {
                let mut cloud = c.lock().unwrap();
                cloud.version = Some("2.0".to_string());
                cloud.log.push(format!(
                    "lambda:UpdateMicrovmImage {} {}",
                    request.build_role_arn, request.code_artifact.uri
                ));
                Ok(
                    alien_aws_clients::lambda_microvms::UpdateMicrovmImageResponse {
                        image_arn: Some(IMAGE_ARN.to_string()),
                        name: Some("test-agents".to_string()),
                        state: Some("UPDATING".to_string()),
                        image_version: Some("2.0".to_string()),
                    },
                )
            });

        let iam = Arc::new(iam);
        let lambda = Arc::new(lambda);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(iam.clone()));
        if microvms {
            provider
                .expect_get_aws_microvms_client()
                .returning(move |_| Ok(lambda.clone()));
        }
        Arc::new(provider)
    }

    /// Setup passes until the handoff, which each Frozen sandbox scenario must reach.
    async fn run_setup(
        mut state: DeploymentState,
        cloud: &Arc<std::sync::Mutex<FakeAws>>,
    ) -> DeploymentState {
        for _ in 0..12 {
            if state.status != DeploymentStatus::InitialSetup {
                break;
            }
            state =
                handle_initial_setup(state, config(), aws_client_config(), fake_aws(cloud, true))
                    .await
                    .unwrap()
                    .state;
        }
        assert_eq!(
            state.status,
            DeploymentStatus::Provisioning,
            "{:?}",
            state.error
        );
        state
    }

    /// Setup run again for a release with a new bundle: the role is regranted to the new object
    /// before the image is rolled onto it, once, and the binding moves only when the roll serves.
    #[tokio::test]
    async fn a_setup_rerun_rolls_a_frozen_sandbox_onto_its_new_bundle_once() {
        const NEXT_BUNDLE: &str = "s3://acme-artifacts/sandbox-bundle/0ddba11/bundle.zip";
        let cloud = Arc::new(std::sync::Mutex::new(FakeAws::default()));
        let mut state = run_setup(
            sandbox_setup(
                ResourceLifecycle::Frozen,
                InitialSetupAuthority::DirectSetup,
            ),
            &cloud,
        )
        .await;
        {
            let mut cloud = cloud.lock().unwrap();
            cloud.log.clear();
            cloud.building_polls = 2;
        }

        let metadata = state.runtime_metadata.as_mut().unwrap();
        let stack = metadata.prepared_stack.as_mut().unwrap();
        let entry = stack.resources.get_mut("agents").unwrap();
        let mut sandbox = entry
            .config
            .downcast_ref::<alien_core::Sandbox>()
            .unwrap()
            .clone();
        sandbox.code = alien_core::SandboxCode::Image {
            image: NEXT_BUNDLE.to_string(),
            bundled_from: None,
        };
        entry.config = alien_core::Resource::new(sandbox);
        state.status = DeploymentStatus::InitialSetup;

        let state = run_setup(state, &cloud).await;

        assert_eq!(
            cloud.lock().unwrap().log,
            vec![
                format!("iam:PutRolePolicy {BUILD_ROLE}"),
                format!(
                    "lambda:UpdateMicrovmImage arn:aws:iam::123456789012:role/{BUILD_ROLE} \
                     {NEXT_BUNDLE}"
                ),
            ]
        );
        let sandbox = &state.stack_state.as_ref().unwrap().resources["agents"];
        assert_eq!(sandbox.status, ResourceStatus::Running);
        let binding = &published_binding(sandbox);
        assert_eq!(binding["imageVersion"], "2.0", "the rolled version serves");
        load_binding(binding)
            .await
            .unwrap_or_else(|error| panic!("the binding must load: {error}\n{binding}"));
    }

    /// A Frozen sandbox is built by setup, as the templates build it: the build role first, then
    /// the image, under setup's credentials, and setup hands off only once the image serves.
    #[tokio::test]
    async fn direct_setup_builds_a_frozen_sandbox_into_a_binding_the_runtime_loads() {
        let cloud = Arc::new(std::sync::Mutex::new(FakeAws {
            building_polls: 2,
            ..Default::default()
        }));
        let mut state = sandbox_setup(
            ResourceLifecycle::Frozen,
            InitialSetupAuthority::DirectSetup,
        );

        let first = handle_initial_setup(
            state,
            config(),
            aws_client_config(),
            fake_aws(&cloud, false),
        )
        .await
        .unwrap();
        assert_eq!(first.state.status, DeploymentStatus::InitialSetup);
        assert!(
            first.state.error.is_none(),
            "a sandbox waiting on its build role is not a failure: {:?}",
            first.state.error
        );
        state = run_setup(first.state, &cloud).await;

        let (log, policy) = {
            let cloud = cloud.lock().unwrap();
            (cloud.log.clone(), cloud.policy.clone())
        };
        assert_eq!(
            log,
            vec![
                format!("iam:CreateRole {BUILD_ROLE}"),
                format!("iam:PutRolePolicy {BUILD_ROLE}"),
                format!(
                    "lambda:CreateMicrovmImage arn:aws:iam::123456789012:role/{BUILD_ROLE} \
                     {BUNDLE_URI}"
                ),
            ],
            "the role and its policy land before the one build"
        );
        let frozen_policy = serde_json::to_value(
            alien_core::sandbox_build_role::SandboxBuildRole::builder()
                .sandbox_id("agents")
                .partition("aws")
                .account_id("123456789012")
                .region("us-east-1")
                .bundle_uri(BUNDLE_URI)
                .runtime_built(false)
                .build()
                .policy()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(policy.as_deref().unwrap()).unwrap(),
            frozen_policy,
            "a Frozen image is built once, so its role reads only the one bundle object"
        );

        let sandbox = &state.stack_state.as_ref().unwrap().resources["agents"];
        assert_eq!(sandbox.status, ResourceStatus::Running);
        let binding = &published_binding(sandbox);
        load_binding(binding)
            .await
            .unwrap_or_else(|error| panic!("the binding must load: {error}\n{binding}"));
        assert_eq!(binding["allowEgress"], true);
        assert_eq!(binding["previewPorts"], serde_json::json!([8080]));
        assert_eq!(
            state.runtime_metadata.unwrap().setup_scaffolding["agents"],
            SetupScaffolding::AwsSandbox {
                build_role_name: BUILD_ROLE.to_string(),
                egress: None,
                image_arn: Some(IMAGE_ARN.to_string()),
            },
            "setup records the image it built, so its teardown deletes it"
        );
    }

    async fn deployed_test_stack(stack: &Stack) -> StackState {
        let cfg = config();
        let executor = StackExecutor::builder(stack, ClientConfig::Test)
            .deployment_config(&cfg)
            .build()
            .expect("test executor");
        executor
            .run_until_synced(StackState::new(Platform::Test))
            .await
            .into_result()
            .expect("deploy test resources")
    }

    fn resumed_test_setup(stack_state: StackState, target: Stack) -> DeploymentState {
        DeploymentState {
            status: DeploymentStatus::InitialSetup,
            platform: Platform::Test,
            current_release: None,
            target_release: None,
            stack_state: Some(stack_state),
            error: None,
            environment_info: None,
            retry_requested: false,
            protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
            runtime_metadata: Some(RuntimeMetadata {
                prepared_stack: Some(target),
                initial_setup_authority: InitialSetupAuthority::DirectSetup,
                ..Default::default()
            }),
        }
    }

    #[test]
    fn a_pick_goes_into_the_registered_cluster_so_the_next_step_accepts_the_state() {
        use alien_core::{CapacityGroup, ComputeCluster};
        let cluster = |machine: &str, memory: u64, min: u32, max: u32| {
            ComputeCluster::new("compute".to_string())
                .capacity_group(CapacityGroup {
                    group_id: "general".to_string(),
                    instance_type: Some(machine.to_string()),
                    profile: Some(alien_core::MachineProfile {
                        cpu: "2.0".to_string(),
                        memory_bytes: memory,
                        ephemeral_storage_bytes: 20 << 30,
                        architecture: None,
                        gpu: None,
                        data_disk: None,
                    }),
                    min_size: min,
                    max_size: max,
                    scale_policy: None,
                    nested_virtualization: None,
                    data_disk_gib_range: None,
                })
                .build()
        };
        let mut registered = alien_core::StackResourceState::new_pending(
            "compute-cluster".to_string(),
            alien_core::Resource::new(cluster("Standard_D8s_v5", 32 << 30, 1, 1)),
            Some(ResourceLifecycle::Frozen),
            Vec::new(),
        );
        registered.status = ResourceStatus::Provisioning;
        let mut stack_state = StackState::new(Platform::Azure);
        stack_state
            .resources
            .insert("compute".to_string(), registered);
        let selected = Stack::new("azure".to_string())
            .add(
                cluster("Standard_D2s_v6", 8 << 30, 2, 5),
                ResourceLifecycle::Frozen,
            )
            .build();

        carry_selection_into_imported_state(&mut stack_state, &selected);

        // What continue_imported compares: the registered config equals the picked one: machine, profile and counts.
        assert_eq!(
            stack_state.resources["compute"].config,
            alien_core::Resource::new(cluster("Standard_D2s_v6", 8 << 30, 2, 5))
        );
    }

    #[test]
    fn an_imports_idle_pool_drops_to_zero_in_the_plan_and_in_the_registered_state() {
        use alien_core::{
            CapacityGroup, CapacityGroupScalePolicy, ComputeChoiceRange, ComputeCluster,
        };
        let cluster = ComputeCluster::new("compute".to_string())
            .capacity_group(CapacityGroup {
                group_id: "extra".to_string(),
                instance_type: Some("m7i.large".to_string()),
                profile: None,
                min_size: 1,
                max_size: 1,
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
            .build();
        let mut stack_state = StackState::new(Platform::Aws);
        stack_state.resources.insert(
            "compute".to_string(),
            alien_core::StackResourceState::new_pending(
                "compute-cluster".to_string(),
                alien_core::Resource::new(cluster.clone()),
                Some(ResourceLifecycle::Frozen),
                Vec::new(),
            ),
        );
        let mut metadata = RuntimeMetadata {
            prepared_stack: Some(
                Stack::new("app".to_string())
                    .add(cluster, ResourceLifecycle::Frozen)
                    .build(),
            ),
            ..Default::default()
        };

        lower_idle_pools_of_import(&mut metadata, &mut stack_state, Platform::Aws);

        let planned = &metadata.prepared_stack.unwrap().resources["compute"].config;
        let registered = &stack_state.resources["compute"].config;
        assert_eq!(planned, registered);
        let group = &planned
            .downcast_ref::<ComputeCluster>()
            .unwrap()
            .capacity_groups[0];
        assert_eq!((group.min_size, group.max_size), (0, 1));
    }

    #[test]
    fn the_selecting_step_saves_the_pick_and_creates_nothing() {
        let untouched = StackState::new(Platform::Azure);
        let mut state =
            resumed_test_setup(untouched.clone(), Stack::new("azure".to_string()).build());
        state.platform = Platform::Azure;
        let mut metadata = state.runtime_metadata.clone().unwrap();
        metadata.initial_setup_authority = InitialSetupAuthority::ImportedHandoff;
        metadata.first_setup_machines_unselected = true;
        assert!(take_first_setup_selection(&mut metadata, Platform::Azure));

        let result = first_setup_selection_result(state, untouched.clone(), metadata);

        // Nothing was planned or created, the status stays, and the marker is saved cleared.
        assert_eq!(result.state.status, DeploymentStatus::InitialSetup);
        assert_eq!(
            result.state.stack_state.as_ref().unwrap().resources.len(),
            untouched.resources.len()
        );
        assert!(result
            .state
            .stack_state
            .as_ref()
            .unwrap()
            .resources
            .is_empty());
        let saved = result.state.runtime_metadata.unwrap();
        assert!(!saved.first_setup_machines_unselected);
        assert!(saved.prepared_stack.is_some());
        assert!(result.suggested_delay_ms.is_none());
    }

    #[tokio::test]
    async fn setup_waits_for_a_running_resource_update_after_its_new_dependency_is_ready() {
        for change_config in [false, true] {
            let original = Storage::new("existing".to_string()).build();
            let installed = Stack::new("test".to_string())
                .add(original.clone(), ResourceLifecycle::Frozen)
                .build();
            let stack_state = deployed_test_stack(&installed).await;
            let dependency = Storage::new("dependency".to_string()).build();
            let desired = Storage::new("existing".to_string())
                .versioning(change_config)
                .build();
            let target = Stack::new("test".to_string())
                .add_with_dependencies(
                    desired.clone(),
                    ResourceLifecycle::Frozen,
                    vec![alien_core::ResourceRef::from(&dependency)],
                )
                .add(dependency, ResourceLifecycle::Frozen)
                .add(
                    Storage::new("runtime".to_string()).build(),
                    ResourceLifecycle::Live,
                )
                .build();
            let expected_dependencies = target.resources["existing"].combined_dependencies();
            let mut state = resumed_test_setup(stack_state, target);
            let mut observed_deferred_update = false;
            for _ in 0..10 {
                state = handle_initial_setup(
                    state,
                    config(),
                    ClientConfig::Test,
                    Arc::new(DefaultPlatformServiceProvider::default()),
                )
                .await
                .expect("setup step")
                .state;
                let stack_state = state.stack_state.as_ref().expect("stack state");
                assert!(!stack_state.resources.contains_key("runtime"));
                let existing = &stack_state.resources["existing"];
                let dependency_ready = stack_state
                    .resources
                    .get("dependency")
                    .is_some_and(|entry| entry.status == ResourceStatus::Running);
                if dependency_ready && existing.dependencies != expected_dependencies {
                    observed_deferred_update = true;
                    assert_eq!(
                        state.status,
                        DeploymentStatus::InitialSetup,
                        "healthy old configuration is not completed setup"
                    );
                }
                if state.status == DeploymentStatus::Provisioning {
                    assert_eq!(existing.status, ResourceStatus::Running);
                    assert_eq!(existing.config, alien_core::Resource::new(desired.clone()));
                    assert_eq!(existing.dependencies, expected_dependencies);
                    break;
                }
            }
            // With a changed config the update waits for the new dependency, as before. With
            // an unchanged one the only change is an ordering edge on a setup-created Frozen
            // resource: an ordinary release records it and there is no update to defer.
            assert!(
                observed_deferred_update || !change_config,
                "test must exercise the delayed update"
            );
            assert_eq!(state.status, DeploymentStatus::Provisioning);
        }
    }

    /// An automatic-setup install made before management depended on the network, taking an
    /// ordinary release (direct authority, not a setup run): the new edge is recorded and
    /// management is not updated. The provider has no expectations, so any cloud call fails;
    /// setup must hand off with management running, and what setup recorded must be left as
    /// it was.
    #[tokio::test]
    async fn an_ordinary_release_records_managements_edge_of_an_old_install_without_a_cloud_call() {
        use alien_core::{Network, NetworkSettings, RemoteStackManagement, ResourceRef};
        let network = Network::new("default-network".to_string())
            .settings(NetworkSettings::Create {
                cidr: None,
                availability_zones: 2,
            })
            .build();
        let management = RemoteStackManagement::new("management".to_string()).build();
        let network_edge = vec![ResourceRef::new(Network::RESOURCE_TYPE, "default-network")];
        let mut target = Stack::new("test".to_string())
            .add(network.clone(), ResourceLifecycle::Frozen)
            .add(management.clone(), ResourceLifecycle::Frozen)
            .build();
        target.resources.get_mut("management").unwrap().dependencies = network_edge.clone();
        let running = |resource: alien_core::Resource,
                       controller: Box<dyn alien_infra::ResourceController>| {
            let mut saved = alien_core::StackResourceState::new_pending(
                resource.resource_type().to_string(),
                resource,
                Some(ResourceLifecycle::Frozen),
                vec![],
            );
            saved.status = ResourceStatus::Running;
            saved.set_internal_controller(Some(controller)).unwrap();
            saved
        };
        let mut stack_state = StackState::new(Platform::Aws);
        stack_state.resource_prefix = "mgmt-test".to_string();
        stack_state.resources.insert(
            "default-network".to_string(),
            running(
                alien_core::Resource::new(network),
                Box::new(alien_infra::AwsNetworkController::mock_ready("vpc-1", 2)),
            ),
        );
        stack_state.resources.insert(
            "management".to_string(),
            running(
                alien_core::Resource::new(management),
                Box::new(alien_infra::AwsRemoteStackManagementController::mock_ready(
                    "mgmt-test-management",
                )),
            ),
        );
        let before = stack_state.resources["management"].internal_state.clone();
        let mut state = DeploymentState {
            status: DeploymentStatus::InitialSetup,
            platform: Platform::Aws,
            current_release: None,
            target_release: None,
            stack_state: Some(stack_state),
            error: None,
            environment_info: None,
            retry_requested: false,
            protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
            runtime_metadata: Some(RuntimeMetadata {
                prepared_stack: Some(target),
                initial_setup_authority: InitialSetupAuthority::DirectSetup,
                automatic_setup: true,
                ..Default::default()
            }),
        };
        let provider = Arc::new(MockPlatformServiceProvider::new());
        for _ in 0..10 {
            state = handle_initial_setup(state, config(), aws_client_config(), provider.clone())
                .await
                .expect("setup step")
                .state;
            if state.status == DeploymentStatus::Provisioning {
                break;
            }
        }
        assert_eq!(
            state.status,
            DeploymentStatus::Provisioning,
            "{:?}",
            state.error
        );
        let management = &state.stack_state.as_ref().unwrap().resources["management"];
        assert_eq!(
            management.status,
            ResourceStatus::Running,
            "{:?}",
            management.error
        );
        assert_eq!(management.dependencies, network_edge);
        assert_eq!(management.internal_state, before);
    }

    #[tokio::test]
    async fn setup_waits_for_removed_frozen_resource_deletion() {
        let installed = Stack::new("test".to_string())
            .add(
                Storage::new("removed".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let stack_state = deployed_test_stack(&installed).await;
        let mut state = resumed_test_setup(stack_state, Stack::new("test".to_string()).build());
        state = handle_initial_setup(
            state,
            config(),
            ClientConfig::Test,
            Arc::new(DefaultPlatformServiceProvider::default()),
        )
        .await
        .expect("begin deletion")
        .state;
        assert_eq!(
            state.stack_state.as_ref().unwrap().resources["removed"].status,
            ResourceStatus::Deleting
        );
        assert_eq!(state.status, DeploymentStatus::InitialSetup);
        for _ in 0..5 {
            state = handle_initial_setup(
                state,
                config(),
                ClientConfig::Test,
                Arc::new(DefaultPlatformServiceProvider::default()),
            )
            .await
            .expect("continue deletion")
            .state;
            if state.status == DeploymentStatus::Provisioning {
                break;
            }
        }
        assert_eq!(state.status, DeploymentStatus::Provisioning);
        assert_eq!(
            state.stack_state.as_ref().unwrap().resources["removed"].status,
            ResourceStatus::Deleted
        );
    }

    #[tokio::test]
    async fn setup_reports_failed_removed_frozen_deletion() {
        let installed = Stack::new("test".to_string())
            .add(
                Storage::new("removed".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let mut stack_state = deployed_test_stack(&installed).await;
        let resource = stack_state.resources.get_mut("removed").unwrap();
        let mut controller = resource.get_internal_controller().unwrap().unwrap();
        controller.transition_to_delete_start().unwrap();
        controller.transition_to_failure();
        resource.status = controller.get_status();
        resource.set_internal_controller(Some(controller)).unwrap();
        assert_eq!(resource.status, ResourceStatus::DeleteFailed);

        let state = handle_initial_setup(
            resumed_test_setup(stack_state, Stack::new("test".to_string()).build()),
            config(),
            ClientConfig::Test,
            Arc::new(DefaultPlatformServiceProvider::default()),
        )
        .await
        .expect("record failed deletion")
        .state;
        assert_eq!(state.status, DeploymentStatus::InitialSetupFailed);
        assert_eq!(
            state.stack_state.unwrap().resources["removed"].status,
            ResourceStatus::DeleteFailed
        );
    }

    #[tokio::test]
    async fn setup_preserves_unfinished_live_work_until_runtime_handoff() {
        for status in [
            ResourceStatus::Provisioning,
            ResourceStatus::Updating,
            ResourceStatus::Deleting,
        ] {
            let mut state = setup_with_unfinished_live(status).await;
            let before =
                serde_json::to_value(&state.stack_state.as_ref().unwrap().resources["live"])
                    .unwrap();
            for _ in 0..8 {
                if state.status == DeploymentStatus::Provisioning {
                    break;
                }
                state = handle_initial_setup(
                    state,
                    config(),
                    ClientConfig::Test,
                    Arc::new(DefaultPlatformServiceProvider::default()),
                )
                .await
                .unwrap()
                .state;
                assert_eq!(
                    serde_json::to_value(&state.stack_state.as_ref().unwrap().resources["live"])
                        .unwrap(),
                    before,
                    "setup advanced {status:?} Live work"
                );
            }
            assert_eq!(state.status, DeploymentStatus::Provisioning);
            assert_eq!(
                state.stack_state.as_ref().unwrap().resources["frozen"].status,
                ResourceStatus::Running
            );
            let after = crate::provisioning::handle_provisioning(
                state,
                config(),
                ClientConfig::Test,
                Arc::new(DefaultPlatformServiceProvider::default()),
            )
            .await
            .unwrap()
            .state;
            assert_ne!(
                serde_json::to_value(&after.stack_state.as_ref().unwrap().resources["live"])
                    .unwrap(),
                before,
                "runtime did not resume {status:?} Live work"
            );
        }
    }

    /// A later release re-enters an automatic install through setup, which hands back to
    /// Provisioning. Provisioning never resumes failures, so an unchanged runtime resource
    /// that failed in the previous update must be resumed while the release is prepared.
    #[tokio::test]
    async fn automatic_update_resumes_unchanged_failed_runtime_resources() {
        let installed = Stack::new("test".to_string())
            .add(
                Storage::new("live".to_string()).build(),
                ResourceLifecycle::Live,
            )
            .build();
        let mut stack_state = deployed_test_stack(&installed).await;
        let resource = stack_state.resources.get_mut("live").unwrap();
        let mut controller = resource.get_internal_controller().unwrap().unwrap();
        controller.transition_to_update().unwrap();
        controller.transition_to_failure();
        resource.status = controller.get_status();
        resource.last_failed_state = resource.internal_state.clone();
        resource.set_internal_controller(Some(controller)).unwrap();
        assert_eq!(
            stack_state.resources["live"].status,
            ResourceStatus::UpdateFailed
        );

        let mut state = resumed_test_setup(stack_state, installed.clone());
        state.status = DeploymentStatus::UpdatePending;
        state.runtime_metadata.as_mut().unwrap().automatic_setup = true;
        let state = crate::updating::handle_update_pending(
            state,
            installed,
            config(),
            ClientConfig::Test,
            Arc::new(DefaultPlatformServiceProvider::default()),
        )
        .await
        .expect("prepare the release through the installed grant")
        .state;

        assert_eq!(state.status, DeploymentStatus::InitialSetup);
        let live = &state.stack_state.as_ref().unwrap().resources["live"];
        assert!(
            !matches!(
                live.status,
                ResourceStatus::UpdateFailed | ResourceStatus::ProvisionFailed
            ),
            "unchanged failed runtime resource must resume, got {:?}",
            live.status
        );
    }

    /// A setup retry stays in progress while a resource that failed its first start waits for a
    /// dependency the same setup is still updating.
    #[tokio::test]
    async fn a_setup_retry_finishes_the_dependency_a_failed_create_waits_for() {
        let image_worker = |id: &str, image: &str| {
            Worker::new(id.to_string())
                .code(WorkerCode::Image {
                    image: image.to_string(),
                })
                .permissions("default".to_string())
                .build()
        };
        let setup_stack = |image: &str, agent: Worker| {
            let mut stack = Stack::new("test".to_string())
                .add(
                    image_worker("setup-machines", image),
                    ResourceLifecycle::Frozen,
                )
                .add(agent, ResourceLifecycle::Frozen)
                .build();
            stack.resources["setup-agent"]
                .dependencies
                .push(ResourceRef::new("worker".into(), "setup-machines"));
            stack
        };
        let settle = |mut state: DeploymentState| async move {
            for _ in 0..40 {
                if state.status != DeploymentStatus::InitialSetup {
                    break;
                }
                state = handle_initial_setup(
                    state,
                    config(),
                    ClientConfig::Test,
                    Arc::new(DefaultPlatformServiceProvider::default()),
                )
                .await
                .expect("setup step")
                .state;
            }
            state
        };

        let mut broken = image_worker("setup-agent", "test:v1");
        broken
            .environment
            .insert("SIMULATE_STAY_EXHAUSTION".into(), "2".into());
        let mut state = settle(resumed_test_setup(
            StackState::new(Platform::Test),
            setup_stack("test:v1", broken),
        ))
        .await;
        assert_eq!(state.status, DeploymentStatus::InitialSetupFailed);
        let resources = &state.stack_state.as_ref().unwrap().resources;
        assert_eq!(resources["setup-machines"].status, ResourceStatus::Running);
        assert_eq!(
            resources["setup-agent"].status,
            ResourceStatus::ProvisionFailed
        );

        let corrected = setup_stack("test:v2", image_worker("setup-agent", "test:v2"));
        state.runtime_metadata.as_mut().unwrap().prepared_stack = Some(corrected.clone());
        let resumed = retry_failed_setup_resources(
            state.stack_state.as_mut().unwrap(),
            state.runtime_metadata.as_ref().unwrap(),
            &config(),
        )
        .expect("accept the retry");
        assert!(
            resumed.is_empty(),
            "the changed create is left to the executor, resumed {resumed:?}"
        );
        state.status = DeploymentStatus::InitialSetup;
        let state = settle(state).await;

        assert_eq!(state.status, DeploymentStatus::Provisioning);
        for id in ["setup-machines", "setup-agent"] {
            let resource = &state.stack_state.as_ref().unwrap().resources[id];
            assert_eq!(resource.status, ResourceStatus::Running);
            assert_eq!(resource.config, corrected.resources[id].config);
        }
    }

    #[tokio::test]
    async fn automatic_setup_retry_prepares_corrective_release_before_resuming() {
        let installed = Stack::new("test".to_string())
            .add(
                Storage::new("removed".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let mut stack_state = deployed_test_stack(&installed).await;
        let resource = stack_state.resources.get_mut("removed").unwrap();
        let mut controller = resource.get_internal_controller().unwrap().unwrap();
        controller.transition_to_delete_start().unwrap();
        controller.transition_to_failure();
        resource.status = controller.get_status();
        resource.last_failed_state = resource.internal_state.clone();
        resource.set_internal_controller(Some(controller)).unwrap();

        let mut state = resumed_test_setup(stack_state, installed);
        state.status = DeploymentStatus::InitialSetupFailed;
        state.retry_requested = true;
        state.runtime_metadata.as_mut().unwrap().automatic_setup = true;
        let target = Stack::new("test".to_string()).build();
        let mut state = handle_initial_setup_failed(
            state,
            target,
            config(),
            ClientConfig::Test,
            Arc::new(DefaultPlatformServiceProvider::default()),
        )
        .await
        .expect("prepare corrective release")
        .state;
        assert_eq!(state.status, DeploymentStatus::InitialSetup);
        assert!(!state.retry_requested);
        assert!(!state
            .runtime_metadata
            .as_ref()
            .unwrap()
            .prepared_stack
            .as_ref()
            .unwrap()
            .resources
            .contains_key("removed"));
        for _ in 0..8 {
            if state.status == DeploymentStatus::Provisioning {
                break;
            }
            state = handle_initial_setup(
                state,
                config(),
                ClientConfig::Test,
                Arc::new(DefaultPlatformServiceProvider::default()),
            )
            .await
            .expect("finish corrective setup")
            .state;
        }
        assert_eq!(state.status, DeploymentStatus::Provisioning);
        assert_eq!(
            state.stack_state.unwrap().resources["removed"].status,
            ResourceStatus::Deleted
        );
    }

    #[tokio::test]
    async fn a_direct_setup_retry_prepares_the_current_release_not_the_failed_one() {
        let failed_release = Stack::new("test".to_string())
            .add(
                Storage::new("removed".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let mut stack_state = deployed_test_stack(&failed_release).await;
        let resource = stack_state.resources.get_mut("removed").unwrap();
        let mut controller = resource.get_internal_controller().unwrap().unwrap();
        controller.transition_to_delete_start().unwrap();
        controller.transition_to_failure();
        resource.status = controller.get_status();
        resource.last_failed_state = resource.internal_state.clone();
        resource.set_internal_controller(Some(controller)).unwrap();

        let mut state = resumed_test_setup(stack_state, failed_release);
        state.status = DeploymentStatus::InitialSetupFailed;
        state.retry_requested = true;
        // Direct setup, not an automatic grant, on a platform other than Local.
        assert!(!state.runtime_metadata.as_ref().unwrap().automatic_setup);
        let fixed_release = Stack::new("test".to_string()).build();
        let state = handle_initial_setup_failed(
            state,
            fixed_release,
            config(),
            ClientConfig::Test,
            Arc::new(DefaultPlatformServiceProvider::default()),
        )
        .await
        .expect("retry against the new release")
        .state;
        assert_eq!(state.status, DeploymentStatus::InitialSetup);
        assert!(!state
            .runtime_metadata
            .as_ref()
            .unwrap()
            .prepared_stack
            .as_ref()
            .unwrap()
            .resources
            .contains_key("removed"));
    }

    #[tokio::test]
    async fn setup_failure_and_retry_preserve_live_resource_state() {
        let mut state = setup_with_unfinished_live(ResourceStatus::Provisioning).await;
        let target = state
            .runtime_metadata
            .as_ref()
            .unwrap()
            .prepared_stack
            .clone()
            .unwrap();
        let mut frozen = alien_core::StackResourceState::new_pending(
            "storage".to_string(),
            target.resources["frozen"].config.clone(),
            Some(ResourceLifecycle::Frozen),
            vec![],
        );
        frozen.status = ResourceStatus::ProvisionFailed;
        state
            .stack_state
            .as_mut()
            .unwrap()
            .resources
            .insert("frozen".to_string(), frozen);
        let before =
            serde_json::to_value(&state.stack_state.as_ref().unwrap().resources["live"]).unwrap();
        let mut failed = handle_initial_setup(
            state,
            config(),
            ClientConfig::Test,
            Arc::new(DefaultPlatformServiceProvider::default()),
        )
        .await
        .unwrap()
        .state;
        assert_eq!(failed.status, DeploymentStatus::InitialSetupFailed);
        assert_eq!(
            serde_json::to_value(&failed.stack_state.as_ref().unwrap().resources["live"]).unwrap(),
            before
        );

        // An unrelated runtime failure must retain its controller checkpoint and error through setup retry.
        let live = failed
            .stack_state
            .as_mut()
            .unwrap()
            .resources
            .get_mut("live")
            .unwrap();
        live.last_failed_state = live.internal_state.clone();
        live.status = ResourceStatus::ProvisionFailed;
        let before_retry = serde_json::to_value(&*live).unwrap();
        failed.retry_requested = true;
        let retried = handle_initial_setup_failed(
            failed,
            target,
            config(),
            ClientConfig::Test,
            Arc::new(DefaultPlatformServiceProvider::default()),
        )
        .await
        .unwrap()
        .state;
        assert_eq!(retried.status, DeploymentStatus::InitialSetup);
        assert_eq!(
            retried.stack_state.as_ref().unwrap().resources["frozen"].status,
            ResourceStatus::Pending
        );
        assert_eq!(
            serde_json::to_value(&retried.stack_state.as_ref().unwrap().resources["live"]).unwrap(),
            before_retry
        );
    }
}
