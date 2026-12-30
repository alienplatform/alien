use crate::{
    DeploymentConfig, DeploymentState, DeploymentStatus, DeploymentStepResult, ErrorData, Result,
};
use alien_core::{
    ComputeClusterOutputs, InitialSetupAuthority, Platform, ReleaseInfo, ResourceHeartbeat,
    ResourceLifecycle, ResourceStatus, SetupScaffolding, Stack, StackState, StackStatus,
};
use alien_error::{AlienError, Context, ContextError};
use alien_infra::{RunningResourcePolicy, StackExecutor, StackResourceStateExt};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    sync::Mutex,
    time::{Duration, Instant},
};
use tracing::{debug, info, warn};

/// An applied setup import is installed whether or not the rollout it prepared succeeds: the
/// cloud already holds its frozen resources and permissions. When the update that consumed the
/// import (the authorization names the pending release) ends without converging, make the
/// import's setup the installed baseline: frozen resources and permissions come from the pending
/// stack, live resources stay as the last good release left them. The authorization is spent;
/// the baseline now equals the setup it authorized, so a retry has no setup delta.
pub fn adopt_applied_setup(runtime_metadata: &mut alien_core::RuntimeMetadata) {
    let applied = match (
        runtime_metadata.setup_update_authorization.as_ref(),
        runtime_metadata.pending_prepared_release_id.as_ref(),
        runtime_metadata.pending_prepared_stack.as_ref(),
    ) {
        (Some(authorization), Some(pending_release_id), Some(pending))
            if &authorization.release_id == pending_release_id =>
        {
            pending
        }
        _ => return,
    };
    let Some(installed) = runtime_metadata.prepared_stack.as_mut() else {
        return;
    };
    installed
        .resources
        .retain(|_, entry| entry.lifecycle != ResourceLifecycle::Frozen);
    for (id, entry) in applied.resources() {
        if entry.lifecycle == ResourceLifecycle::Frozen {
            installed.resources.insert(id.clone(), entry.clone());
        }
    }
    installed.permissions = applied.permissions.clone();
    adopt_applied_sandbox_setup_inputs(installed, applied);
    info!("Adopted the applied setup import as the installed baseline");
    runtime_metadata.setup_update_authorization = None;
}

/// A Live sandbox's setup-owned inputs (egress, image permissions, private base image) are applied
/// by setup too, so the applied import installed them. Copy those fields onto the installed
/// sandbox, keeping its runtime fields. The result is checked against the very inputs
/// `SandboxSetupInputsUnchangedCheck` compares; if the copy does not reproduce them (the image
/// moved in a way the inputs see), the pending sandbox is adopted whole, so the two cannot drift.
fn adopt_applied_sandbox_setup_inputs(installed: &mut Stack, applied: &Stack) {
    use alien_core::{sandbox_setup_inputs::comparable_aws_sandbox_setup_inputs, Sandbox};
    let ids: Vec<String> = applied
        .resources()
        .filter(|(_, entry)| entry.lifecycle != ResourceLifecycle::Frozen)
        .map(|(id, _)| id.clone())
        .collect();
    for id in ids {
        let (Some(applied_entry), Some(installed_entry)) =
            (applied.resources.get(&id), installed.resources.get(&id))
        else {
            continue;
        };
        let (Some(applied_sandbox), Some(installed_sandbox)) = (
            applied_entry.config.downcast_ref::<Sandbox>(),
            installed_entry.config.downcast_ref::<Sandbox>(),
        ) else {
            continue;
        };
        let applied_inputs =
            comparable_aws_sandbox_setup_inputs(applied, applied_sandbox, applied_entry.lifecycle);
        let mut adopted = installed_sandbox.clone();
        adopted.egress = applied_sandbox.egress.clone();
        adopted.image_permissions = applied_sandbox.image_permissions.clone();
        adopted.private_base_image = applied_sandbox.private_base_image.clone();
        let installed_lifecycle = installed_entry.lifecycle;
        let reproduced =
            comparable_aws_sandbox_setup_inputs(installed, &adopted, installed_lifecycle)
                == applied_inputs;
        let Some(entry) = installed.resources.get_mut(&id) else {
            continue;
        };
        if reproduced {
            entry.config = alien_core::Resource::new(adopted);
        } else {
            *entry = applied_entry.clone();
        }
    }
}

/// How often an update re-reads the resources it is not touching.
const UNTOUCHED_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// When each deployment's untouched resources were last read, by resource prefix. It lives in
/// the process, not the deployment state: after a restart the next step reads them once more,
/// which costs one extra read and nothing else.
static UNTOUCHED_HEARTBEATS: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());

/// Claims the right to read the untouched resources of one deployment. True at most once per
/// interval.
fn untouched_heartbeat_due(resource_prefix: &str) -> bool {
    let now = Instant::now();
    let mut last_read = UNTOUCHED_HEARTBEATS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    last_read.retain(|_, read_at| now.duration_since(*read_at) < UNTOUCHED_HEARTBEAT_INTERVAL * 20);
    match last_read.get(resource_prefix) {
        Some(read_at) if now.duration_since(*read_at) < UNTOUCHED_HEARTBEAT_INTERVAL => false,
        _ => {
            last_read.insert(resource_prefix.to_string(), now);
            true
        }
    }
}

/// Heartbeats for the running resources an update leaves alone. The update's own step only
/// runs the resources it changes, so without this a resource that is healthy and unchanged goes
/// silent for as long as the update takes (a wait for a secret can take days) and then reads as
/// stale or down. A read that fails is left out: it must not hold up the update.
///
/// What the controllers of the resources that were read remember between reads is kept in
/// `stack_state`, so a controller that repeats a slow lookup every 15 minutes does not repeat it
/// on every read. A read that fails leaves `stack_state` as it was.
async fn untouched_heartbeats(
    executor: &StackExecutor,
    stack_state: &mut StackState,
    already_reported: &[ResourceHeartbeat],
) -> Vec<ResourceHeartbeat> {
    if !untouched_heartbeat_due(&stack_state.resource_prefix) {
        return vec![];
    }
    let already_run: Vec<String> = already_reported
        .iter()
        .map(|heartbeat| heartbeat.resource_id.clone())
        .collect();
    let observation = match executor
        .observe_running(stack_state.clone(), &already_run)
        .await
    {
        Ok(observation) => observation,
        Err(error) => {
            warn!(%error, "Could not read the running resources an update leaves alone");
            return vec![];
        }
    };
    *stack_state = observation.state;
    observation.heartbeats
}

/// Whether the update is held only by resources waiting in a state their controller marked
/// interruptible. True needs at least one such resource and no other resource in progress:
/// a create, a delete or an update in any other state finishes with the config it started with.
fn update_waits_only_in_interruptible_states(stack_state: &StackState) -> bool {
    let mut interruptible = 0;
    for resource in stack_state.resources.values() {
        match resource.status {
            ResourceStatus::Updating => {
                let waits = resource
                    .get_internal_controller()
                    .ok()
                    .flatten()
                    .is_some_and(|controller| controller.is_interruptible());
                if !waits {
                    return false;
                }
                interruptible += 1;
            }
            ResourceStatus::Provisioning | ResourceStatus::Deleting => return false,
            _ => {}
        }
    }
    interruptible > 0
}

fn machines_deployment_has_zero_machines(platform: Platform, stack_state: &StackState) -> bool {
    platform == Platform::Machines
        && stack_state.resources.values().any(|resource| {
            resource
                .outputs
                .as_ref()
                .and_then(|outputs| outputs.downcast_ref::<ComputeClusterOutputs>())
                .is_some_and(|outputs| outputs.total_machines == 0)
        })
}

pub(crate) fn compute_update_status(
    stack_state: &StackState,
    target_stack: &Stack,
    reconciled: &HashSet<&str>,
    pending_deletions: &[&str],
    pending_recovery_updates: &HashSet<&str>,
) -> Result<StackStatus> {
    // A superseded failure waiting to start is outstanding work, not a new handler failure.
    // Keep the stored record and its old dependency edges intact until planning can start it.
    let statuses = stack_state
        .resources
        .iter()
        .filter_map(|(resource_id, resource)| {
            (target_stack.resources.contains_key(resource_id)
                || resource.status != ResourceStatus::Deleted)
                .then_some(if pending_recovery_updates.contains(resource_id.as_str()) {
                    ResourceStatus::Updating
                } else {
                    resource.status
                })
        })
        .collect::<Vec<_>>();

    if statuses.is_empty() {
        return Ok(StackStatus::Running);
    }

    let status = StackState::compute_stack_status_from_resources(&statuses).context(
        ErrorData::StackExecutionFailed {
            message: "Failed to compute update status".to_string(),
        },
    )?;

    // Health is not completion, in both directions. The executor defers a resource's update
    // while its new dependency provisions, and defers a deletion while a consumer still
    // records the dependency — either way every status reads Running with work outstanding.
    if status == StackStatus::Running
        && (!stack_has_converged(stack_state, target_stack, reconciled)
            || !pending_deletions.is_empty())
    {
        return Ok(StackStatus::InProgress);
    }

    Ok(status)
}

/// Whether every resource the executor reconciles matches the config and dependencies the
/// release asks for. An edge the executor has not recorded yet is still outstanding work.
///
/// Scoped to `reconciled` because a resource the executor's lifecycle filter excluded is never
/// planned: a setup-owned resource whose recorded config differs from the declared one would
/// otherwise hold the update open forever. A resource missing from state has not converged.
fn stack_has_converged(
    stack_state: &StackState,
    target_stack: &Stack,
    reconciled: &HashSet<&str>,
) -> bool {
    target_stack
        .resources
        .iter()
        .filter(|(resource_id, _)| reconciled.contains(resource_id.as_str()))
        .all(|(resource_id, desired)| {
            stack_state
                .resources
                .get(resource_id)
                .is_some_and(|deployed| {
                    deployed.config == desired.config
                        && deployed.dependencies == desired.combined_dependencies()
                        // An update still owed to a dependency that rolled is outstanding work.
                        && !deployed.dependency_update_pending
                })
        })
}

/// Handle UpdatePending → Updating transition
///
/// This step:
/// 1. Updates stack settings from config if they changed
/// 2. Runs compatibility checks between old and new stacks (comparing mutated stacks)
/// 3. Runs runtime checks to verify environment is ready for update
/// 4. Transitions to Updating status
pub async fn handle_update_pending(
    current: DeploymentState,
    target_stack: Stack,
    mut config: DeploymentConfig,
    client_config: alien_core::ClientConfig,
    service_provider: std::sync::Arc<dyn alien_infra::PlatformServiceProvider>,
) -> Result<DeploymentStepResult> {
    info!("Handling UpdatePending status");

    // Clone current first before moving any fields
    let mut next = current.clone();

    // Stack state is required
    let mut stack_state = current.stack_state.clone().ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: "Stack state required for update".to_string(),
        })
    })?;

    if let Some(metadata) = current.runtime_metadata.as_ref() {
        crate::initial_setup::lower_idle_pools_of_first_rollout(
            metadata,
            &mut stack_state,
            current.platform,
        );
    }

    // Older deployments may not have saved a prepared stack. Keep release-based
    // compatibility checks and allocation pruning for those deployments.
    let old_stack_for_comparison = current
        .runtime_metadata
        .as_ref()
        .and_then(|m| m.prepared_stack.as_ref())
        .map(Cow::Borrowed)
        .or_else(|| {
            current.current_release.as_ref().map(|release| {
                let mut installed = release.stack.clone();
                // A raw release still lists gated resources that were never installed.
                // Preserve every ungated resource for the legacy compatibility checks.
                let declined: Vec<_> = installed
                    .resources
                    .iter()
                    .filter(|(id, entry)| {
                        entry.enabled_when.is_some()
                            && !stack_state
                                .resources
                                .get(*id)
                                .is_some_and(|resource| resource.status != ResourceStatus::Deleted)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                // Match the two preparation phases: only setup-time declines remove node grants.
                let frozen_inputs =
                    crate::pending::frozen_gating_inputs(&installed, current.platform);
                let setup_declines: Vec<_> = declined
                    .iter()
                    .filter(|id| {
                        let entry = &installed.resources[*id];
                        entry.enabled_when.as_deref().is_some_and(|input| {
                            alien_core::frozen_gate_of(entry).is_some()
                                || frozen_inputs.contains(input)
                                || alien_core::gate_is_off_platform(
                                    &installed.inputs,
                                    input,
                                    current.platform,
                                )
                        })
                    })
                    .cloned()
                    .collect();
                alien_core::remove_declined_resources(&mut installed, &setup_declines);
                alien_core::remove_declined_live_resources(&mut installed, &declined);
                Cow::Owned(installed)
            })
        });

    // This grant is written by direct setup and retained by the store as setup-owned
    // metadata. A release or a mutable runtime setting cannot confer setup authority.
    if let Some(metadata) = current
        .runtime_metadata
        .as_ref()
        .filter(|metadata| metadata.automatic_setup)
    {
        let mut metadata = crate::pending::prepare_direct_setup_update(
            target_stack,
            &stack_state,
            &config,
            &client_config,
            metadata,
        )
        .await?;
        metadata.pending_prepared_release_id = current
            .target_release
            .as_ref()
            .and_then(|release| release.release_id.clone());
        crate::initial_setup::retry_failed_setup_resources(&mut stack_state, &metadata, &config)?;
        // Setup hands back to Provisioning, whose executor does not resume failures. Resume
        // unchanged failed runtime resources here, as the manual update executor does; changed
        // ones are left to the planner.
        let prepared_target =
            crate::helpers::injected_target_stack(&metadata, &config, stack_state.platform)?;
        crate::helpers::resume_unchanged_failed_resources(
            &mut stack_state,
            &prepared_target,
            |resource| resource.lifecycle == Some(ResourceLifecycle::Live),
        )?;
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

    // A frozen gate is answered once: the answers recorded at creation are
    // what every later input value is held against. A gate with no recorded
    // answer was never asked, which leaves its resource in the stack for the
    // frozen-compatibility check to refuse.
    let mut persisted_gate_answers = current
        .runtime_metadata
        .as_ref()
        .map(|metadata| metadata.persisted_gate_answers.clone())
        .unwrap_or_default();
    let frozen_gating = crate::pending::frozen_gating_inputs(&target_stack, current.platform);
    let existing_resource_ids = stack_state
        .resources
        .iter()
        .filter(|(_, resource)| resource.status != alien_core::ResourceStatus::Deleted)
        .map(|(id, _)| id.clone())
        .collect();
    // A gate this deployment never answered can be declined here when nothing
    // behind it is installed; the decline is recorded below with the rest.
    let new_declines =
        crate::pending::enforce_frozen_gate_fixity(crate::pending::FrozenGateFixityCheck {
            persisted: &persisted_gate_answers,
            stack: &target_stack,
            still_frozen_gating: &frozen_gating,
            existing_resource_ids: &existing_resource_ids,
            input_values: &config.input_values,
        })?;
    persisted_gate_answers.extend(new_declines);
    persisted_gate_answers.extend(crate::pending::default_frozen_gate_declines(
        crate::pending::FrozenGateFixityCheck {
            persisted: &persisted_gate_answers,
            stack: &target_stack,
            still_frozen_gating: &frozen_gating,
            existing_resource_ids: &existing_resource_ids,
            input_values: &config.input_values,
        },
        current.platform,
    ));

    // Drop gated setup resources the deployer declined, BEFORE the
    // preflights: the frozen-compatibility check compares against the
    // previous prepared stack, which was stripped the same way, and an
    // unstripped new stack would read as "frozen resource added" and refuse
    // the update — or worse, resurrect the resource the deployer declined.
    // Live declines apply AFTER the mutations, so a declined workload's service
    // account and capacity stay identical to the accepted render. Its grant is
    // scrubbed, which `permission_profiles_unchanged`'s gated exemption absorbs.
    let target_stack = crate::pending::strip_recorded_gate_declines(
        target_stack,
        &persisted_gate_answers,
        &frozen_gating,
        config.stack_settings.compute.as_mut(),
        current.platform,
    );

    let runner = alien_preflights::runner::PreflightRunner::new();

    let target_release_id = current
        .target_release
        .as_ref()
        .and_then(|release| release.release_id.as_deref());

    // Run deployment-time preflights: compatibility checks + mutations + runtime checks
    // Store the mutated stack to use for the actual update and for future compatibility checks.
    // The setup update authority is bound to the setup it was prepared for (the installed and
    // target setup digests the preflights compare), not to the release that recorded it: a newer
    // release needing the same setup may use it after that release's apply failed.
    let setup_update_authorization = current
        .runtime_metadata
        .as_ref()
        .and_then(|metadata| metadata.setup_update_authorization.as_ref());
    info!(
        authorization_present = setup_update_authorization.is_some(),
        authorization_release_id =
            setup_update_authorization.map(|authorization| authorization.release_id.as_str()),
        target_release_id,
        "setup update authorization recorded for the update"
    );
    let (mutated_stack, _deployment_summary, setup_update_authorized) = runner
        .run_deployment_time_preflights(
            target_stack.clone(),
            &stack_state,
            &config,
            &client_config,
            old_stack_for_comparison.as_deref(), // Pass old mutated stack for compatibility checks
            setup_update_authorization,
            service_provider.runtime_setup_authority(current.platform),
        )
        .await
        .context(ErrorData::PreflightChecksFailed)?;
    debug!(
        setup_update_authorized,
        "evaluated setup update authorization"
    );

    info!("Deployment-time preflight checks completed successfully");

    // Drop gated live resources whose input says no — after the mutations,
    // at the boundary where the executor's desired set is built. For a live
    // gate this strip is what applies an input edit: the resource enters or
    // leaves the desired stack here, and the executor's create/delete
    // planning provisions or deprovisions it. Dependents share their
    // dependency's gate, so the strip stays closed.
    crate::pending::audit_live_gate_transitions(
        &mutated_stack,
        &stack_state,
        &config.input_values,
        &persisted_gate_answers,
        &frozen_gating,
        target_release_id,
        current.platform,
    );
    // A frozen identity that is new in this release and unused while its gate is off passed the
    // frozen-compatibility check as not an addition. It is not installed, and setup owns it, so
    // the executor must not plan to create it with runtime credentials. One setup already
    // installed stays in the target. This is where the executor's target is pruned: the stack
    // stored below as `pending_prepared_stack` is what `handle_updating` plans from. The list is
    // taken before the strip, because the strip removes the gated users the excuse is judged by.
    let nothing_installed = Stack::new(mutated_stack.id.clone()).build();
    let unused_identities = alien_preflights::compatibility::unused_frozen_additions(
        old_stack_for_comparison
            .as_deref()
            .unwrap_or(&nothing_installed),
        &mutated_stack,
        &config,
        current.platform,
    )
    .into_iter()
    .filter(|id| !existing_resource_ids.contains(id))
    .collect::<Vec<_>>();
    let target_ids: HashSet<String> = mutated_stack.resources.keys().cloned().collect();
    let mut mutated_stack = crate::pending::strip_declined_live_resources(
        mutated_stack,
        &config.input_values,
        &persisted_gate_answers,
        &frozen_gating,
        current.platform,
    )?;
    alien_core::remove_declined_live_resources(&mut mutated_stack, &unused_identities);
    let installed_pools = crate::idle_pools::with_pools_at_zero(
        old_stack_for_comparison
            .as_deref()
            .unwrap_or(&nothing_installed),
        &stack_state,
    );
    crate::idle_pools::lower_idle_pools(
        &mut mutated_stack,
        current.platform,
        Some(crate::idle_pools::InstalledPools {
            stack: &installed_pools,
            target_ids: &target_ids,
        }),
    );
    // The update installs nothing for a frozen input reference that resolves to no value; the
    // recorded target must not keep it (a later answer listing values would compare equal).
    alien_preflights::compatibility::resolve_empty_frozen_input_references(
        old_stack_for_comparison
            .as_deref()
            .unwrap_or(&nothing_installed),
        &mut mutated_stack,
        &config,
    );

    if current.runtime_metadata.as_ref().is_some_and(|metadata| {
        metadata.initial_setup_authority == InitialSetupAuthority::DirectSetup
    }) {
        // With nothing installed to compare against, every scaffolded resource and Frozen GCP
        // sandbox counts as new.
        let nothing_installed = Stack::new(mutated_stack.id.clone()).build();
        let nothing_recorded = BTreeMap::new();
        let nothing_recorded_gcp = BTreeMap::new();
        refuse_changes_requiring_setup(
            &client_config,
            old_stack_for_comparison
                .as_deref()
                .unwrap_or(&nothing_installed),
            current
                .runtime_metadata
                .as_ref()
                .map_or(&nothing_recorded, |metadata| &metadata.setup_scaffolding),
            current
                .runtime_metadata
                .as_ref()
                .map_or(&nothing_recorded_gcp, |metadata| {
                    &metadata.gcp_sandbox_scaffolding
                }),
            &stack_state,
            &mutated_stack,
            current.platform,
        )?;
    }

    crate::disk_loss::refuse_dropping_disks(&stack_state, &mutated_stack)?;

    // Store the mutated stack in runtime_metadata for future compatibility checks
    let pending_prepared_release_id = target_release_id.map(str::to_string);
    let mut runtime_metadata = current.runtime_metadata.unwrap_or_default();
    runtime_metadata.pending_prepared_stack = Some(mutated_stack);
    runtime_metadata.pending_prepared_release_id = pending_prepared_release_id;
    runtime_metadata.persisted_gate_answers = persisted_gate_answers;

    // Transition to Updating
    next.status = DeploymentStatus::Updating;
    next.stack_state = Some(stack_state);
    next.error = None;
    next.runtime_metadata = Some(runtime_metadata);

    Ok(DeploymentStepResult {
        state: next,
        suggested_delay_ms: None,
        update_heartbeat: false,
        heartbeats: vec![],
        observed_inventory_batches: vec![],
    })
}

/// A direct setup's scaffolding and a Frozen GCP sandbox's template are made with the
/// deployer's credentials, which an update does not hold; applying the update anyway would serve
/// a sandbox without them, such as a newly denied one with open egress.
fn refuse_changes_requiring_setup(
    client_config: &alien_core::ClientConfig,
    installed_stack: &Stack,
    records: &BTreeMap<String, SetupScaffolding>,
    gcp_records: &BTreeMap<String, alien_core::GcpSandboxScaffolding>,
    stack_state: &StackState,
    target_stack: &Stack,
    platform: Platform,
) -> Result<()> {
    let changes = alien_infra::setup_scaffolding::changes_requiring_setup(
        client_config,
        installed_stack,
        records,
        gcp_records,
        stack_state,
        target_stack,
        platform,
    )
    .context(ErrorData::StackExecutionFailed {
        message: "Failed to compare the release with the deployment's setup scaffolding"
            .to_string(),
    })?;
    if changes.is_empty() {
        return Ok(());
    }
    Err(AlienError::new(
        alien_preflights::error::ErrorData::SetupRequired {
            message: format!(
                "{}. Run the deployment's setup again with the updated stack, using the \
             credentials that set it up",
                changes.join("; ")
            ),
            data_changes: Vec::new(),
        },
    ))
    .context(ErrorData::PreflightChecksFailed)
}

/// Handle Updating status (update live resources)
///
/// This step:
/// 1. Uses the prepared stack from runtime_metadata (mutated in UpdatePending phase)
/// 2. Executes one deployment step for live resources only
/// 3. Updates stack state with the result
/// 4. Transitions to Running when complete
///
/// Note: Stack settings are updated during UpdatePending phase and should not change mid-update.
pub async fn handle_updating(
    current: DeploymentState,
    mut config: DeploymentConfig,
    client_config: alien_core::ClientConfig,
    service_provider: std::sync::Arc<dyn alien_infra::PlatformServiceProvider>,
) -> Result<DeploymentStepResult> {
    info!("Handling Updating status");
    config.release_statements = crate::helpers::release_statements(current.target_release.as_ref());

    // Clone current first before moving any fields
    let mut next = current.clone();

    // Stack state is required
    let stack_state = current.stack_state.ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: "Stack state required for updating".to_string(),
        })
    })?;

    // Get runtime metadata (must exist from UpdatePending phase)
    let mut runtime_metadata = current.runtime_metadata.ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: "Runtime metadata with prepared stack required for updating".to_string(),
        })
    })?;

    // A deployment that waits for a secret never converges, so the check for a newer target
    // after convergence would never run. Take the newer release now: prepare it from
    // UpdatePending, as a superseded failure does. What the wait installed stays installed.
    if current.status == DeploymentStatus::WaitingForSecrets {
        let waiting_release_id = runtime_metadata.pending_prepared_release_id.as_ref();
        let target_release_id = next
            .target_release
            .as_ref()
            .and_then(|release| release.release_id.as_ref());
        if let (Some(waiting), Some(target)) = (waiting_release_id, target_release_id) {
            if waiting != target {
                info!(
                    waiting_release_id = %waiting,
                    target_release_id = %target,
                    "A newer release arrived while waiting for secrets; preparing it"
                );
                adopt_applied_setup(&mut runtime_metadata);
                runtime_metadata.pending_prepared_stack = None;
                runtime_metadata.pending_prepared_release_id = None;
                runtime_metadata.resources_waiting_for_secrets.clear();
                next.status = DeploymentStatus::UpdatePending;
                next.error = None;
                next.stack_state = Some(stack_state);
                next.runtime_metadata = Some(runtime_metadata);
                return Ok(DeploymentStepResult {
                    state: next,
                    suggested_delay_ms: None,
                    update_heartbeat: false,
                    heartbeats: vec![],
                    observed_inventory_batches: vec![],
                });
            }
        }
    }

    // A newer target while every in-progress resource only waits in a state its controller
    // marked interruptible: prepare the newer target now, as a superseded failure does, and
    // let the executor re-enter those resources with the new config. Any other in-progress
    // resource finishes first, as before. This includes a promote back to the current release.
    if current.status == DeploymentStatus::Updating {
        let waiting_release_id = runtime_metadata.pending_prepared_release_id.as_ref();
        let target_release_id = next
            .target_release
            .as_ref()
            .and_then(|release| release.release_id.as_ref());
        if let (Some(waiting), Some(target)) = (waiting_release_id, target_release_id) {
            if waiting != target && update_waits_only_in_interruptible_states(&stack_state) {
                info!(
                    waiting_release_id = %waiting,
                    target_release_id = %target,
                    "A newer release arrived while the update waits in an interruptible state; preparing it"
                );
                adopt_applied_setup(&mut runtime_metadata);
                runtime_metadata.pending_prepared_stack = None;
                runtime_metadata.pending_prepared_release_id = None;
                next.status = DeploymentStatus::UpdatePending;
                next.error = None;
                next.stack_state = Some(stack_state);
                next.runtime_metadata = Some(runtime_metadata);
                return Ok(DeploymentStepResult {
                    state: next,
                    suggested_delay_ms: None,
                    update_heartbeat: false,
                    heartbeats: vec![],
                    observed_inventory_batches: vec![],
                });
            }
        }
    }

    // Use the prepared stack from UpdatePending phase (already mutated)
    let mut target_stack = runtime_metadata
        .pending_prepared_stack
        .clone()
        .ok_or_else(|| {
            AlienError::new(ErrorData::MissingConfiguration {
                message: "Pending prepared stack not found in runtime metadata".to_string(),
            })
        })?;

    // Frozen resources omitted by a newer release remain setup-owned and must
    // not be deleted by an ordinary update. Keep their installed definitions
    // in the execution target while allowing explicitly runtime-managed frozen
    // resources (ComputeCluster capacity and, on AWS, Google Cloud and Azure, a
    // same-architecture machine type) to reconcile changed configuration through their management
    // controller. A frozen service account that only lost permissions keeps its
    // installed definition too.
    // Only what is still installed is kept. Once setup has deleted an omitted
    // resource or rewritten a narrowed account (an imported setup re-imports the
    // result), keeping the old definition would make the update recreate the
    // resource or rewrite the account without setup authority.
    if let Some(installed_stack) = runtime_metadata.prepared_stack.as_ref() {
        for (resource_id, entry) in installed_stack.resources() {
            if entry.lifecycle != ResourceLifecycle::Frozen {
                continue;
            }
            let installed_state = stack_state
                .resources
                .get(resource_id)
                .filter(|state| state.status != ResourceStatus::Deleted);
            // For an account the installed role is what the controller compares the target
            // with, so its recorded definition decides: any difference from it is an IAM write
            // on the workload role, which setup alone may make. The baseline can differ from
            // the record (an earlier narrowing, captured metadata).
            let keep_installed = match target_stack.resources.get(resource_id) {
                None => installed_state.is_some(),
                Some(target) => installed_state.is_some_and(|state| {
                    alien_preflights::compatibility::narrowing::service_account_narrowed(
                        &target_stack,
                        &state.config,
                        &target.config,
                    )
                }),
            };
            if keep_installed {
                let mut retained = entry.clone();
                if let Some(state) = installed_state {
                    if target_stack.resources.contains_key(resource_id) {
                        retained.config = state.config.clone();
                    }
                }
                if let Some(target) = target_stack.resources.get(resource_id) {
                    retained.display_name = target.display_name.clone();
                    retained.description = target.description.clone();
                    // Retain setup-approved grants, but keep the freshly prepared
                    // ordering edges. Re-import may have installed those already.
                    retained.dependencies = target.dependencies.clone();
                }
                target_stack.resources.insert(resource_id.clone(), retained);
            }
        }
    }
    // A grant the release no longer asks for also drops the edge from the resource it covered
    // to the identity (a vault or storage that carried the grant). The identity keeps the grant
    // until setup, so the edge stays too: removing it would plan an update of a setup-owned
    // resource, which runtime may not apply. Only edges the state still records and whose
    // identity is still in the target; once setup re-imported the result, the state has none to
    // restore.
    let leftover = runtime_metadata
        .prepared_stack
        .as_ref()
        .is_some_and(|installed| {
            !alien_preflights::compatibility::narrowing::leftover_grants(installed, &target_stack)
                .is_empty()
        });
    if leftover {
        let identities: HashSet<String> = target_stack
            .resources()
            .filter(|(_, entry)| {
                entry
                    .config
                    .downcast_ref::<alien_core::ServiceAccount>()
                    .is_some()
            })
            .map(|(id, _)| id.clone())
            .collect();
        for (resource_id, entry) in target_stack.resources.iter_mut() {
            if entry.lifecycle != ResourceLifecycle::Frozen {
                continue;
            }
            let Some(recorded) = stack_state
                .resources
                .get(resource_id)
                .filter(|state| state.status != ResourceStatus::Deleted)
            else {
                continue;
            };
            let resource_type = entry.config.resource_type();
            for dependency in &recorded.dependencies {
                if identities.contains(dependency.id())
                    && StackExecutor::grant_edge(
                        resource_type.as_ref(),
                        dependency.resource_type().as_ref(),
                    )
                    && !entry.dependencies.contains(dependency)
                {
                    entry.dependencies.push(dependency.clone());
                }
            }
        }
    }
    // The effective target is the new durable baseline. Persist it before
    // executor-only environment injection so a second release that also omits
    // a setup-owned resource cannot lose ownership information and delete it.
    runtime_metadata.pending_prepared_stack = Some(target_stack.clone());
    // Check the deployer secret slots first: which are filled decides how
    // workloads read them (see inject_environment_variables).
    crate::helpers::refresh_deployer_secrets(
        current.status,
        &mut runtime_metadata,
        &target_stack,
        &stack_state,
        &client_config,
        &config,
        current.platform,
    )
    .await?;

    // Inject environment variables into the prepared stack
    let injected_deployer_secrets = crate::helpers::inject_environment_variables(
        &mut target_stack,
        &config,
        current.platform,
        &runtime_metadata.deployer_secrets,
    )?;

    // Inject OTLP monitoring env vars if monitoring is configured
    if let Some(monitoring) = &config.monitoring {
        crate::helpers::inject_monitoring_environment_variables(
            &mut target_stack,
            monitoring,
            current.platform,
        )?;
    }

    // Sync secrets to vault before updating workload resources.
    // The vault is Running and secrets may have been updated
    // This checks the hash and only syncs if needed
    info!("Syncing secrets to vault before updating managed resources");
    let synced = crate::helpers::sync_secrets_to_vault(
        &target_stack,
        &stack_state,
        &client_config,
        &config,
        &mut runtime_metadata,
    )
    .await?;

    if synced {
        info!("Secrets synced successfully");
    } else {
        debug!("Secrets already synced, continuing with update");
    }

    // A required deployer secret the customer has not written holds the resources that
    // read it, and what depends on them. Everything else keeps updating; held resources
    // that are running keep serving their installed release.
    let blocking = crate::helpers::deployer_secrets_blocking_start(
        &target_stack,
        &config,
        current.platform,
        &runtime_metadata.deployer_secrets,
    );
    let held = crate::helpers::resources_held_for_missing_secrets(
        &target_stack,
        &injected_deployer_secrets,
        &blocking,
    );
    let missing_secrets_summary = blocking
        .iter()
        .map(|report| report.summary())
        .collect::<Vec<_>>()
        .join(", ");
    if held.is_empty() {
        runtime_metadata.resources_waiting_for_secrets.clear();
        // No required secret is missing (or nothing reads it), so a wait recorded by an
        // earlier step no longer describes this deployment. Clear it here: a step that is
        // still in progress carries the previous error forward otherwise.
        next.error = None;
    } else {
        info!(summary = %missing_secrets_summary, held = ?held, "Waiting for deployer secrets before updating the resources that read them");
    }

    // Resources the target release removes belong to the current release, so they are deleted
    // with its interceptors.
    let removed_resources_service_provider =
        crate::helpers::current_release_provider(&next, &service_provider)?;
    let registry = crate::helpers::resource_registry(&next, &service_provider)?;
    let executor = StackExecutor::builder(&target_stack, client_config)
        .deployment_config(&config)
        .resource_registry(registry)
        .maybe_rollout_id(
            current
                .target_release
                .as_ref()
                .and_then(|release| release.release_id.clone()),
        )
        .resume_unchanged_failed_resources(true)
        .running_resource_policy(RunningResourcePolicy::OptIn)
        .lifecycle_filter(vec![ResourceLifecycle::Live, ResourceLifecycle::Frozen])
        .held_resources(held.iter().cloned().collect())
        .service_provider(service_provider)
        .removed_resources_service_provider(removed_resources_service_provider)
        .build()
        .context(ErrorData::StackExecutionFailed {
            message: "Failed to create stack executor for update".to_string(),
        })?;

    // Captured before stepping: completion is judged over exactly what this executor
    // reconciles, so the two cannot disagree about which resources are in scope.
    let reconciled_ids = executor.tracked_resource_ids();

    // Execute one step
    let mut step_result =
        executor
            .step(stack_state)
            .await
            .context(ErrorData::StackExecutionFailed {
                message: "Failed to execute update step".to_string(),
            })?;

    prune_deprovisioned_resources(
        &mut step_result.next_state,
        &target_stack,
        current
            .target_release
            .as_ref()
            .map(|release| &release.stack),
    );

    // Compute the stack status from the resulting state
    let pending_deletions = executor
        .pending_deletions(&step_result.next_state)
        .context(ErrorData::StackExecutionFailed {
            message: "Failed to determine outstanding deletions".to_string(),
        })?;
    let pending_recovery_updates = executor
        .pending_recovery_updates(&step_result.next_state)
        .context(ErrorData::StackExecutionFailed {
            message: "Failed to determine outstanding recovery updates".to_string(),
        })?;
    let stack_status = compute_update_status(
        &step_result.next_state,
        &target_stack,
        &reconciled_ids,
        &pending_deletions,
        &pending_recovery_updates,
    )?;

    // Check if update is complete
    let waiting_for_machines =
        machines_deployment_has_zero_machines(current.platform, &step_result.next_state);

    let result = if !held.is_empty() && stack_status != StackStatus::Failure {
        // Held resources keep the update from completing. Everything else has been
        // stepped; an unrelated failure is not hidden behind the wait (it falls through).
        let mut heartbeats = step_result.heartbeats;
        let untouched =
            untouched_heartbeats(&executor, &mut step_result.next_state, &heartbeats).await;
        heartbeats.extend(untouched);
        next.status = DeploymentStatus::WaitingForSecrets;
        next.stack_state = Some(step_result.next_state);
        next.error = Some(
            AlienError::new(ErrorData::DeployerSecretsMissing {
                summary: missing_secrets_summary,
            })
            .into_generic(),
        );
        runtime_metadata.resources_waiting_for_secrets = held.into_iter().collect();
        next.runtime_metadata = Some(runtime_metadata);

        DeploymentStepResult {
            state: next,
            suggested_delay_ms: Some(step_result.suggested_delay_ms.unwrap_or(30_000).min(30_000)),
            update_heartbeat: false,
            heartbeats,
            observed_inventory_batches: vec![],
        }
    } else if waiting_for_machines {
        info!("Machines update is waiting for the first machine to join");

        let mut heartbeats = step_result.heartbeats;
        let untouched =
            untouched_heartbeats(&executor, &mut step_result.next_state, &heartbeats).await;
        heartbeats.extend(untouched);
        next.status = DeploymentStatus::WaitingForMachines;
        next.stack_state = Some(step_result.next_state);
        next.error = None;
        next.runtime_metadata = Some(runtime_metadata);

        DeploymentStepResult {
            state: next,
            suggested_delay_ms: Some(30_000),
            update_heartbeat: false,
            heartbeats,
            observed_inventory_batches: vec![],
        }
    } else if stack_status == StackStatus::Running {
        next.stack_state = Some(step_result.next_state);
        next.error = None;
        // The converged stack is the installed baseline either way.
        let installed = runtime_metadata.prepared_stack.take();
        runtime_metadata.prepared_stack = runtime_metadata.pending_prepared_stack.take();
        // The identities still hold the grants a narrowing release dropped, so the baseline
        // keeps them until setup: a later release that asks for them again compares equal, and
        // one that asks for anything else is a real addition.
        if let (Some(installed), Some(converged)) =
            (installed.as_ref(), runtime_metadata.prepared_stack.as_mut())
        {
            if !alien_preflights::compatibility::narrowing::leftover_grants(installed, converged)
                .is_empty()
            {
                for (name, profile) in &installed.permissions.profiles {
                    if converged.permissions.profiles.get(name).is_some_and(|new| {
                        new != profile
                            && alien_preflights::compatibility::narrowing::profile_narrowed(
                                profile, new,
                            )
                    }) {
                        converged
                            .permissions
                            .profiles
                            .insert(name.clone(), profile.clone());
                    }
                }
            }
        }
        let converged_release_id = runtime_metadata.pending_prepared_release_id.take();
        let target_release_id = next
            .target_release
            .as_ref()
            .and_then(|release| release.release_id.clone());

        // A state prepared before the release was recorded has no id and keeps
        // the old behavior.
        if converged_release_id.is_some() && converged_release_id != target_release_id {
            info!(
                converged_release_id = ?converged_release_id,
                target_release_id = ?target_release_id,
                "Update converged on a superseded release; preparing the newer target"
            );
            // The converged release is what is installed now, even if the newer
            // target later fails. Its prepared stack stands in for the release
            // stack, which this state no longer holds.
            next.current_release = Some(ReleaseInfo {
                release_id: converged_release_id,
                version: None,
                description: None,
                stack: runtime_metadata.prepared_stack.clone().ok_or_else(|| {
                    AlienError::new(ErrorData::MissingConfiguration {
                        message: "Pending prepared stack not found in runtime metadata".to_string(),
                    })
                })?,
                signed: None,
                signer_lists: Vec::new(),
            });
            next.status = DeploymentStatus::UpdatePending;
            next.runtime_metadata = Some(runtime_metadata);
        } else {
            info!("Update completed successfully, transitioning to Running");

            next.status = DeploymentStatus::Running;
            runtime_metadata.setup_update_authorization = None;
            next.runtime_metadata = Some(runtime_metadata);
            // Promote target to current: update successful
            next.current_release = next.target_release.clone();
            next.target_release = None;
        }

        DeploymentStepResult {
            state: next,
            suggested_delay_ms: None,
            update_heartbeat: false,
            heartbeats: vec![],
            observed_inventory_batches: vec![],
        }
    } else if stack_status == StackStatus::Failure {
        info!("Update failed");

        let failed_resources: Vec<(String, String)> = step_result
            .next_state
            .resources
            .values()
            .filter(|r| !pending_recovery_updates.contains(r.config.id()))
            .filter(|r| {
                matches!(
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

        crate::helpers::interrupt_in_progress_resources(&mut next_state, &failed_refs, None)?;

        let setup_required = crate::helpers::setup_required_error(&next_state);
        let failed_release_id = runtime_metadata.pending_prepared_release_id.clone();
        let target_release_id = next
            .target_release
            .as_ref()
            .and_then(|release| release.release_id.clone());
        // A newer release became the target while this stack was applying. Stopping here
        // would report the superseded release's failure as the newer one's and leave the
        // newer one unapplied until someone retries. Prepare it instead, as a retry would.
        // A failure that waits for setup keeps waiting for it, and nothing an explicit
        // retry unlocks (a denied replace) is unlocked here. A stack prepared before the
        // release was recorded has no id and keeps the old behavior.
        let superseded = match (&failed_release_id, &target_release_id) {
            (Some(failed), Some(next_release))
                if failed != next_release && setup_required.is_none() =>
            {
                Some((failed.clone(), next_release.clone()))
            }
            _ => None,
        };
        if let Some((failed_release_id, next_release_id)) = superseded {
            info!(
                failed_release_id = %failed_release_id,
                next_release_id = %next_release_id,
                "Update of a superseded release failed; preparing the newer target"
            );
            let superseded_failure = ErrorData::SupersededUpdateFailed {
                failed_release_id,
                next_release_id,
            };
            // Keep the superseded release's resource errors under it, not under the newer
            // release. This deployment-level error is the headline until the newer release
            // starts applying.
            let failure =
                match crate::helpers::create_aggregated_error_from_stack_state(&next_state) {
                    Some(resource_errors) => resource_errors.context(superseded_failure),
                    None => AlienError::new(superseded_failure),
                };
            // The failed stack's live resources were never installed: the current release and
            // the live baseline stay as they were. An applied setup import is installed, and
            // its frozen set becomes the baseline. Drop the prepared stack, so nothing that
            // checks for a pending stack sees the superseded one.
            adopt_applied_setup(&mut runtime_metadata);
            runtime_metadata.pending_prepared_stack = None;
            runtime_metadata.pending_prepared_release_id = None;
            next.status = DeploymentStatus::UpdatePending;
            next.error = Some(failure.into_generic());
            next.stack_state = Some(next_state);
            next.runtime_metadata = Some(runtime_metadata);
            return Ok(DeploymentStepResult {
                state: next,
                suggested_delay_ms: None,
                update_heartbeat: false,
                heartbeats: vec![],
                observed_inventory_batches: vec![],
            });
        }

        // A failure that waits for setup says setup is incomplete, so nothing is adopted.
        if setup_required.is_none() {
            adopt_applied_setup(&mut runtime_metadata);
        }
        next.status = DeploymentStatus::UpdateFailed;
        next.error = setup_required.map(AlienError::into_generic);
        next.stack_state = Some(next_state);
        next.runtime_metadata = Some(runtime_metadata);

        DeploymentStepResult {
            state: next,
            suggested_delay_ms: None,
            update_heartbeat: false,
            heartbeats: vec![],
            observed_inventory_batches: vec![],
        }
    } else {
        // Still in progress
        let mut heartbeats = step_result.heartbeats;
        let untouched =
            untouched_heartbeats(&executor, &mut step_result.next_state, &heartbeats).await;
        heartbeats.extend(untouched);
        next.status = DeploymentStatus::Updating;
        next.stack_state = Some(step_result.next_state);
        next.runtime_metadata = Some(runtime_metadata);

        DeploymentStepResult {
            state: next,
            // An update held open for outstanding work can step nothing this pass and so
            // suggest no delay; without a floor that is a hot loop against cloud APIs.
            suggested_delay_ms: step_result.suggested_delay_ms.or(Some(5_000)),
            update_heartbeat: false,
            heartbeats,
            observed_inventory_batches: vec![],
        }
    };

    Ok(result)
}

/// Handle UpdateFailed status - accept a retry request and re-run preflights
///
/// This step:
/// 1. Checks if retry_requested flag is set
/// 2. Transitions back to UpdatePending to re-run preflights
/// 3. Clears the retry marker
///
/// Note: We transition to UpdatePending (not Updating) because update failures
/// might indicate compatibility issues that preflights should re-validate.
pub async fn handle_update_failed(
    current: DeploymentState,
    _target_stack: Stack,
    _config: DeploymentConfig,
    _client_config: alien_core::ClientConfig,
    _service_provider: std::sync::Arc<dyn alien_infra::PlatformServiceProvider>,
) -> Result<DeploymentStepResult> {
    info!("Handling UpdateFailed status");

    // Clone current first before moving any fields
    let mut next = current.clone();

    // Check if retry was requested
    if !current.retry_requested {
        info!("No retry requested, staying in UpdateFailed status");
        return Ok(DeploymentStepResult {
            state: current,
            suggested_delay_ms: None,
            update_heartbeat: false,
            heartbeats: vec![],
            observed_inventory_batches: vec![],
        });
    }

    info!("Re-running preflights before retrying the update");

    let mut stack_state = current.stack_state.ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: "Stack state required for retry".to_string(),
        })
    })?;

    // A replace whose delete was denied waits for this explicit retry.
    let retried_replaces = alien_infra::allow_denied_replaces_to_retry(&mut stack_state);
    if !retried_replaces.is_empty() {
        info!(resources = ?retried_replaces, "Retrying replaces whose delete was denied");
    }

    // Do not restore failed controller checkpoints before preflights have built
    // the exact desired stack. A corrective release may change the resource
    // that failed; resuming its old polling checkpoint here would make that
    // checkpoint Provisioning again, causing the executor to defer the new
    // configuration. The executor resumes only unchanged failed resources once
    // mutations and runtime environment injection are complete.

    // Transition back to UpdatePending to re-run preflights
    next.status = DeploymentStatus::UpdatePending;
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

/// Drop the terminally deleted entries of gate-declined resources.
///
/// A declined resource is still declared by the release, so a later
/// re-enable must start from a clean slate rather than a `Deleted`
/// tombstone the executor would have to reconcile. Resources REMOVED from
/// the release keep their tombstone — it is the executor's deletion record,
/// and the update-status computation already ignores it. Destroy flows keep
/// their `Deleted` entries too — they never pass through the update handler.
fn prune_deprovisioned_resources(
    state: &mut StackState,
    target_stack: &Stack,
    release_stack: Option<&Stack>,
) {
    state.resources.retain(|resource_id, resource_state| {
        resource_state.status != ResourceStatus::Deleted
            || target_stack.resources.contains_key(resource_id)
            || !release_stack
                .and_then(|stack| stack.resources.get(resource_id))
                .is_some_and(|entry| entry.enabled_when.is_some())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_core::{
        Kv, Resource, ResourceLifecycle, ResourceRef, StackResourceState, Storage, Worker,
        WorkerCode,
    };

    #[tokio::test]
    async fn local_frozen_update_preserves_existing_storage() {
        use alien_core::{
            ClientConfig, EnvironmentVariablesSnapshot, ExternalBindings, RuntimeMetadata,
            StackSettings, Storage,
        };
        let directory = tempfile::tempdir().unwrap();
        let bindings = alien_local::LocalBindingsProvider::new(directory.path()).unwrap();
        let services = std::sync::Arc::new(
            alien_infra::DefaultPlatformServiceProvider::with_local_bindings(bindings.clone()),
        );
        let client = ClientConfig::Local {
            state_directory: directory.path().to_string_lossy().into_owned(),
        };
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(ExternalBindings::default())
            .allow_frozen_changes(false)
            .build();
        let installed = Stack::new("local-update".to_string())
            .add(
                Storage::new("existing".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let initial_state =
            StackState::with_resource_prefix(Platform::Local, "persistent".to_string());
        let prepared = alien_preflights::runner::PreflightRunner::new()
            .run_deployment_time_preflights(
                installed.clone(),
                &initial_state,
                &config,
                &client,
                None,
                None,
                Some(InitialSetupAuthority::DirectSetup),
            )
            .await
            .unwrap()
            .0;
        let executor = StackExecutor::builder(&prepared, client.clone())
            .deployment_config(&config)
            .service_provider(services.clone())
            .build()
            .unwrap();
        let created = executor.run_until_synced(initial_state).await;
        assert!(created.success, "{:?}", created.error);
        let marker = bindings
            .storage_manager()
            .get_storage_path("existing")
            .unwrap()
            .join("retained.txt");
        std::fs::write(&marker, b"retained across setup changes").unwrap();
        let target = Stack::new("local-update".to_string())
            .add(
                Storage::new("existing".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .add(
                Storage::new("added".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let release = |stack: Stack, id: &str| ReleaseInfo {
            release_id: Some(id.to_string()),
            version: None,
            description: None,
            stack,
            signed: None,
            signer_lists: Vec::new(),
        };
        let current = DeploymentState {
            status: DeploymentStatus::UpdatePending,
            platform: Platform::Local,
            current_release: Some(release(installed, "rel_installed")),
            target_release: Some(release(target.clone(), "rel_target")),
            stack_state: Some(created.final_state),
            error: None,
            environment_info: None,
            runtime_metadata: Some(RuntimeMetadata {
                initial_setup_authority: InitialSetupAuthority::DirectSetup,
                prepared_stack: Some(prepared),
                ..Default::default()
            }),
            retry_requested: false,
            protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        };
        let mut current = handle_update_pending(
            current,
            target,
            config.clone(),
            client.clone(),
            services.clone(),
        )
        .await
        .unwrap()
        .state;
        for _ in 0..20 {
            if current.status == DeploymentStatus::Running {
                break;
            }
            current = handle_updating(current, config.clone(), client.clone(), services.clone())
                .await
                .unwrap()
                .state;
        }
        assert_eq!(current.status, DeploymentStatus::Running);
        assert_eq!(
            std::fs::read(marker).unwrap(),
            b"retained across setup changes"
        );
        assert!(bindings
            .storage_manager()
            .get_storage_path("added")
            .unwrap()
            .is_dir());
        assert_eq!(current.stack_state.unwrap().resource_prefix, "persistent");
    }

    /// A workload that keeps several secrets while one is removed, prepared by the real
    /// mutations for both releases (the installed one as setup prepared it, with no state;
    /// the update against the recorded state). The release runs without setup, a release that
    /// also adds a secret waits for it.
    mod secret_removal_end_to_end {
        use super::super::*;
        use alien_aws_clients::{AwsClientConfig, AwsClientConfigExt as _};
        use alien_core::{
            AwsServiceOverrides, ClientConfig, DeploymentState, EnvironmentVariablesSnapshot,
            ExternalBindings, PermissionProfile, ReleaseInfo, ResourceSpec, RuntimeMetadata,
            StackInputDefinition, StackInputEnvironmentMapping, StackInputKind, StackInputProvider,
            StackResourceState, StackSettings, Worker, WorkerCode,
        };

        fn stack(secrets: &[&str]) -> Stack {
            let mut stack = Stack::new("acme".to_string())
                .add(
                    Worker::new("api".to_string())
                        .code(WorkerCode::Image {
                            image: "test:latest".to_string(),
                        })
                        .permissions("api".to_string())
                        .build(),
                    ResourceLifecycle::Live,
                )
                .build();
            stack
                .permissions
                .profiles
                .insert("api".to_string(), PermissionProfile::new());
            stack.inputs = secrets
                .iter()
                .map(|id| StackInputDefinition {
                    id: id.to_string(),
                    kind: StackInputKind::Secret,
                    when: None,
                    provided_by: vec![StackInputProvider::Deployer],
                    required: true,
                    label: id.to_string(),
                    description: "A secret".to_string(),
                    placeholder: None,
                    default: None,
                    platforms: None,
                    validation: None,
                    generate: None,
                    env: vec![StackInputEnvironmentMapping {
                        name: id.to_uppercase(),
                        target_resources: Some(vec!["api".to_string()]),
                        var_type: None,
                    }],
                })
                .collect();
            stack
        }

        fn config() -> DeploymentConfig {
            DeploymentConfig::builder()
                .stack_settings(StackSettings::default())
                .environment_variables(EnvironmentVariablesSnapshot {
                    variables: vec![],
                    hash: String::new(),
                    created_at: String::new(),
                })
                .external_bindings(ExternalBindings::default())
                .allow_frozen_changes(false)
                .build()
        }

        async fn client() -> (ClientConfig, httpmock::MockServer) {
            let server = httpmock::MockServer::start_async().await;
            server
                .mock_async(|when, then| {
                    when.method(httpmock::Method::POST);
                    then.status(200).body("{}");
                })
                .await;
            let client = ClientConfig::Aws(Box::new(AwsClientConfig {
                service_overrides: Some(AwsServiceOverrides {
                    endpoints: [("servicequotas".into(), server.base_url())].into(),
                }),
                ..AwsClientConfig::mock()
            }));
            (client, server)
        }

        async fn update(installed: Stack, target: Stack) -> Result<DeploymentStepResult> {
            update_after(installed, target).await
        }

        async fn update_after(installed: Stack, target: Stack) -> Result<DeploymentStepResult> {
            let (client, _server) = client().await;
            let state = StackState::with_resource_prefix(Platform::Aws, "test".to_string());
            let prepared = alien_preflights::runner::PreflightRunner::new()
                .run_deployment_time_preflights(
                    installed.clone(),
                    &state,
                    &config(),
                    &client,
                    None,
                    None,
                    Some(InitialSetupAuthority::DirectSetup),
                )
                .await
                .expect("the installed stack passes preflights")
                .0;
            // Setup created the frozen resources: record them as installed.
            let mut recorded = state;
            for (id, entry) in prepared.resources() {
                if entry.lifecycle == ResourceLifecycle::Frozen {
                    let mut resource = StackResourceState::new_pending(
                        entry.config.resource_type().to_string(),
                        entry.config.clone(),
                        Some(ResourceLifecycle::Frozen),
                        entry.dependencies.clone(),
                    );
                    resource.status = ResourceStatus::Running;
                    // Created by setup: Alien holds controller state for it.
                    resource.internal_state = Some(serde_json::json!({ "state": "ready" }));
                    recorded.resources.insert(id.clone(), resource);
                }
            }
            let release = |stack: Stack, id: &str| ReleaseInfo {
                release_id: Some(id.to_string()),
                version: None,
                description: None,
                stack,
                signed: None,
                signer_lists: Vec::new(),
            };
            handle_update_pending(
                DeploymentState {
                    status: DeploymentStatus::UpdatePending,
                    platform: Platform::Aws,
                    current_release: Some(release(installed, "rel_installed")),
                    target_release: Some(release(target.clone(), "rel_target")),
                    stack_state: Some(recorded),
                    error: None,
                    environment_info: None,
                    runtime_metadata: Some(RuntimeMetadata {
                        initial_setup_authority: InitialSetupAuthority::ImportedHandoff,
                        prepared_stack: Some(prepared),
                        ..Default::default()
                    }),
                    retry_requested: false,
                    protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                },
                target,
                config(),
                client,
                std::sync::Arc::new(alien_infra::DefaultPlatformServiceProvider::default()),
            )
            .await
        }

        #[tokio::test]
        async fn removing_one_of_eight_secrets_runs_and_swapping_one_waits_for_setup() {
            let eight = ["a", "b", "c", "d", "e", "f", "g", "h"];
            let seven = ["a", "b", "c", "e", "f", "g", "h"];
            let result = update(stack(&eight), stack(&seven))
                .await
                .expect("removing one secret needs no setup");
            assert_eq!(result.state.status, DeploymentStatus::Updating);
            // The narrowing is named in the preflight warnings (covered in alien-preflights).

            // Execute the update on the frozen identities the real mutations produced, with a
            // client that has no endpoint to reach: a cloud call would fail the step. The
            // service account and the vault keep their recorded definitions, edges and state.
            let metadata = result.state.runtime_metadata.clone().unwrap();
            let keep = |stack: &Stack| {
                let mut stack = stack.clone();
                let kept: HashSet<String> = stack
                    .resources()
                    .filter(|(id, e)| {
                        e.lifecycle == ResourceLifecycle::Frozen
                            && (id.as_str() == alien_core::DEPLOYER_SECRETS_VAULT_ID
                                || e.config.resource_type().to_string() == "service-account")
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                stack.resources.retain(|id, _| kept.contains(id));
                // The secrets sync reads the parameter store; this step is about the plan.
                stack.inputs.clear();
                for entry in stack.resources.values_mut() {
                    entry.dependencies.retain(|d| kept.contains(&d.id));
                }
                stack
            };
            let baseline = keep(metadata.prepared_stack.as_ref().unwrap());
            let target = keep(metadata.pending_prepared_stack.as_ref().unwrap());
            assert_eq!(
                baseline.resources.len(),
                2,
                "{:?}",
                baseline.resources.keys().collect::<Vec<_>>()
            );
            let mut saved = StackState::with_resource_prefix(Platform::Aws, "test".into());
            for (id, entry) in baseline.resources() {
                let mut resource = StackResourceState::new_pending(
                    entry.config.resource_type().to_string(),
                    entry.config.clone(),
                    Some(ResourceLifecycle::Frozen),
                    entry.dependencies.clone(),
                );
                resource.status = ResourceStatus::Running;
                if entry.config.resource_type().to_string() == "service-account" {
                    let controller: alien_infra::AwsServiceAccountController =
                        serde_json::from_value(serde_json::json!({
                            "state": "ready",
                            "roleArn": "arn:aws:iam::123456789012:role/test-api-sa",
                            "roleName": "test-api-sa", "stackPermissionsApplied": true
                        }))
                        .unwrap();
                    resource
                        .set_internal_controller(Some(Box::new(controller)))
                        .unwrap();
                } else {
                    let controller: alien_infra::AwsVaultController =
                        serde_json::from_value(serde_json::json!({
                            "state": "ready", "accountId": "123456789012",
                            "region": "us-east-1", "vaultPrefix": "deployer-secrets"
                        }))
                        .unwrap();
                    resource
                        .set_internal_controller(Some(Box::new(controller)))
                        .unwrap();
                    resource.remote_binding_params = Some(
                        serde_json::to_value(alien_core::bindings::VaultBinding::parameter_store(
                            "test-deployer-secrets",
                        ))
                        .unwrap(),
                    );
                }
                saved.resources.insert(id.clone(), resource);
            }
            let before = saved.clone();
            // The reconcile loop runs again on the same recorded state: twice, same result.
            let state = DeploymentState {
                status: DeploymentStatus::Updating,
                platform: Platform::Aws,
                current_release: None,
                target_release: None,
                stack_state: Some(saved),
                error: None,
                environment_info: None,
                runtime_metadata: Some(alien_core::RuntimeMetadata {
                    initial_setup_authority: InitialSetupAuthority::ImportedHandoff,
                    prepared_stack: Some(baseline),
                    pending_prepared_stack: Some(target),
                    ..Default::default()
                }),
                retry_requested: false,
                protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            };
            for round in 1..=2 {
                let executed = handle_updating(
                    state.clone(),
                    config(),
                    ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
                    std::sync::Arc::new(alien_infra::MockPlatformServiceProvider::new()),
                )
                .await
                .unwrap();
                assert_eq!(
                    executed.state.status,
                    DeploymentStatus::Running,
                    "round {round}: {:?}",
                    executed.state.error
                );
                let after = executed.state.stack_state.clone().unwrap();
                for (id, resource) in &before.resources {
                    let now = &after.resources[id];
                    assert_eq!(now.config, resource.config, "round {round}: {id}");
                    assert_eq!(now.dependencies, resource.dependencies);
                    assert!(now.previous_config.is_none(), "round {round}: {id}");
                    assert_eq!(now.internal_state, resource.internal_state);
                }
            }

            // The preflights name what stays: profile 'api' and service account 'api-sa'.
            let (client, _server) = client().await;
            let installed = metadata.prepared_stack.clone().unwrap();
            let recorded = result.state.stack_state.clone().unwrap();
            let summary = alien_preflights::runner::PreflightRunner::new()
                .run_deployment_time_preflights(
                    stack(&seven),
                    &recorded,
                    &config(),
                    &client,
                    Some(&installed),
                    None,
                    Some(InitialSetupAuthority::ImportedHandoff),
                )
                .await
                .expect("the narrowing passes preflights")
                .1;
            let warnings: Vec<String> = summary
                .results
                .iter()
                .flat_map(|r| r.warnings.clone())
                .collect();
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains("Permission profile 'api' grants less")),
                "{warnings:?}"
            );
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains("Service account 'api-sa' grants less")),
                "{warnings:?}"
            );

            let swapped = ["a", "b", "c", "e", "f", "g", "h", "new"];
            let error = update(stack(&eight), stack(&swapped))
                .await
                .expect_err("a new secret needs setup");
            let cause = error.source.as_deref().expect("the refusal is the cause");
            assert_eq!(cause.code, "DEPLOYMENT_SETUP_REQUIRED");
        }
    }

    /// A new AWS install whose pool chooses its machine automatically, with an ungated
    /// 2 vCPU daemon next to a 2 vCPU container behind an input the deployer turned on.
    /// Setup plans without input values, as a setup template does; the first deployment then
    /// prepares the release against what setup installed, with the values.
    mod automatic_machine_with_a_turned_on_gated_container {
        use super::super::*;
        use alien_aws_clients::{AwsClientConfig, AwsClientConfigExt as _};
        use alien_core::{
            AwsServiceOverrides, ClientConfig, ComputeBackend, ComputeCluster,
            ComputePoolSelection, ComputeSettings, Container, ContainerCode, Daemon, DaemonCode,
            DeploymentState, EnvironmentVariablesSnapshot, ExternalBindings, HorizonConfig,
            PermissionProfile, ReleaseInfo, ResourceSpec, RuntimeMetadata, StackInputDefinition,
            StackResourceState, StackSettings,
        };

        fn source() -> Stack {
            let spec = |value: &str| ResourceSpec {
                min: value.to_string(),
                desired: value.to_string(),
            };
            let daemon = Daemon::new("agent".to_string())
                .code(DaemonCode::Image {
                    image: "test:latest".to_string(),
                })
                .cpu(spec("2"))
                .memory(spec("1Gi"))
                .cluster("compute".to_string())
                .permissions("agent".to_string())
                .build();
            let mut worker = Container::new("worker".to_string())
                .code(ContainerCode::Image {
                    image: "test:latest".to_string(),
                })
                .cpu(spec("2"))
                .memory(spec("2Gi"))
                .permissions("worker".to_string())
                .build();
            worker.replicas = Some(1);
            let mut stack = Stack::new("gated-worker".to_string())
                .permission("agent", PermissionProfile::new())
                .permission("worker", PermissionProfile::new())
                .add(
                    ComputeCluster::new("compute".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                .add(daemon, ResourceLifecycle::Live)
                .add(worker, ResourceLifecycle::Live)
                .build();
            stack.resources.get_mut("worker").unwrap().enabled_when = Some("workerEnabled".into());
            stack.inputs.push(StackInputDefinition::deployer_boolean(
                "workerEnabled",
                "Worker",
                "Run the worker",
                Some(false),
            ));
            stack
        }

        const CAPACITY_REFUSAL: &str = "Pool 'general' needs 4.00 vCPU and 3.0 GiB on each machine (daemons 'agent': 2.00 vCPU, 1.0 GiB; largest container replica 'worker': 2.00 vCPU, 2.0 GiB) but machine type m7g.xlarge has 3.50 vCPU";

        fn config_with_machine(
            machine: Option<&str>,
            worker_enabled: Option<bool>,
        ) -> DeploymentConfig {
            let mut config = DeploymentConfig::builder()
                .stack_settings(StackSettings {
                    compute: Some(ComputeSettings {
                        containers: Default::default(),
                        pools: [(
                            "general".to_string(),
                            ComputePoolSelection::Fixed {
                                machines: 2,
                                machine: machine.map(str::to_string),
                                failure_domains: None,
                                data_disk_gib: None,
                            },
                        )]
                        .into(),
                    }),
                    ..StackSettings::default()
                })
                .environment_variables(EnvironmentVariablesSnapshot {
                    variables: vec![],
                    hash: String::new(),
                    created_at: String::new(),
                })
                .external_bindings(ExternalBindings::default())
                .allow_frozen_changes(false)
                .compute_backend(ComputeBackend::Horizon(HorizonConfig {
                    url: "https://containers.example.com".to_string(),
                    horizon_machine_image: None,
                    clusters: Default::default(),
                }))
                .build();
            if let Some(enabled) = worker_enabled {
                config
                    .input_values
                    .insert("workerEnabled".into(), serde_json::json!(enabled));
            }
            config
        }

        fn machine(stack: &Stack) -> String {
            stack.resources["compute"]
                .config
                .downcast_ref::<ComputeCluster>()
                .unwrap()
                .capacity_groups
                .iter()
                .find(|group| group.group_id == "general")
                .and_then(|group| group.instance_type.clone())
                .unwrap()
        }

        /// Setup's plan (no input values, as a setup template), recorded as installed, then the
        /// first deployment's preparation of the same release with `worker_enabled`.
        async fn first_deployment(worker_enabled: bool) -> (String, Result<DeploymentStepResult>) {
            first_deployment_on(None, worker_enabled).await
        }

        async fn first_deployment_on(
            machine_choice: Option<&str>,
            worker_enabled: bool,
        ) -> (String, Result<DeploymentStepResult>) {
            first_deployment_of(machine_choice, false, worker_enabled).await
        }

        async fn first_deployment_of(
            machine_choice: Option<&str>,
            declares_pool: bool,
            worker_enabled: bool,
        ) -> (String, Result<DeploymentStepResult>) {
            prepare(Case {
                machine_choice,
                declares_pool,
                worker_enabled,
                ..Case::default()
            })
            .await
        }

        #[derive(Default)]
        struct Case<'a> {
            /// The deployment's saved machine, or `None` for Automatic.
            machine_choice: Option<&'a str>,
            /// The release's cluster already declares the pool as setup materialized it, with
            /// the worker placed on it: the cluster mutation then has nothing to change.
            declares_pool: bool,
            worker_enabled: bool,
            /// The deployment ran before: the agent runs, and the worker has this status.
            worker_status: Option<ResourceStatus>,
            /// The release adds a 2 vCPU daemon `logs` on the pool.
            adds_logs_daemon: bool,
            /// The worker declares a CPU range and the deployment saved a choice in it.
            worker_cpu_choice: bool,
            /// The deployment failed and the user asked for a retry: the failed status
            /// accepts it first, then the preparation runs again.
            retry: bool,
        }

        /// Setup's plan (no input values, as a setup template), recorded as installed, then the
        /// preparation of the case's release.
        async fn prepare(case: Case<'_>) -> (String, Result<DeploymentStepResult>) {
            let Case {
                machine_choice,
                declares_pool,
                worker_enabled,
                worker_status,
                adds_logs_daemon,
                worker_cpu_choice,
                retry,
            } = case;
            let server = httpmock::MockServer::start_async().await;
            server
                .mock_async(|when, then| {
                    when.method(httpmock::Method::POST);
                    then.status(200).body("{}");
                })
                .await;
            let client = ClientConfig::Aws(Box::new(AwsClientConfig {
                service_overrides: Some(AwsServiceOverrides {
                    endpoints: [("servicequotas".into(), server.base_url())].into(),
                }),
                ..AwsClientConfig::mock()
            }));
            let state = StackState::with_resource_prefix(Platform::Aws, "test".to_string());
            let setup = alien_preflights::runner::PreflightRunner::new()
                .apply_mutations(source(), &state, &config_with_machine(machine_choice, None))
                .await
                .expect("setup plans the stack");
            let mut installed = state;
            for (id, entry) in setup.resources() {
                if entry.lifecycle == ResourceLifecycle::Frozen {
                    let mut resource = StackResourceState::new_pending(
                        entry.config.resource_type().to_string(),
                        entry.config.clone(),
                        Some(ResourceLifecycle::Frozen),
                        entry.dependencies.clone(),
                    );
                    resource.status = ResourceStatus::Running;
                    resource.internal_state = Some(serde_json::json!({ "state": "ready" }));
                    installed.resources.insert(id.clone(), resource);
                }
            }
            if let Some(worker_status) = worker_status {
                for (id, status) in [
                    ("agent", ResourceStatus::Running),
                    ("worker", worker_status),
                ] {
                    let entry = &setup.resources[id];
                    let mut resource = StackResourceState::new_pending(
                        entry.config.resource_type().to_string(),
                        entry.config.clone(),
                        Some(ResourceLifecycle::Live),
                        entry.dependencies.clone(),
                    );
                    resource.status = status;
                    resource.internal_state = Some(serde_json::json!({ "state": "ready" }));
                    installed.resources.insert(id.to_string(), resource);
                }
            }
            let mut release_stack = source();
            if adds_logs_daemon {
                let logs = Daemon::new("logs".to_string())
                    .code(DaemonCode::Image {
                        image: "test:latest".to_string(),
                    })
                    .cpu(ResourceSpec {
                        min: "2".to_string(),
                        desired: "2".to_string(),
                    })
                    .memory(ResourceSpec {
                        min: "1Gi".to_string(),
                        desired: "1Gi".to_string(),
                    })
                    .cluster("compute".to_string())
                    .permissions("agent".to_string())
                    .build();
                let mut entry = release_stack.resources["agent"].clone();
                entry.config = alien_core::Resource::new(logs);
                release_stack.resources.insert("logs".to_string(), entry);
            }
            let mut config = config_with_machine(machine_choice, Some(worker_enabled));
            if worker_cpu_choice {
                release_stack
                    .resources
                    .get_mut("worker")
                    .unwrap()
                    .config
                    .downcast_mut::<Container>()
                    .unwrap()
                    .resource_choices = Some(alien_core::ContainerResourceChoices {
                    cpu: Some(alien_core::ResourceChoiceRange {
                        min: "1".into(),
                        max: "2".into(),
                        default: "2".into(),
                    }),
                    memory: None,
                });
                config.stack_settings.compute.as_mut().unwrap().containers =
                    serde_json::from_value(serde_json::json!({ "worker": { "cpu": 2 } })).unwrap();
            }
            if declares_pool {
                release_stack.resources.get_mut("compute").unwrap().config =
                    setup.resources["compute"].config.clone();
                let worker = release_stack
                    .resources
                    .get_mut("worker")
                    .unwrap()
                    .config
                    .downcast_mut::<Container>()
                    .unwrap();
                worker.cluster = Some("compute".to_string());
                worker.pool = Some("general".to_string());
            }
            let release = |id: &str| ReleaseInfo {
                release_id: Some(id.to_string()),
                version: None,
                description: None,
                stack: release_stack.clone(),
                signed: None,
                signer_lists: Vec::new(),
            };
            let mut current = DeploymentState {
                status: DeploymentStatus::UpdatePending,
                platform: Platform::Aws,
                current_release: Some(release("rel_setup")),
                target_release: Some(release("rel_next")),
                stack_state: Some(installed),
                error: None,
                environment_info: None,
                runtime_metadata: Some(RuntimeMetadata {
                    initial_setup_authority: InitialSetupAuthority::ImportedHandoff,
                    prepared_stack: Some(setup.clone()),
                    ..Default::default()
                }),
                retry_requested: false,
                protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            };
            if retry {
                current.status = DeploymentStatus::UpdateFailed;
                current.retry_requested = true;
                current = handle_update_failed(
                    current,
                    release_stack.clone(),
                    config.clone(),
                    client.clone(),
                    std::sync::Arc::new(alien_infra::DefaultPlatformServiceProvider::default()),
                )
                .await
                .expect("the failed deployment accepts the retry")
                .state;
                assert_eq!(current.status, DeploymentStatus::UpdatePending);
            }
            let result = handle_update_pending(
                current,
                release_stack.clone(),
                config,
                client,
                std::sync::Arc::new(alien_infra::DefaultPlatformServiceProvider::default()),
            )
            .await;
            (machine(&setup), result)
        }

        /// Setup leaves the gated worker out and installs the 4 vCPU pick. The first
        /// deployment, with the worker turned on, moves the pool to a machine that holds the
        /// agent and the worker, and goes ahead. With the worker off nothing moves.
        #[tokio::test]
        async fn the_first_deployment_moves_the_setup_pick_to_a_machine_with_room() {
            let (setup_machine, result) = first_deployment(false).await;
            assert_eq!(setup_machine, "m7g.xlarge");
            let step = result.expect("the worker off fits the setup pick");
            assert_eq!(step.state.status, DeploymentStatus::Updating);
            let prepared = step.state.runtime_metadata.as_ref().unwrap();
            assert_eq!(
                machine(prepared.pending_prepared_stack.as_ref().unwrap()),
                "m7g.xlarge"
            );

            let (setup_machine, result) = first_deployment(true).await;
            assert_eq!(setup_machine, "m7g.xlarge");
            let step = result.expect("the first deployment goes ahead on a bigger machine");
            assert_eq!(step.state.status, DeploymentStatus::Updating);
            let prepared = step.state.runtime_metadata.as_ref().unwrap();
            assert_eq!(
                machine(prepared.pending_prepared_stack.as_ref().unwrap()),
                "m7g.2xlarge"
            );
        }

        /// The deployer chose the 4 vCPU machine at setup, which holds the agent alone. The
        /// first deployment turns the worker on: the saved choice is what setup installed, so
        /// nothing about the pool changes, and the agent and the worker still do not fit.
        #[tokio::test]
        async fn the_first_deployment_refuses_a_chosen_machine_without_room() {
            for declares_pool in [false, true] {
                let (setup_machine, result) =
                    first_deployment_of(Some("m7g.xlarge"), declares_pool, false).await;
                assert_eq!(setup_machine, "m7g.xlarge");
                result.unwrap_or_else(|error| {
                    panic!("declares pool {declares_pool}: the worker off fits: {error:?}")
                });

                let (setup_machine, result) =
                    first_deployment_of(Some("m7g.xlarge"), declares_pool, true).await;
                assert_eq!(setup_machine, "m7g.xlarge");
                let error = match result {
                    Ok(step) => panic!(
                        "declares pool {declares_pool}: the first deployment went ahead with status {:?}",
                        step.state.status
                    ),
                    Err(error) => error,
                };
                assert!(
                    format!("{error:?}").contains(CAPACITY_REFUSAL),
                    "declares pool {declares_pool}: {error:?}"
                );
            }
        }

        fn refusal(result: Result<DeploymentStepResult>, what: &str) -> String {
            match result {
                Ok(step) => panic!("{what}: went ahead with status {:?}", step.state.status),
                Err(error) => format!("{error:?}"),
            }
        }

        /// The first deployment turned the worker on next to the agent on the chosen 4 vCPU
        /// machine and the worker never came up. The retry is checked like the first attempt.
        #[tokio::test]
        async fn a_retry_after_the_worker_failed_to_provision_is_refused() {
            for declares_pool in [false, true] {
                let (_, result) = prepare(Case {
                    machine_choice: Some("m7g.xlarge"),
                    declares_pool,
                    worker_enabled: true,
                    worker_status: Some(ResourceStatus::ProvisionFailed),
                    retry: true,
                    ..Case::default()
                })
                .await;
                let error = refusal(result, &format!("declares pool {declares_pool}"));
                assert!(error.contains(CAPACITY_REFUSAL), "{error}");
            }
        }

        /// The pool runs the agent and the worker on 4 vCPU machines today (the scheduler
        /// leaves the agent off the machines the worker fills). A release that changes nothing
        /// on the pool goes ahead on the machine it has, with a warning, for a chosen and an
        /// automatic machine, with and without a saved per-container choice.
        #[tokio::test]
        #[tracing_test::traced_test]
        async fn an_unrelated_release_on_a_running_pool_without_daemon_room_goes_ahead() {
            for machine_choice in [Some("m7g.xlarge"), None] {
                for worker_cpu_choice in [false, true] {
                    for declares_pool in [false, true] {
                        let what = format!(
                            "machine {machine_choice:?}, cpu choice {worker_cpu_choice}, declares pool {declares_pool}"
                        );
                        let (setup_machine, result) = prepare(Case {
                            machine_choice,
                            declares_pool,
                            worker_enabled: true,
                            worker_status: Some(ResourceStatus::Running),
                            worker_cpu_choice,
                            ..Case::default()
                        })
                        .await;
                        assert_eq!(setup_machine, "m7g.xlarge", "{what}");
                        let step = result.unwrap_or_else(|error| panic!("{what}: {error:?}"));
                        assert_eq!(step.state.status, DeploymentStatus::Updating, "{what}");
                        let prepared = step.state.runtime_metadata.as_ref().unwrap();
                        assert_eq!(
                            machine(prepared.pending_prepared_stack.as_ref().unwrap()),
                            "m7g.xlarge",
                            "{what}"
                        );
                    }
                }
            }
            assert!(logs_contain(NO_ROOM_WARNING));
        }

        /// The pool runs the agent with the worker off. A release adds a second 2 vCPU daemon,
        /// which a 4 vCPU machine cannot hold next to the agent.
        #[tokio::test]
        async fn a_release_that_adds_a_daemon_without_room_is_refused() {
            for declares_pool in [false, true] {
                let (_, result) = prepare(Case {
                    machine_choice: Some("m7g.xlarge"),
                    declares_pool,
                    worker_enabled: false,
                    worker_status: Some(ResourceStatus::Running),
                    adds_logs_daemon: true,
                    ..Case::default()
                })
                .await;
                let error = refusal(result, &format!("declares pool {declares_pool}"));
                assert!(
                    error.contains("Pool 'general' needs 4.00 vCPU and 2.0 GiB on each machine (daemons 'agent', 'logs': 4.00 vCPU, 2.0 GiB) but machine type m7g.xlarge has 3.50 vCPU"),
                    "{error}"
                );
            }
        }

        /// A deployment that keeps releasing: each preparation starts from what the previous
        /// one prepared, with every resource running.
        struct Sequence {
            server: httpmock::MockServer,
            prepared: Stack,
            installed: StackState,
        }

        impl Sequence {
            /// Setup's plan of `release` (no input values, as a setup template), with its frozen
            /// resources installed.
            async fn install(release: &Stack, config: &DeploymentConfig) -> Self {
                let server = httpmock::MockServer::start_async().await;
                server
                    .mock_async(|when, then| {
                        when.method(httpmock::Method::POST);
                        then.status(200).body("{}");
                    })
                    .await;
                let mut setup_config = config.clone();
                setup_config.input_values.clear();
                let state = StackState::with_resource_prefix(Platform::Aws, "test".to_string());
                let prepared = alien_preflights::runner::PreflightRunner::new()
                    .apply_mutations(release.clone(), &state, &setup_config)
                    .await
                    .expect("setup plans the stack");
                let installed = Self::running(&prepared, |entry| {
                    entry.lifecycle == ResourceLifecycle::Frozen
                });
                Self {
                    server,
                    prepared,
                    installed,
                }
            }

            fn running(
                prepared: &Stack,
                include: impl Fn(&alien_core::ResourceEntry) -> bool,
            ) -> StackState {
                let mut state = StackState::with_resource_prefix(Platform::Aws, "test".to_string());
                for (id, entry) in prepared.resources() {
                    if include(entry) {
                        let mut resource = StackResourceState::new_pending(
                            entry.config.resource_type().to_string(),
                            entry.config.clone(),
                            Some(entry.lifecycle),
                            entry.dependencies.clone(),
                        );
                        resource.status = ResourceStatus::Running;
                        resource.internal_state = Some(serde_json::json!({ "state": "ready" }));
                        state.resources.insert(id.clone(), resource);
                    }
                }
                state
            }

            /// Prepares `release`; when it goes ahead, everything it prepared runs before the
            /// next one.
            async fn deploy(
                &mut self,
                release: &Stack,
                config: &DeploymentConfig,
            ) -> Result<DeploymentStepResult> {
                let client = ClientConfig::Aws(Box::new(AwsClientConfig {
                    service_overrides: Some(AwsServiceOverrides {
                        endpoints: [("servicequotas".into(), self.server.base_url())].into(),
                    }),
                    ..AwsClientConfig::mock()
                }));
                let info = |id: &str| ReleaseInfo {
                    release_id: Some(id.to_string()),
                    version: None,
                    description: None,
                    stack: release.clone(),
                    signed: None,
                    signer_lists: Vec::new(),
                };
                let current = DeploymentState {
                    status: DeploymentStatus::UpdatePending,
                    platform: Platform::Aws,
                    current_release: Some(info("rel_current")),
                    target_release: Some(info("rel_next")),
                    stack_state: Some(self.installed.clone()),
                    error: None,
                    environment_info: None,
                    runtime_metadata: Some(RuntimeMetadata {
                        initial_setup_authority: InitialSetupAuthority::ImportedHandoff,
                        prepared_stack: Some(self.prepared.clone()),
                        ..Default::default()
                    }),
                    retry_requested: false,
                    protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                };
                let step = handle_update_pending(
                    current,
                    release.clone(),
                    config.clone(),
                    client,
                    std::sync::Arc::new(alien_infra::DefaultPlatformServiceProvider::default()),
                )
                .await?;
                if step.state.status == DeploymentStatus::Updating {
                    self.prepared = step
                        .state
                        .runtime_metadata
                        .as_ref()
                        .and_then(|metadata| metadata.pending_prepared_stack.clone())
                        .expect("an update in progress has its prepared stack");
                    self.installed = Self::running(&self.prepared, |_| true);
                }
                Ok(step)
            }

            fn machine(&self, pool: &str) -> String {
                pool_machine(&self.prepared, pool)
            }
        }

        fn pool_machine(stack: &Stack, pool: &str) -> String {
            stack.resources["compute"]
                .config
                .downcast_ref::<ComputeCluster>()
                .unwrap()
                .capacity_groups
                .iter()
                .find(|group| group.group_id == pool)
                .and_then(|group| group.instance_type.clone())
                .unwrap_or_else(|| {
                    panic!(
                        "pool {pool} has a machine: {:?}",
                        stack.resources["compute"].config
                    )
                })
        }

        fn with_worker_cpu(mut stack: Stack, cpu: &str) -> Stack {
            let worker = stack
                .resources
                .get_mut("worker")
                .unwrap()
                .config
                .downcast_mut::<Container>()
                .unwrap();
            worker.cpu = ResourceSpec {
                min: cpu.to_string(),
                desired: cpu.to_string(),
            };
            stack
        }

        const NO_ROOM_WARNING: &str = "has no room for its daemons";

        /// An Automatic pool through install, first deployment and two unchanged releases,
        /// then a release whose worker grows past the machine. With the worker on, the first
        /// deployment moves the pool to the 8 vCPU machine so the agent fits next to the
        /// worker, and the pool keeps that machine; with the worker off it never has to move.
        /// The grown worker moves the pool to the 16 vCPU machine either way, as it does
        /// without the daemon rule.
        #[tokio::test]
        #[tracing_test::traced_test]
        async fn an_automatic_pool_keeps_its_machine_across_unchanged_releases() {
            for (worker_enabled, first) in [(true, "m7g.2xlarge"), (false, "m7g.xlarge")] {
                let config = config_with_machine(None, Some(worker_enabled));
                let release = source();
                let mut deployment = Sequence::install(&release, &config).await;
                assert_eq!(deployment.machine("general"), "m7g.xlarge");
                for step in [
                    "first deployment",
                    "unchanged release",
                    "next unchanged release",
                ] {
                    let what = format!("worker {worker_enabled}, {step}");
                    let result = deployment
                        .deploy(&release, &config)
                        .await
                        .unwrap_or_else(|error| panic!("{what}: {error:?}"));
                    assert_eq!(result.state.status, DeploymentStatus::Updating, "{what}");
                    assert_eq!(deployment.machine("general"), first, "{what}");
                    assert!(!logs_contain(NO_ROOM_WARNING), "{what}");
                }
                let grown = with_worker_cpu(source(), "8");
                let result = deployment
                    .deploy(&grown, &config)
                    .await
                    .unwrap_or_else(|error| panic!("worker {worker_enabled}, grown: {error:?}"));
                assert_eq!(result.state.status, DeploymentStatus::Updating);
                assert_eq!(
                    deployment.machine("general"),
                    "m7g.4xlarge",
                    "worker {worker_enabled}, grown"
                );
                assert!(!logs_contain(NO_ROOM_WARNING));
            }
        }

        /// A chosen 8 vCPU pool and an Automatic pool run the agent and the worker after the
        /// first deployment and an unchanged release. A compute change to the 4 vCPU machine,
        /// which cannot hold both, is refused, and the pool keeps running what it had.
        #[tokio::test]
        async fn a_compute_change_to_a_machine_without_daemon_room_is_refused() {
            for machine_choice in [Some("m7g.2xlarge"), None] {
                let config = config_with_machine(machine_choice, Some(true));
                let release = source();
                let mut deployment = Sequence::install(&release, &config).await;
                for step in ["first deployment", "unchanged release"] {
                    let what = format!("machine {machine_choice:?}, {step}");
                    let result = deployment
                        .deploy(&release, &config)
                        .await
                        .unwrap_or_else(|error| panic!("{what}: {error:?}"));
                    assert_eq!(result.state.status, DeploymentStatus::Updating, "{what}");
                    assert_eq!(deployment.machine("general"), "m7g.2xlarge", "{what}");
                }
                let changed = config_with_machine(Some("m7g.xlarge"), Some(true));
                let error = refusal(
                    deployment.deploy(&release, &changed).await,
                    &format!("machine {machine_choice:?}, compute change"),
                );
                assert!(error.contains(CAPACITY_REFUSAL), "{error}");
                assert_eq!(deployment.machine("general"), "m7g.2xlarge");
            }
        }

        /// The agent runs alone on pool `general` and the worker alone on pool `batch`, both
        /// on chosen 4 vCPU machines. A release moves the agent to `batch`, where it has
        /// never run and does not fit next to the worker.
        #[tokio::test]
        async fn a_release_that_moves_a_daemon_to_a_pool_without_room_is_refused() {
            let mut release = source();
            release
                .resources
                .get_mut("worker")
                .unwrap()
                .config
                .downcast_mut::<Container>()
                .unwrap()
                .pool = Some("batch".to_string());
            release
                .resources
                .get_mut("worker")
                .unwrap()
                .config
                .downcast_mut::<Container>()
                .unwrap()
                .cluster = Some("compute".to_string());
            let group = |id: &str| alien_core::CapacityGroup {
                group_id: id.to_string(),
                instance_type: None,
                profile: None,
                min_size: 2,
                max_size: 2,
                scale_policy: None,
                nested_virtualization: None,
                data_disk_gib_range: None,
            };
            release.resources.get_mut("compute").unwrap().config = alien_core::Resource::new(
                ComputeCluster::new("compute".to_string())
                    .capacity_group(group("general"))
                    .capacity_group(group("batch"))
                    .build(),
            );
            let mut config = config_with_machine(Some("m7g.xlarge"), Some(true));
            let pools = &mut config.stack_settings.compute.as_mut().unwrap().pools;
            pools.insert("batch".to_string(), pools["general"].clone());
            let mut deployment = Sequence::install(&release, &config).await;
            for step in ["first deployment", "unchanged release"] {
                let result = deployment
                    .deploy(&release, &config)
                    .await
                    .unwrap_or_else(|error| panic!("{step}: {error:?}"));
                assert_eq!(result.state.status, DeploymentStatus::Updating, "{step}");
                assert_eq!(deployment.machine("batch"), "m7g.xlarge", "{step}");
            }
            let mut moved = release.clone();
            moved
                .resources
                .get_mut("agent")
                .unwrap()
                .config
                .downcast_mut::<Daemon>()
                .unwrap()
                .pool = Some("batch".to_string());
            let error = refusal(deployment.deploy(&moved, &config).await, "moved agent");
            assert!(
                error.contains("Pool 'batch' needs 4.00 vCPU and 3.0 GiB on each machine (daemons 'agent': 2.00 vCPU, 1.0 GiB; largest container replica 'worker': 2.00 vCPU, 2.0 GiB) but machine type m7g.xlarge has 3.50 vCPU"),
                "{error}"
            );
        }
    }

    mod setup_scaffolding_drift {
        use super::super::*;
        use alien_aws_clients::{AwsClientConfig, AwsClientConfigExt as _};
        use alien_core::{
            AwsServiceOverrides, ClientConfig, DeploymentState, EnvironmentVariablesSnapshot,
            ExternalBindings, ReleaseInfo, RuntimeMetadata, Sandbox, SandboxCode, SandboxEgress,
            SandboxLifecyclePolicy, StackSettings,
        };
        use alien_gcp_clients::{GcpClientConfig, GcpClientConfigExt as _};

        const BUNDLE: &str = "s3://acme-artifacts/sandbox-bundle/f00dcafe/bundle.zip";

        fn sandbox(egress: SandboxEgress, bundle: &str, idle_pause_seconds: Option<u32>) -> Stack {
            Stack::new("acme".to_string())
                .add(
                    Sandbox::new("agents".to_string())
                        .code(SandboxCode::Image {
                            image: bundle.to_string(),
                            bundled_from: None,
                        })
                        .egress(egress)
                        .lifecycle(SandboxLifecyclePolicy {
                            max_lifetime_seconds: None,
                            idle_pause_seconds,
                            ..Default::default()
                        })
                        .build(),
                    ResourceLifecycle::Live,
                )
                .build()
        }

        fn empty() -> Stack {
            Stack::new("acme".to_string()).build()
        }

        fn config() -> DeploymentConfig {
            DeploymentConfig::builder()
                .stack_settings(StackSettings::default())
                .environment_variables(EnvironmentVariablesSnapshot {
                    variables: vec![],
                    hash: String::new(),
                    created_at: String::new(),
                })
                .external_bindings(ExternalBindings::default())
                .allow_frozen_changes(false)
                .build()
        }

        /// A Service Quotas endpoint that reports no quota, so the deployment-time quota check
        /// records it as unknown without calling AWS.
        async fn quota_server() -> httpmock::MockServer {
            let server = httpmock::MockServer::start_async().await;
            server
                .mock_async(|when, then| {
                    when.method(httpmock::Method::POST);
                    then.status(200).body("{}");
                })
                .await;
            server
        }

        fn client_config(quotas: &httpmock::MockServer) -> ClientConfig {
            ClientConfig::Aws(Box::new(AwsClientConfig {
                service_overrides: Some(AwsServiceOverrides {
                    endpoints: [("servicequotas".into(), quotas.base_url())].into(),
                }),
                ..AwsClientConfig::mock()
            }))
        }

        fn stack_state() -> StackState {
            StackState::with_resource_prefix(Platform::Aws, "test".to_string())
        }

        /// The stack an earlier setup prepared, as Pending would have stored it.
        async fn prepared(stack: Stack) -> Stack {
            let quotas = quota_server().await;
            alien_preflights::runner::PreflightRunner::new()
                .run_deployment_time_preflights(
                    stack,
                    &stack_state(),
                    &config(),
                    &client_config(&quotas),
                    None,
                    None,
                    Some(InitialSetupAuthority::DirectSetup),
                )
                .await
                .expect("the installed stack passes preflights")
                .0
        }

        /// What setup recorded for `stack`'s sandboxes; the update check reads only that a
        /// record exists.
        fn recorded_for(stack: &Stack) -> BTreeMap<String, SetupScaffolding> {
            stack
                .resources()
                .filter(|(_, entry)| entry.config.downcast_ref::<Sandbox>().is_some())
                .map(|(id, _)| {
                    let record = SetupScaffolding::AwsSandbox {
                        build_role_name: format!("test-{id}-build"),
                        egress: None,
                        image_arn: None,
                    };
                    (id.clone(), record)
                })
                .collect()
        }

        fn release(stack: Stack, id: &str) -> ReleaseInfo {
            ReleaseInfo {
                release_id: Some(id.to_string()),
                version: None,
                description: None,
                stack,
                signed: None,
                signer_lists: Vec::new(),
            }
        }

        async fn update(
            authority: InitialSetupAuthority,
            installed: Stack,
            target: Stack,
        ) -> Result<DeploymentStepResult> {
            update_with_saved_stack(authority, installed, target, true).await
        }

        async fn update_with_saved_stack(
            authority: InitialSetupAuthority,
            installed: Stack,
            target: Stack,
            save_prepared: bool,
        ) -> Result<DeploymentStepResult> {
            let state = DeploymentState {
                status: DeploymentStatus::UpdatePending,
                platform: Platform::Aws,
                current_release: Some(release(installed.clone(), "rel_installed")),
                target_release: Some(release(target.clone(), "rel_target")),
                stack_state: Some(stack_state()),
                error: None,
                environment_info: None,
                runtime_metadata: Some(RuntimeMetadata {
                    initial_setup_authority: authority,
                    setup_scaffolding: recorded_for(&installed),
                    prepared_stack: if save_prepared {
                        Some(prepared(installed).await)
                    } else {
                        None
                    },
                    ..Default::default()
                }),
                retry_requested: false,
                protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            };
            let quotas = quota_server().await;
            handle_update_pending(
                state,
                target,
                config(),
                client_config(&quotas),
                std::sync::Arc::new(alien_infra::DefaultPlatformServiceProvider::default()),
            )
            .await
        }

        #[tokio::test]
        async fn legacy_direct_setup_update_keeps_existing_scaffolding() {
            let installed = prepared(sandbox(SandboxEgress::Allow, BUNDLE, None)).await;
            let updated = update_with_saved_stack(
                InitialSetupAuthority::DirectSetup,
                installed.clone(),
                installed,
                false,
            )
            .await
            .expect("existing scaffolding needs no new setup without a prepared stack");
            assert_eq!(updated.state.status, DeploymentStatus::Updating);
        }

        #[tokio::test]
        async fn legacy_update_still_refuses_frozen_resource_changes() {
            let installed = Stack::new("legacy".into())
                .add(
                    alien_core::Storage::new("data".into()).build(),
                    ResourceLifecycle::Frozen,
                )
                .build();
            let target = Stack::new("legacy".into())
                .add(
                    alien_core::Storage::new("data".into())
                        .versioning(true)
                        .build(),
                    ResourceLifecycle::Frozen,
                )
                .build();
            let error = update_with_saved_stack(
                InitialSetupAuthority::ImportedHandoff,
                installed,
                target,
                false,
            )
            .await
            .expect_err("release fallback must still protect frozen storage");
            let cause = error.source.as_ref().expect("preflight cause");
            assert_eq!(cause.code, "DEPLOYMENT_SETUP_REQUIRED");
            assert!(
                cause
                    .message
                    .contains("Frozen resource 'data' was modified"),
                "{error:?}"
            );
        }

        /// `reason`, when given, is what the refusal must name.
        async fn assert_setup_required(installed: Stack, target: Stack, reason: Option<&str>) {
            let error = update(InitialSetupAuthority::DirectSetup, installed, target)
                .await
                .expect_err("the update needs setup to run first");
            let cause = error
                .source
                .as_deref()
                .expect("the preflight refusal is the cause");
            assert_eq!(cause.code, "DEPLOYMENT_SETUP_REQUIRED");
            assert!(!cause.retryable);
            if let Some(reason) = reason {
                assert!(cause.message.contains(reason), "{}", cause.message);
            }
        }

        async fn assert_updates(authority: InitialSetupAuthority, installed: Stack, target: Stack) {
            let updated = update(authority, installed, target)
                .await
                .expect("the update needs nothing from setup");
            assert_eq!(updated.state.status, DeploymentStatus::Updating);
        }

        #[tokio::test]
        async fn a_sandbox_switched_to_deny_waits_for_setup_to_build_its_connector() {
            assert_setup_required(
                sandbox(SandboxEgress::Allow, BUNDLE, None),
                sandbox(SandboxEgress::None, BUNDLE, None),
                None,
            )
            .await;
        }

        #[tokio::test]
        async fn a_sandbox_switched_to_allow_waits_for_setup_to_reseed_it() {
            assert_setup_required(
                sandbox(SandboxEgress::None, BUNDLE, None),
                sandbox(SandboxEgress::Allow, BUNDLE, None),
                None,
            )
            .await;
        }

        /// The runtime reads each release's bundle key from the bucket setup granted, so a release
        /// naming another bucket rolls without setup. A key outside the granted prefix still waits.
        #[tokio::test]
        async fn a_bundle_in_another_bucket_rolls_but_another_prefix_waits_for_setup() {
            assert_updates(
                InitialSetupAuthority::DirectSetup,
                sandbox(SandboxEgress::Allow, BUNDLE, None),
                sandbox(
                    SandboxEgress::Allow,
                    "s3://other-artifacts/sandbox-bundle/f00dcafe/bundle.zip",
                    None,
                ),
            )
            .await;
            assert_setup_required(
                sandbox(SandboxEgress::Allow, BUNDLE, None),
                sandbox(
                    SandboxEgress::Allow,
                    "s3://acme-artifacts/other-prefix/f00dcafe/bundle.zip",
                    None,
                ),
                Some("changes its build role policy"),
            )
            .await;
        }

        #[tokio::test]
        async fn a_sandbox_added_by_an_update_waits_for_setup_to_create_its_build_role() {
            assert_setup_required(empty(), sandbox(SandboxEgress::Allow, BUNDLE, None), None).await;
        }

        /// Every release publishes its bundle under a new version segment of the same prefix,
        /// which the build role already reads; refusing it would block every sandbox release.
        #[tokio::test]
        async fn a_new_bundle_version_or_session_policy_needs_no_setup() {
            assert_updates(
                InitialSetupAuthority::DirectSetup,
                sandbox(SandboxEgress::None, BUNDLE, None),
                sandbox(
                    SandboxEgress::None,
                    "s3://acme-artifacts/sandbox-bundle/0ddba11/bundle.zip",
                    Some(300),
                ),
            )
            .await;
        }

        /// With nothing installed to compare against, the sandbox is treated as new, not skipped.
        #[tokio::test]
        async fn an_update_with_no_installed_stack_waits_for_setup() {
            let target = sandbox(SandboxEgress::Allow, BUNDLE, None);
            let state = DeploymentState {
                status: DeploymentStatus::UpdatePending,
                platform: Platform::Aws,
                current_release: None,
                target_release: Some(release(target.clone(), "rel_target")),
                stack_state: Some(stack_state()),
                error: None,
                environment_info: None,
                runtime_metadata: Some(RuntimeMetadata {
                    initial_setup_authority: InitialSetupAuthority::DirectSetup,
                    prepared_stack: None,
                    ..Default::default()
                }),
                retry_requested: false,
                protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            };

            let quotas = quota_server().await;
            let error = handle_update_pending(
                state,
                target,
                config(),
                client_config(&quotas),
                std::sync::Arc::new(alien_infra::DefaultPlatformServiceProvider::default()),
            )
            .await
            .expect_err("the update needs setup to run first");

            let cause = error.source.as_deref().expect("the refusal is the cause");
            assert_eq!(cause.code, "DEPLOYMENT_SETUP_REQUIRED");
            assert!(cause.message.contains("is new"), "{}", cause.message);
        }

        /// A template setup renders the same build role and is held to the same setup inputs,
        /// which its runtime never re-reads: a new bundle version rolls, and so does a new bucket,
        /// read from the one the template granted.
        #[tokio::test]
        async fn a_template_setup_rolls_a_new_bundle_and_a_new_bucket() {
            for image in [
                "s3://acme-artifacts/sandbox-bundle/0ddba11/bundle.zip",
                "s3://other-artifacts/sandbox-bundle/f00dcafe/bundle.zip",
            ] {
                assert_updates(
                    InitialSetupAuthority::ImportedHandoff,
                    sandbox(SandboxEgress::Allow, BUNDLE, None),
                    sandbox(SandboxEgress::Allow, image, None),
                )
                .await;
            }
        }

        /// Only a Terraform setup grants the manager what replacing a Frozen GCP sandbox's
        /// template takes, so the same image-only release rolls after one and not after a
        /// direct setup.
        #[tokio::test]
        async fn a_gcp_frozen_image_waits_for_a_direct_setup_but_rolls_after_a_template_setup() {
            let frozen = |image: &str| {
                Stack::new("acme".to_string())
                    .add(
                        Sandbox::new("agents".to_string())
                            .code(SandboxCode::Image {
                                image: image.to_string(),
                                bundled_from: None,
                            })
                            .egress(SandboxEgress::None)
                            .lifecycle(SandboxLifecyclePolicy {
                                max_lifetime_seconds: Some(3600),
                                idle_pause_seconds: None,
                                ..Default::default()
                            })
                            .build(),
                        ResourceLifecycle::Frozen,
                    )
                    .build()
            };
            let client_config = ClientConfig::Gcp(Box::new(GcpClientConfig::mock()));
            let stack_state = StackState::with_resource_prefix(Platform::Gcp, "test".to_string());
            let installed = alien_preflights::runner::PreflightRunner::new()
                .run_deployment_time_preflights(
                    frozen("us-docker.pkg.dev/acme/agents/sandbox:v1"),
                    &stack_state,
                    &config(),
                    &client_config,
                    None,
                    None,
                    Some(InitialSetupAuthority::DirectSetup),
                )
                .await
                .expect("the installed stack passes preflights")
                .0;
            let update_from = |authority, prepared_stack: Option<Stack>, target: Stack| {
                let state = DeploymentState {
                    status: DeploymentStatus::UpdatePending,
                    platform: Platform::Gcp,
                    current_release: None,
                    target_release: Some(release(target.clone(), "rel_target")),
                    stack_state: Some(stack_state.clone()),
                    error: None,
                    environment_info: None,
                    runtime_metadata: Some(RuntimeMetadata {
                        initial_setup_authority: authority,
                        prepared_stack,
                        ..Default::default()
                    }),
                    retry_requested: false,
                    protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                };
                handle_update_pending(
                    state,
                    target.clone(),
                    config(),
                    client_config.clone(),
                    std::sync::Arc::new(alien_infra::DefaultPlatformServiceProvider::default()),
                )
            };
            let update =
                |authority, target| update_from(authority, Some(installed.clone()), target);

            let unchanged = update(
                InitialSetupAuthority::DirectSetup,
                frozen("us-docker.pkg.dev/acme/agents/sandbox:v1"),
            )
            .await
            .expect("the same image needs nothing on the engine");
            assert_eq!(unchanged.state.status, DeploymentStatus::Updating);

            let target = || frozen("us-docker.pkg.dev/acme/agents/sandbox:v2");
            let rolled = update(InitialSetupAuthority::ImportedHandoff, target())
                .await
                .expect("a template setup granted the manager the template");
            assert_eq!(rolled.state.status, DeploymentStatus::Updating);

            let error = update(InitialSetupAuthority::DirectSetup, target())
                .await
                .expect_err("a direct setup granted the manager nothing on the engine");
            let cause = error.source.as_deref().expect("the refusal is the cause");
            assert_eq!(cause.code, "DEPLOYMENT_SETUP_REQUIRED");
            assert!(
                cause.message.contains("sandbox 'agents' changes its image"),
                "{}",
                cause.message
            );

            // With no installed stack to compare against, the sandbox counts as new.
            let error = update_from(InitialSetupAuthority::DirectSetup, None, target())
                .await
                .expect_err("a direct setup never granted the manager this template");
            let cause = error.source.as_deref().expect("the refusal is the cause");
            assert_eq!(cause.code, "DEPLOYMENT_SETUP_REQUIRED");
            assert!(
                cause
                    .message
                    .contains("sandbox 'agents' is new, and setup creates its template"),
                "{}",
                cause.message
            );
        }

        fn frozen_storage(ids: &[&str]) -> Stack {
            let mut stack = Stack::new("acme".to_string());
            for id in ids {
                stack = stack.add(
                    alien_core::Storage::new(id.to_string()).build(),
                    ResourceLifecycle::Frozen,
                );
            }
            stack.build()
        }

        /// What setup left installed, as the preflights record it.
        async fn prepared_gcp(stack: Stack, client_config: &ClientConfig) -> Stack {
            alien_preflights::runner::PreflightRunner::new()
                .run_deployment_time_preflights(
                    stack,
                    &StackState::with_resource_prefix(Platform::Gcp, "test".to_string()),
                    &config(),
                    client_config,
                    None,
                    None,
                    Some(InitialSetupAuthority::DirectSetup),
                )
                .await
                .expect("the stack passes preflights")
                .0
        }

        fn authorization_for(release_id: &str) -> alien_core::SetupUpdateAuthorization {
            alien_core::SetupUpdateAuthorization {
                nonce: "n".to_string(),
                baseline_frozen_digest: "a".to_string(),
                target_frozen_digest: "b".to_string(),
                release_id: release_id.to_string(),
                setup_target: "t".to_string(),
                setup_fingerprint: "f".to_string(),
                setup_fingerprint_version: 1,
            }
        }

        /// Release D needed a setup update, setup was imported, and D's rollout failed. Setup is
        /// installed whatever the rollout did, so the next release is compared with D's setup and
        /// only its own changes need setup.
        #[tokio::test]
        async fn a_failed_update_after_an_applied_setup_import_leaves_that_setup_installed() {
            let client_config = ClientConfig::Gcp(Box::new(GcpClientConfig::mock()));
            let c = prepared_gcp(frozen_storage(&["files"]), &client_config).await;
            let d = prepared_gcp(frozen_storage(&["files", "datalake"]), &client_config).await;
            let metadata = |authorization_release: Option<&str>| RuntimeMetadata {
                initial_setup_authority: InitialSetupAuthority::DirectSetup,
                prepared_stack: Some(c.clone()),
                pending_prepared_stack: Some(d.clone()),
                pending_prepared_release_id: Some("rel_d".to_string()),
                setup_update_authorization: authorization_release.map(authorization_for),
                ..Default::default()
            };

            // Without an applied import the failed stack's setup was never installed.
            for authorization in [None, Some("rel_other")] {
                let mut unapplied = metadata(authorization);
                adopt_applied_setup(&mut unapplied);
                assert_eq!(unapplied.prepared_stack.as_ref(), Some(&c));
                assert_eq!(
                    unapplied.setup_update_authorization.is_some(),
                    authorization.is_some()
                );
            }

            let mut failed = metadata(Some("rel_d"));
            adopt_applied_setup(&mut failed);
            let installed = failed.prepared_stack.expect("a baseline is kept");
            assert!(installed.resources.contains_key("datalake"));
            assert!(failed.setup_update_authorization.is_none());

            let state_for = |installed: &Stack, target: Stack| DeploymentState {
                status: DeploymentStatus::UpdatePending,
                platform: Platform::Gcp,
                current_release: None,
                target_release: Some(release(target, "rel_e")),
                stack_state: Some(StackState::with_resource_prefix(
                    Platform::Gcp,
                    "test".to_string(),
                )),
                error: None,
                environment_info: None,
                runtime_metadata: Some(RuntimeMetadata {
                    initial_setup_authority: InitialSetupAuthority::DirectSetup,
                    prepared_stack: Some(installed.clone()),
                    ..Default::default()
                }),
                retry_requested: false,
                protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            };
            let update = |installed: &Stack, target: Stack| {
                handle_update_pending(
                    state_for(installed, target.clone()),
                    target,
                    config(),
                    client_config.clone(),
                    std::sync::Arc::new(alien_infra::DefaultPlatformServiceProvider::default()),
                )
            };

            // Before the fix: D's frozen resources read as additions to C.
            let error = update(&c, frozen_storage(&["files", "datalake"]))
                .await
                .expect_err("the old baseline asks for setup that is already applied");
            let cause = error.source.as_deref().expect("the refusal is the cause");
            assert_eq!(cause.code, "DEPLOYMENT_SETUP_REQUIRED");
            assert!(cause.message.contains("datalake"), "{}", cause.message);

            // The authorization survives preparing the release, so it is still the signal that
            // the import was applied when the rollout fails.
            let mut authorization = authorization_for("rel_e");
            authorization.baseline_frozen_digest = c.setup_update_digest();
            authorization.target_frozen_digest = d.setup_update_digest();
            let mut authorized = state_for(&c, frozen_storage(&["files", "datalake"]));
            if let Some(metadata) = authorized.runtime_metadata.as_mut() {
                metadata.setup_update_authorization = Some(authorization);
            }
            let prepared_update = handle_update_pending(
                authorized,
                frozen_storage(&["files", "datalake"]),
                config(),
                client_config.clone(),
                std::sync::Arc::new(alien_infra::DefaultPlatformServiceProvider::default()),
            )
            .await
            .expect("the authorized import prepares");
            let metadata = prepared_update.state.runtime_metadata.expect("metadata");
            assert_eq!(
                metadata.pending_prepared_release_id.as_deref(),
                Some("rel_e")
            );
            assert_eq!(
                metadata
                    .setup_update_authorization
                    .as_ref()
                    .map(|a| a.release_id.as_str()),
                Some("rel_e")
            );

            // The same release (a retry of D) and a release that changes no setup roll.
            let retry = update(&installed, frozen_storage(&["files", "datalake"]))
                .await
                .expect("D's setup is installed");
            assert_eq!(retry.state.status, DeploymentStatus::Updating);

            // Only what is new beyond D needs setup.
            let error = update(
                &installed,
                frozen_storage(&["files", "datalake", "archive"]),
            )
            .await
            .expect_err("a new frozen resource still needs setup");
            let cause = error.source.as_deref().expect("the refusal is the cause");
            assert!(cause.message.contains("archive"), "{}", cause.message);
            assert!(!cause.message.contains("datalake"), "{}", cause.message);

            // A frozen resource D installed, dropped by a later release, is still a removal
            // that setup must make.
            let error = update(&installed, frozen_storage(&["files"]))
                .await
                .expect_err("removing an installed frozen resource still needs setup");
            let cause = error.source.as_deref().expect("the refusal is the cause");
            assert_eq!(cause.code, "DEPLOYMENT_SETUP_REQUIRED");
            assert!(cause.message.contains("datalake"), "{}", cause.message);
        }

        /// A Live sandbox's setup-owned inputs (here its image permissions) are applied by the
        /// import too: after D fails, the baseline carries them, so a retry of D has no setup
        /// delta by the very inputs the sandbox check compares. Its runtime image stays C's.
        #[test]
        fn a_failed_update_adopts_the_setup_inputs_of_a_live_sandbox() {
            use alien_core::sandbox_setup_inputs::comparable_aws_sandbox_setup_inputs;
            use alien_core::{
                Sandbox, SandboxCode, SandboxImageConnection, SandboxImagePermissions,
            };
            let sandbox_stack = |image: &str, permissions: Option<SandboxImagePermissions>| {
                let mut sandbox = Sandbox::new("agents".to_string())
                    .code(SandboxCode::Image {
                        image: image.to_string(),
                        bundled_from: None,
                    })
                    .egress(alien_core::SandboxEgress::Allow)
                    .lifecycle(alien_core::SandboxLifecyclePolicy {
                        max_lifetime_seconds: None,
                        idle_pause_seconds: None,
                        ..Default::default()
                    })
                    .build();
                sandbox.image_permissions = permissions;
                Stack::new("acme".to_string())
                    .add(sandbox, ResourceLifecycle::Live)
                    .build()
            };
            let permissions = SandboxImagePermissions {
                mounts: vec![],
                connections: vec![SandboxImageConnection {
                    to: alien_core::ResourceRef::new(
                        alien_core::ResourceType::from("acme/files"),
                        "workspace-files",
                    ),
                    port: 443,
                }],
            };
            let bundle = |version: &str| format!("s3://bucket/sandbox-bundle/{version}/bundle.zip");
            let c = sandbox_stack(&bundle("v1"), None);
            let d = sandbox_stack(&bundle("v2"), Some(permissions.clone()));
            let mut metadata = RuntimeMetadata {
                initial_setup_authority: InitialSetupAuthority::DirectSetup,
                prepared_stack: Some(c.clone()),
                pending_prepared_stack: Some(d.clone()),
                pending_prepared_release_id: Some("rel_d".to_string()),
                setup_update_authorization: Some(authorization_for("rel_d")),
                ..Default::default()
            };
            let inputs = |stack: &Stack| {
                let entry = stack.resources.get("agents").expect("sandbox");
                comparable_aws_sandbox_setup_inputs(
                    stack,
                    entry.config.downcast_ref::<Sandbox>().expect("a sandbox"),
                    entry.lifecycle,
                )
            };
            assert_ne!(inputs(&c), inputs(&d), "the import changed a setup input");

            adopt_applied_setup(&mut metadata);
            let installed = metadata.prepared_stack.expect("a baseline is kept");
            assert_eq!(inputs(&installed), inputs(&d));
            let installed_sandbox = installed
                .resources
                .get("agents")
                .and_then(|entry| entry.config.downcast_ref::<Sandbox>())
                .expect("a sandbox");
            assert_eq!(installed_sandbox.image_permissions, Some(permissions));
        }
    }

    fn state_entry(resource: Resource, status: ResourceStatus) -> StackResourceState {
        let mut entry = StackResourceState::new_pending(
            resource.resource_type().as_ref().to_string(),
            resource,
            Some(ResourceLifecycle::Live),
            Vec::new(),
        );
        entry.status = status;
        entry
    }

    /// An update is finished when the executor has nothing left to do, not when every
    /// resource is healthy. A consumer deferred while its dependency provisioned is still
    /// healthy on its old config, so status alone reports success too early.
    #[test]
    fn an_update_is_not_complete_while_a_resource_has_not_reached_its_desired_config() {
        let cache = Kv::new("cache".to_string()).build();
        let deployed_agent = Worker::new("agent".to_string())
            .permissions("execution".to_string())
            .code(WorkerCode::Image {
                image: "example.com/agent:latest".to_string(),
            })
            .build();
        // What the release asks for: the same worker, now linked to the cache.
        let desired_agent = Worker::new("agent".to_string())
            .permissions("execution".to_string())
            .code(WorkerCode::Image {
                image: "example.com/agent:latest".to_string(),
            })
            .link(&cache)
            .build();

        let target_stack = Stack::new("s".to_string())
            .add(desired_agent, ResourceLifecycle::Live)
            .add(cache.clone(), ResourceLifecycle::Live)
            .build();

        // The cache finished provisioning, so every resource is healthy, but the worker is
        // still running the config it had before the link was added.
        let mut stack_state = StackState::new(Platform::Aws);
        stack_state.resources.insert(
            "agent".to_string(),
            state_entry(Resource::new(deployed_agent), ResourceStatus::Running),
        );
        stack_state.resources.insert(
            "cache".to_string(),
            state_entry(Resource::new(cache), ResourceStatus::Running),
        );

        let reconciled = HashSet::from(["agent", "cache"]);
        let status = compute_update_status(
            &stack_state,
            &target_stack,
            &reconciled,
            &[],
            &HashSet::new(),
        )
        .expect("status should compute");

        assert_eq!(
            status,
            StackStatus::InProgress,
            "the worker has not reached its desired config, so the update is not complete"
        );
    }

    /// A release can add only an ordering edge. Until the executor records it, the deployed
    /// resource does not match the release, even with every config equal and every status Running.
    #[test]
    fn an_update_is_not_complete_while_a_new_edge_is_unrecorded() {
        let cache = Kv::new("cache".to_string()).build();
        let objects = Storage::new("objects".to_string()).build();
        let mut target_stack = Stack::new("s".to_string())
            .add(cache.clone(), ResourceLifecycle::Frozen)
            .add(objects.clone(), ResourceLifecycle::Frozen)
            .build();
        target_stack
            .resources
            .get_mut("objects")
            .expect("objects is in the stack")
            .dependencies = vec![ResourceRef::new(Kv::RESOURCE_TYPE, "cache")];

        let mut stack_state = StackState::new(Platform::Aws);
        stack_state.resources.insert(
            "cache".to_string(),
            state_entry(Resource::new(cache), ResourceStatus::Running),
        );
        stack_state.resources.insert(
            "objects".to_string(),
            state_entry(Resource::new(objects), ResourceStatus::Running),
        );
        let reconciled = HashSet::from(["cache", "objects"]);
        let status = |state: &StackState| {
            compute_update_status(state, &target_stack, &reconciled, &[], &HashSet::new())
                .expect("status should compute")
        };

        assert_eq!(status(&stack_state), StackStatus::InProgress);
        stack_state
            .resources
            .get_mut("objects")
            .expect("objects is deployed")
            .dependencies = target_stack.resources["objects"].combined_dependencies();
        assert_eq!(status(&stack_state), StackStatus::Running);
    }

    /// A dependent that owes an update to a dependency that just rolled reads Running with
    /// its config already equal to the release, so only the recorded marker shows the work.
    #[test]
    fn an_update_is_not_complete_while_a_dependent_still_owes_its_update() {
        let cache = Kv::new("cache".to_string()).build();
        let objects = Storage::new("objects".to_string()).build();
        let mut target_stack = Stack::new("s".to_string())
            .add(cache.clone(), ResourceLifecycle::Frozen)
            .add(objects.clone(), ResourceLifecycle::Frozen)
            .build();
        target_stack
            .resources
            .get_mut("objects")
            .expect("objects is in the stack")
            .dependencies = vec![ResourceRef::new(Kv::RESOURCE_TYPE, "cache")];

        let mut stack_state = StackState::new(Platform::Aws);
        stack_state.resources.insert(
            "cache".to_string(),
            state_entry(Resource::new(cache), ResourceStatus::Running),
        );
        let mut objects_state = state_entry(Resource::new(objects), ResourceStatus::Running);
        objects_state.dependencies = target_stack.resources["objects"].combined_dependencies();
        objects_state.dependency_update_pending = true;
        stack_state
            .resources
            .insert("objects".to_string(), objects_state);
        let reconciled = HashSet::from(["cache", "objects"]);
        let status = |state: &StackState| {
            compute_update_status(state, &target_stack, &reconciled, &[], &HashSet::new())
                .expect("status should compute")
        };

        assert_eq!(status(&stack_state), StackStatus::InProgress);
        stack_state
            .resources
            .get_mut("objects")
            .expect("objects is deployed")
            .dependency_update_pending = false;
        assert_eq!(status(&stack_state), StackStatus::Running);
    }

    /// Declining a gate that was accepted must take the resource away, and the executor defers
    /// that deletion for a step while the consumer still records a dependency on it. Judging
    /// completion by config alone misses the deletion entirely, so the resource keeps running.
    #[test]
    fn an_update_is_not_complete_while_a_declined_resource_is_still_deployed() {
        let agent = Worker::new("agent".to_string())
            .permissions("execution".to_string())
            .code(WorkerCode::Image {
                image: "example.com/agent:latest".to_string(),
            })
            .build();
        // The gate was declined, so the release's target no longer declares the worker.
        let target_stack = Stack::new("s".to_string())
            .add(agent.clone(), ResourceLifecycle::Live)
            .build();

        let mut stack_state = StackState::new(Platform::Aws);
        stack_state.resources.insert(
            "agent".to_string(),
            state_entry(Resource::new(agent), ResourceStatus::Running),
        );
        stack_state.resources.insert(
            "declined".to_string(),
            state_entry(
                Resource::new(
                    Worker::new("declined".to_string())
                        .permissions("execution".to_string())
                        .code(WorkerCode::Image {
                            image: "example.com/declined:latest".to_string(),
                        })
                        .build(),
                ),
                ResourceStatus::Running,
            ),
        );

        // The declined worker is not in the target, so the executor does not track it; the
        // executor reports it as a deletion it still owes.
        let reconciled = HashSet::from(["agent"]);
        let status = compute_update_status(
            &stack_state,
            &target_stack,
            &reconciled,
            &["declined"],
            &HashSet::new(),
        )
        .expect("status should compute");

        assert_eq!(
            status,
            StackStatus::InProgress,
            "a declined resource still deployed means the update has work left"
        );
    }

    /// A resource the executor will never delete — outside its deletion scope, or held by a
    /// dependent that scope excludes — is absent from `pending_deletions`, so waiting on it
    /// cannot hold the update open.
    #[test]
    fn a_deletion_the_executor_will_not_perform_cannot_hold_the_update_open() {
        let agent = Worker::new("agent".to_string())
            .permissions("execution".to_string())
            .code(WorkerCode::Image {
                image: "example.com/agent:latest".to_string(),
            })
            .build();
        let target_stack = Stack::new("s".to_string())
            .add(agent.clone(), ResourceLifecycle::Live)
            .build();

        let mut stack_state = StackState::new(Platform::Aws);
        stack_state.resources.insert(
            "agent".to_string(),
            state_entry(Resource::new(agent), ResourceStatus::Running),
        );
        stack_state.resources.insert(
            "out-of-scope".to_string(),
            state_entry(
                Resource::new(Kv::new("out-of-scope".to_string()).build()),
                ResourceStatus::Running,
            ),
        );

        let reconciled = HashSet::from(["agent"]);
        let status = compute_update_status(
            &stack_state,
            &target_stack,
            &reconciled,
            &[],
            &HashSet::new(),
        )
        .expect("status should compute");

        assert_eq!(
            status,
            StackStatus::Running,
            "a deletion the executor does not own must not block completion"
        );
    }

    /// A resource not reported as reconciled by the executor cannot hold an
    /// update open merely because its recorded configuration differs.
    #[test]
    fn a_resource_the_executor_does_not_reconcile_cannot_hold_the_update_open() {
        let declared = Kv::new("store".to_string()).build();
        let target_stack = Stack::new("s".to_string())
            .add(declared, ResourceLifecycle::Frozen)
            .build();

        let deployed = Kv::new("other-name".to_string()).build();
        let mut stack_state = StackState::new(Platform::Aws);
        let mut entry = state_entry(Resource::new(deployed), ResourceStatus::Running);
        entry.lifecycle = Some(ResourceLifecycle::Frozen);
        stack_state.resources.insert("store".to_string(), entry);

        // The executor reconciles only Live resources, so the frozen store is not in scope.
        let reconciled = HashSet::new();
        let status = compute_update_status(
            &stack_state,
            &target_stack,
            &reconciled,
            &[],
            &HashSet::new(),
        )
        .expect("status should compute");

        assert_eq!(
            status,
            StackStatus::Running,
            "a resource outside the executor's scope must not block completion"
        );
    }

    /// Build a release stack where `cache` is declared behind a gate.
    fn release_stack_with_gated_cache(agent: &alien_core::Worker) -> Stack {
        let mut stack = Stack::new("s".to_string())
            .add(agent.clone(), ResourceLifecycle::Live)
            .add(
                Kv::new("cache".to_string()).build(),
                ResourceLifecycle::Live,
            )
            .build();
        stack
            .resources
            .get_mut("cache")
            .expect("cache entry exists")
            .enabled_when = Some("cacheEnabled".to_string());
        stack
    }

    /// The declined gated store leaves the state so the stack computes back
    /// to Running; the survivors stay untouched.
    #[test]
    fn a_deprovisioned_gated_resource_leaves_the_state() {
        let agent = Worker::new("agent".to_string())
            .permissions("execution".to_string())
            .code(WorkerCode::Image {
                image: "example.com/agent:latest".to_string(),
            })
            .build();
        let target_stack = Stack::new("s".to_string())
            .add(agent.clone(), ResourceLifecycle::Live)
            .build();
        let release_stack = release_stack_with_gated_cache(&agent);

        let mut state = StackState::new(Platform::Aws);
        state.resources.insert(
            "agent".to_string(),
            state_entry(Resource::new(agent), ResourceStatus::Running),
        );
        state.resources.insert(
            "cache".to_string(),
            state_entry(
                Resource::new(Kv::new("cache".to_string()).build()),
                ResourceStatus::Deleted,
            ),
        );

        prune_deprovisioned_resources(&mut state, &target_stack, Some(&release_stack));

        assert!(!state.resources.contains_key("cache"));
        assert!(state.resources.contains_key("agent"));
        assert_eq!(
            state.compute_stack_status().expect("status computes"),
            StackStatus::Running
        );
    }

    /// A Deleted entry the desired stack still wants is the executor's to
    /// recreate, not ours to forget.
    #[test]
    fn a_deleted_but_still_desired_resource_stays() {
        let cache = Kv::new("cache".to_string()).build();
        let target_stack = Stack::new("s".to_string())
            .add(cache.clone(), ResourceLifecycle::Live)
            .build();
        let release_stack = target_stack.clone();

        let mut state = StackState::new(Platform::Aws);
        state.resources.insert(
            "cache".to_string(),
            state_entry(Resource::new(cache), ResourceStatus::Deleted),
        );

        prune_deprovisioned_resources(&mut state, &target_stack, Some(&release_stack));

        assert!(state.resources.contains_key("cache"));
    }

    /// A resource removed from the release entirely keeps its Deleted entry:
    /// the tombstone is the executor's deletion record, and only gate
    /// declines are ours to clean up.
    #[test]
    fn a_removed_ungated_resource_keeps_its_tombstone() {
        let agent = Worker::new("agent".to_string())
            .permissions("execution".to_string())
            .code(WorkerCode::Image {
                image: "example.com/agent:latest".to_string(),
            })
            .build();
        let target_stack = Stack::new("s".to_string())
            .add(agent.clone(), ResourceLifecycle::Live)
            .build();
        let release_stack = target_stack.clone();

        let mut state = StackState::new(Platform::Aws);
        state.resources.insert(
            "agent".to_string(),
            state_entry(Resource::new(agent), ResourceStatus::Running),
        );
        state.resources.insert(
            "cache".to_string(),
            state_entry(
                Resource::new(Kv::new("cache".to_string()).build()),
                ResourceStatus::Deleted,
            ),
        );

        prune_deprovisioned_resources(&mut state, &target_stack, Some(&release_stack));

        assert!(state.resources.contains_key("cache"));
    }
}

#[cfg(test)]
mod aws_handoff_tests {
    use super::*;
    use alien_aws_clients::AwsClientConfigExt;
    use alien_core::{
        AwsClientConfig, ClientConfig, EnvironmentVariablesSnapshot, PermissionProfile, Resource,
        ResourceRef, ServiceAccount, StackResourceState,
    };
    use alien_infra::{
        AwsRemoteStackManagementController, AwsServiceAccountController,
        MockPlatformServiceProvider, StackResourceStateExt,
    };
    use alien_preflights::{mutations::InfrastructureDependenciesMutation, StackMutation};
    use std::sync::Arc;

    #[tokio::test]
    async fn repeated_setup_keeps_new_ordering_while_retaining_installed_grants() {
        for (narrow_grants, installed_broader) in [(false, false), (true, false), (true, true)] {
            let account = ServiceAccount::from_permission_profile(
                "execution-sa".into(),
                &PermissionProfile::new().resource("objects", ["storage/data-read"]),
                |id| alien_permissions::get_permission_set(id).cloned(),
            )
            .unwrap();
            let baseline = Stack::new("handoff".into())
                .add(
                    alien_core::RemoteStackManagement::new("management".into()).build(),
                    ResourceLifecycle::Frozen,
                )
                .add(account, ResourceLifecycle::Frozen)
                .build();
            let dependency = ResourceRef::new(
                alien_core::RemoteStackManagement::RESOURCE_TYPE,
                "management",
            );
            let config = DeploymentConfig::builder()
                .stack_settings(Default::default())
                .environment_variables(EnvironmentVariablesSnapshot {
                    variables: Vec::new(),
                    hash: String::new(),
                    created_at: String::new(),
                })
                .external_bindings(Default::default())
                .allow_frozen_changes(false)
                .build();
            let empty_state = StackState::with_resource_prefix(Platform::Aws, "test".into());
            assert!(InfrastructureDependenciesMutation.should_run(
                &baseline,
                &empty_state,
                &config
            ));
            let mut target = InfrastructureDependenciesMutation
                .mutate(baseline.clone(), &empty_state, &config)
                .await
                .unwrap();
            let entry = target.resources.get_mut("execution-sa").unwrap();
            assert!(baseline.resources["execution-sa"].dependencies.is_empty());
            assert_eq!(entry.dependencies, vec![dependency.clone()]);
            if narrow_grants {
                entry.config = Resource::new(ServiceAccount::new("execution-sa".into()).build());
            }
            // Setup re-imported the same role and grants with the new ordering
            // edge; the last successful release still has the older entry.
            let mut saved = StackState::with_resource_prefix(Platform::Aws, "test".into());
            for (id, entry) in baseline.resources() {
                let mut resource = StackResourceState::new_pending(
                    entry.config.resource_type().to_string(),
                    entry.config.clone(),
                    Some(ResourceLifecycle::Frozen),
                    Vec::new(),
                );
                resource.status = ResourceStatus::Running;
                if id == "execution-sa" && installed_broader {
                    // The role holds more than the baseline records, as after an earlier narrowing.
                    resource.config = Resource::new(
                        ServiceAccount::from_permission_profile(
                            "execution-sa".into(),
                            &PermissionProfile::new()
                                .resource("objects", ["storage/data-read", "storage/data-write"]),
                            |id| alien_permissions::get_permission_set(id).cloned(),
                        )
                        .unwrap(),
                    );
                }
                if id == "execution-sa" {
                    resource.dependencies = target.resources[id].dependencies.clone();
                    let controller: alien_infra::AwsServiceAccountController = serde_json::from_value(serde_json::json!({
                        "state": "ready", "roleArn": "arn:aws:iam::123456789012:role/test-execution-sa",
                        "roleName": "test-execution-sa", "stackPermissionsApplied": true
                    })).unwrap();
                    resource
                        .set_internal_controller(Some(Box::new(controller)))
                        .unwrap();
                } else {
                    resource
                        .set_internal_controller(Some(Box::new(
                            AwsRemoteStackManagementController::mock_ready("management"),
                        )))
                        .unwrap();
                }
                saved.resources.insert(id.clone(), resource);
            }
            let before = saved.resources["execution-sa"].clone();
            let result = handle_updating(
                DeploymentState {
                    status: DeploymentStatus::Updating,
                    platform: Platform::Aws,
                    current_release: None,
                    target_release: None,
                    stack_state: Some(saved),
                    error: None,
                    environment_info: None,
                    runtime_metadata: Some(alien_core::RuntimeMetadata {
                        initial_setup_authority: InitialSetupAuthority::ImportedHandoff,
                        prepared_stack: Some(baseline),
                        pending_prepared_stack: Some(target),
                        ..Default::default()
                    }),
                    retry_requested: false,
                    protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
                },
                config,
                ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
                Arc::new(MockPlatformServiceProvider::new()),
            )
            .await
            .unwrap();
            assert_eq!(result.state.status, DeploymentStatus::Running);
            let after = &result.state.stack_state.as_ref().unwrap().resources["execution-sa"];
            assert_eq!(after.status, ResourceStatus::Running);
            assert_eq!(after.config, before.config);
            assert_eq!(after.dependencies, before.dependencies);
            assert_eq!(after.internal_state, before.internal_state);
            assert!(after.previous_config.is_none());
            assert!(after.error.is_none());
            let prepared = result
                .state
                .runtime_metadata
                .unwrap()
                .prepared_stack
                .unwrap();
            assert_eq!(
                prepared.resources["execution-sa"].dependencies,
                vec![dependency]
            );
            // The persisted baseline keeps what the role has installed.
            assert_eq!(prepared.resources["execution-sa"].config, before.config);
        }
    }

    /// A release that drops a secret's grant also drops the edge from the vault to the identity.
    /// The installed role keeps the grant until setup, so the vault must not be planned for an
    /// update: on an imported install its controller would refuse, ending as update-failed.
    #[tokio::test]
    async fn a_narrowing_that_drops_a_grant_edge_plans_no_update() {
        let sa_ref = ResourceRef::new(ServiceAccount::RESOURCE_TYPE, "api-sa");
        let account = |profile: PermissionProfile| {
            ServiceAccount::from_permission_profile("api-sa".into(), &profile, |id| {
                alien_permissions::get_permission_set(id).cloned()
            })
            .unwrap()
        };
        let installed_account =
            account(PermissionProfile::new().resource("deployer-secrets", ["vault/data-read"]));
        let installed_profile =
            PermissionProfile::new().resource("deployer-secrets", ["vault/data-read"]);
        let stack = |account: ServiceAccount, vault_edge: bool| {
            let mut stack = Stack::new("narrowing".into())
                .add(
                    alien_core::Vault::new("deployer-secrets".into()).build(),
                    ResourceLifecycle::Frozen,
                )
                .add(account, ResourceLifecycle::Frozen)
                .build();
            stack.permissions.profiles.insert(
                "api".to_string(),
                if vault_edge {
                    installed_profile.clone()
                } else {
                    PermissionProfile::new()
                },
            );
            if vault_edge {
                stack
                    .resources
                    .get_mut("deployer-secrets")
                    .unwrap()
                    .dependencies
                    .push(sa_ref.clone());
            }
            stack
        };
        let baseline = stack(installed_account.clone(), true);
        let target = stack(account(PermissionProfile::new()), false);
        let config = DeploymentConfig::builder()
            .stack_settings(Default::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: Vec::new(),
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(Default::default())
            .allow_frozen_changes(false)
            .build();
        let mut saved = StackState::with_resource_prefix(Platform::Aws, "test".into());
        for (id, entry) in baseline.resources() {
            let mut resource = StackResourceState::new_pending(
                entry.config.resource_type().to_string(),
                entry.config.clone(),
                Some(ResourceLifecycle::Frozen),
                entry.dependencies.clone(),
            );
            resource.status = ResourceStatus::Running;
            if id == "api-sa" {
                let controller: AwsServiceAccountController =
                    serde_json::from_value(serde_json::json!({
                        "state": "ready", "roleArn": "arn:aws:iam::123456789012:role/test-api-sa",
                        "roleName": "test-api-sa", "stackPermissionsApplied": true
                    }))
                    .unwrap();
                resource
                    .set_internal_controller(Some(Box::new(controller)))
                    .unwrap();
            } else {
                let controller: alien_infra::AwsVaultController =
                    serde_json::from_value(serde_json::json!({
                        "state": "ready", "accountId": "123456789012", "region": "us-east-1",
                        "vaultPrefix": "deployer-secrets"
                    }))
                    .unwrap();
                resource
                    .set_internal_controller(Some(Box::new(controller)))
                    .unwrap();
            }
            saved.resources.insert(id.clone(), resource);
        }
        let before = saved.clone();
        let result = handle_updating(
            DeploymentState {
                status: DeploymentStatus::Updating,
                platform: Platform::Aws,
                current_release: None,
                target_release: None,
                stack_state: Some(saved),
                error: None,
                environment_info: None,
                runtime_metadata: Some(alien_core::RuntimeMetadata {
                    initial_setup_authority: InitialSetupAuthority::ImportedHandoff,
                    prepared_stack: Some(baseline),
                    pending_prepared_stack: Some(target),
                    ..Default::default()
                }),
                retry_requested: false,
                protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            },
            config,
            ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
            Arc::new(MockPlatformServiceProvider::new()),
        )
        .await
        .unwrap();
        assert_eq!(
            result.state.status,
            DeploymentStatus::Running,
            "{:?}",
            result.state.error
        );
        let after = result.state.stack_state.as_ref().unwrap();
        for id in ["api-sa", "deployer-secrets"] {
            assert_eq!(after.resources[id].status, ResourceStatus::Running);
            assert_eq!(after.resources[id].config, before.resources[id].config);
            assert_eq!(
                after.resources[id].dependencies,
                before.resources[id].dependencies
            );
            assert!(after.resources[id].previous_config.is_none());
            assert!(after.resources[id].error.is_none());
            assert_eq!(
                after.resources[id].internal_state,
                before.resources[id].internal_state
            );
        }
        // The persisted baseline keeps the installed grant and its edge.
        let prepared = result
            .state
            .runtime_metadata
            .unwrap()
            .prepared_stack
            .unwrap();
        assert_eq!(
            prepared.resources["deployer-secrets"].dependencies,
            vec![sa_ref]
        );
        assert_eq!(
            prepared.resources["api-sa"].config,
            Resource::new(installed_account)
        );
    }
}

#[cfg(test)]
mod removed_resources_tests {
    use super::*;
    use alien_infra::{DefaultPlatformServiceProvider, LoadedExtensions, PlatformServiceProvider};
    use std::sync::Arc;

    fn stack(extensions: &[&str]) -> Stack {
        serde_json::from_value(serde_json::json!({
            "id": "app",
            "resources": {},
            "extensions": extensions
                .iter()
                .map(|name| serde_json::json!({
                    "name": name,
                    "version": "1.0.0",
                    "digest": format!("sha256:{name}"),
                    "resourceTypes": {}
                }))
                .collect::<Vec<_>>()
        }))
        .unwrap()
    }

    /// What a process loaded for `extensions`: a hooks module for each, declaring no hooks.
    fn loaded(extensions: &[&str]) -> Arc<LoadedExtensions> {
        Arc::new(
            extensions
                .iter()
                .fold(LoadedExtensions::default(), |loaded, name| {
                    loaded.with_hooks(*name, crate::testing::no_hooks(name))
                }),
        )
    }

    fn provider(stack: &Stack, loaded: &Arc<LoadedExtensions>) -> DefaultPlatformServiceProvider {
        DefaultPlatformServiceProvider::default()
            .with_extensions(stack, loaded.clone())
            .unwrap()
    }

    fn state(current: &Stack, target: &Stack) -> DeploymentState {
        let release = |id: &str, stack: &Stack| ReleaseInfo {
            release_id: Some(id.to_string()),
            version: None,
            description: None,
            stack: stack.clone(),
            signed: None,
            signer_lists: Vec::new(),
        };
        DeploymentState {
            status: DeploymentStatus::Updating,
            platform: Platform::Aws,
            current_release: Some(release("rel_1", current)),
            target_release: Some(release("rel_2", target)),
            stack_state: None,
            environment_info: None,
            runtime_metadata: None,
            error: None,
            retry_requested: false,
            protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
        }
    }

    #[test]
    fn the_current_release_deletes_what_the_target_release_removes() {
        use crate::helpers::current_release_provider;
        let (acme, backups) = (stack(&["acme"]), stack(&["backups"]));
        let acme_loaded = loaded(&["acme"]);
        let target_loaded = loaded(&["backups"]);
        let current_loaded = loaded(&["acme"]);

        let same: Arc<dyn PlatformServiceProvider> = Arc::new(provider(&acme, &acme_loaded));
        let chosen = current_release_provider(&state(&acme, &acme), &same).unwrap();
        assert!(
            Arc::ptr_eq(&chosen, &same),
            "the same extensions share the provider"
        );

        let updating: Arc<dyn PlatformServiceProvider> = Arc::new(
            provider(&backups, &target_loaded)
                .with_current_release(&acme, current_loaded.clone())
                .unwrap(),
        );
        let chosen = current_release_provider(&state(&acme, &backups), &updating).unwrap();
        assert!(Arc::ptr_eq(&chosen.extensions().unwrap(), &current_loaded));

        let chosen = current_release_provider(&state(&stack(&[]), &backups), &updating).unwrap();
        assert!(
            chosen.extensions().is_none(),
            "a current release without extensions deletes with none"
        );

        let target_only: Arc<dyn PlatformServiceProvider> =
            Arc::new(provider(&backups, &target_loaded));
        let error = current_release_provider(&state(&acme, &backups), &target_only)
            .err()
            .expect("no provider for the current release's extensions");
        assert_eq!(error.code, "MISSING_CONFIGURATION", "{error}");
    }
}
