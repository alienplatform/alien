use std::{sync::Arc, time::Duration};

use alien_core::{
    ClientConfig, DeploymentConfig, DeploymentState, DeploymentStatus, InitialSetupAuthority,
    ResourceLifecycle, ResourceStatus, RuntimeMetadata, SetupScaffolding, StackState, StackStatus,
};
use alien_error::{AlienError, Context, ContextError};
use alien_infra::setup_scaffolding::{self, ScaffoldingProgress, SetupScaffoldingContext};
use alien_infra::{state_utils::StackStateExt, StackExecutor};
use tokio::time::sleep;
use tracing::{debug, info, warn};

use crate::{
    loop_contract::{LoopOperation, LoopOutcome, LoopResult, LoopStopReason},
    runner::{run_with_lease_renewal, DelayStrategy, RunnerPolicy, RunnerResult},
    transport::DeploymentLoopTransport,
    ErrorData, Result,
};

/// Run privileged setup teardown after runtime cleanup reached the handoff
/// point.
///
/// This is intentionally separate from the normal deployment step machine:
/// managers and agents stop at `TeardownRequired` or `RetentionRequired`, while
/// setup-authority callers such as the CLI can continue with their own credentials.
///
/// When the deployment keeps its data, this finishes retention: it stops expiry and
/// public reads on every retained store, then removes everything else the setup owns,
/// including the management identity and service accounts, and ends at `Retained`.
/// The retained resources keep their installed checkpoints for a later explicit erase.
///
/// When the `Deleted` checkpoint fails, the result reports
/// `state_persisted: false` and callers must finish with a final reconcile of
/// `state`; that reconcile records the completed teardown or finds the record
/// already gone.
pub async fn run_setup_teardown_after_handoff(
    state: &mut DeploymentState,
    config: &mut DeploymentConfig,
    client_config: &ClientConfig,
    deployment_id: &str,
    policy: &RunnerPolicy,
    transport: &dyn DeploymentLoopTransport,
    service_provider: Option<Arc<dyn alien_infra::PlatformServiceProvider>>,
) -> Result<Option<RunnerResult>> {
    run_with_lease_renewal(
        deployment_id,
        transport,
        run_setup_teardown_after_handoff_inner(
            state,
            config,
            client_config,
            deployment_id,
            policy,
            transport,
            service_provider,
        ),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_setup_teardown_after_handoff_inner(
    state: &mut DeploymentState,
    config: &mut DeploymentConfig,
    client_config: &ClientConfig,
    deployment_id: &str,
    policy: &RunnerPolicy,
    transport: &dyn DeploymentLoopTransport,
    service_provider: Option<Arc<dyn alien_infra::PlatformServiceProvider>>,
) -> Result<Option<RunnerResult>> {
    // Controllers mark and recognise what setup created by the deployment's own id; a stored
    // or supplied configuration cannot choose it, and a checkpoint that replaces the
    // configuration cannot drop it.
    config.deployment_id = Some(deployment_id.to_string());

    if !matches!(
        state.status,
        DeploymentStatus::TeardownRequired
            | DeploymentStatus::TeardownFailed
            | DeploymentStatus::RetentionRequired
    ) {
        return Ok(None);
    }

    if policy.operation != LoopOperation::Delete {
        return Err(AlienError::new(ErrorData::MissingConfiguration {
            message: "Setup teardown can only run during delete operations".to_string(),
        }));
    }

    // Checked before anything is checkpointed, so a retry of a broken record keeps its error.
    if state.stack_state.is_none() {
        return Err(AlienError::new(ErrorData::MissingConfiguration {
            message: "Stack state required for setup teardown".to_string(),
        }));
    }

    let service_provider = crate::helpers::service_provider_for(state, service_provider)?;
    let registry = crate::helpers::resource_registry(state, &service_provider)?;
    // The resources are deleted with the current release's interceptors.
    let service_provider = crate::helpers::current_release_provider(state, &service_provider)?;

    if state.protocol_version < alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION {
        let mut upgraded = state.clone();
        upgraded.protocol_version = alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION;
        checkpoint_setup_teardown_state(
            deployment_id,
            &mut upgraded,
            config,
            transport,
            None,
            Vec::new(),
        )
        .await?;
        *state = upgraded;
    }

    // Legacy TeardownRequired checkpoints may predate retention: absence of an
    // explicit choice keeps their installed data, so only an explicit erase
    // leaves nothing to preserve here.
    let retained = state
        .stack_state
        .as_ref()
        .map(|stack| crate::deleting::retained_resource_ids(state, stack))
        .unwrap_or_default();

    info!(
        deployment_id = %deployment_id,
        retained = ?retained,
        "Starting setup-owned teardown"
    );
    state.status = if retained.is_empty() {
        DeploymentStatus::TeardownRequired
    } else {
        DeploymentStatus::RetentionRequired
    };
    state.error = None;

    // Expiry must be off before the identities that could turn it back on, or
    // that a later erase would use, are removed.
    if !retained.is_empty() {
        let mut protection_steps = 0;
        loop {
            let stack_state = state.stack_state.as_ref().ok_or_else(|| {
                AlienError::new(ErrorData::MissingConfiguration {
                    message: "Stack state required for setup teardown".to_string(),
                })
            })?;
            let ready = match crate::deleting::protect_retained_data_for_handoff(
                state,
                stack_state,
                config,
                client_config,
                service_provider.as_ref(),
            )
            .await
            {
                Ok(ready) => ready,
                Err(error) => {
                    return failed_setup_teardown(
                        deployment_id,
                        state,
                        config,
                        transport,
                        error,
                        protection_steps,
                    )
                    .await;
                }
            };
            if ready {
                break;
            }
            protection_steps += 1;
            if protection_steps >= policy.max_steps {
                let error = AlienError::new(ErrorData::StackExecutionFailed {
                    message: format!(
                        "Retained data expiry controls did not finish disabling within {} checks. Inspect DynamoDB TTL status and retry deletion; data and access are unchanged.",
                        policy.max_steps
                    ),
                });
                fail_setup_teardown(deployment_id, state, config, transport, error).await?;
                return Ok(Some(RunnerResult {
                    loop_result: LoopResult {
                        stop_reason: LoopStopReason::BudgetExceeded,
                        outcome: LoopOutcome::Failure,
                        final_status: state.status,
                    },
                    steps_executed: protection_steps,
                    state_persisted: true,
                }));
            }
            checkpoint_setup_teardown_state(
                deployment_id,
                state,
                config,
                transport,
                Some(RETAINED_PROTECTION_DELAY_MS),
                Vec::new(),
            )
            .await?;
            if policy.delay_strategy == DelayStrategy::Yield {
                return Ok(Some(RunnerResult {
                    loop_result: LoopResult {
                        stop_reason: LoopStopReason::Delayed,
                        outcome: LoopOutcome::Neutral,
                        final_status: state.status,
                    },
                    steps_executed: protection_steps,
                    state_persisted: true,
                }));
            }
            sleep(Duration::from_millis(RETAINED_PROTECTION_DELAY_MS)).await;
        }
    }

    // Retention revokes the identities of a kept GCP registry.
    let registry_cleanup = match state.stack_state.as_ref() {
        Some(stack_state) => {
            alien_infra::revoke_retained_registry_identities(
                stack_state,
                &retained,
                client_config,
                service_provider.as_ref(),
            )
            .await
        }
        None => Ok(()),
    }
    .context(ErrorData::StackExecutionFailed {
        message: "Failed to clean up artifact registries during setup teardown".to_string(),
    });
    if let Err(error) = registry_cleanup {
        return failed_setup_teardown(deployment_id, state, config, transport, error, 0).await;
    }

    // Frozen teardown waits for this: the network cannot go while the scaffolding's group and
    // connector still hold interfaces in its subnets.
    let mut scaffolding_steps = 0;
    loop {
        scaffolding_steps += 1;
        let progress =
            match teardown_setup_scaffolding(state, client_config, service_provider.as_ref()).await
            {
                Ok(progress) => progress,
                Err(error) => {
                    return failed_setup_teardown(
                        deployment_id,
                        state,
                        config,
                        transport,
                        error,
                        scaffolding_steps,
                    )
                    .await;
                }
            };
        if progress == ScaffoldingProgress::Done {
            checkpoint_setup_teardown_state(
                deployment_id,
                state,
                config,
                transport,
                None,
                Vec::new(),
            )
            .await?;
            break;
        }
        if scaffolding_steps >= policy.max_steps {
            let error = AlienError::new(ErrorData::StackExecutionFailed {
                message: format!(
                    "Setup scaffolding teardown did not complete within {} steps; still waiting on {}",
                    policy.max_steps,
                    outstanding_scaffolding(state)
                ),
            });
            fail_setup_teardown(deployment_id, state, config, transport, error).await?;
            return Ok(Some(RunnerResult {
                loop_result: LoopResult {
                    stop_reason: LoopStopReason::BudgetExceeded,
                    outcome: LoopOutcome::Failure,
                    final_status: state.status,
                },
                steps_executed: scaffolding_steps,
                state_persisted: true,
            }));
        }
        checkpoint_setup_teardown_state(
            deployment_id,
            state,
            config,
            transport,
            Some(SCAFFOLDING_TEARDOWN_DELAY_MS),
            Vec::new(),
        )
        .await?;
        if policy.delay_strategy == DelayStrategy::Yield {
            return Ok(Some(RunnerResult {
                loop_result: LoopResult {
                    stop_reason: LoopStopReason::Delayed,
                    outcome: LoopOutcome::Neutral,
                    final_status: state.status,
                },
                steps_executed: scaffolding_steps,
                state_persisted: true,
            }));
        }
        sleep(Duration::from_millis(SCAFFOLDING_TEARDOWN_DELAY_MS)).await;
    }

    let mut stack_state = state.stack_state.take().ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: "Stack state required for setup teardown".to_string(),
        })
    })?;

    config.deletion_policy = crate::deleting::deletion_policy(state);
    // A later erase runs with setup credentials after runtime access was removed.
    let lifecycles = if config.deletion_policy == alien_core::DeletionPolicy::Erase {
        vec![ResourceLifecycle::Frozen, ResourceLifecycle::Live]
    } else {
        vec![ResourceLifecycle::Frozen]
    };

    let executor = match StackExecutor::for_deletion_with_service_provider(
        client_config.clone(),
        config,
        service_provider,
        Some(lifecycles.clone()),
    )
    .and_then(|executor| {
        executor
            .with_resource_registry(registry)
            .preserving_resources(&stack_state, retained.clone())
    })
    .context(ErrorData::StackExecutionFailed {
        message: "Failed to create stack executor for setup teardown".to_string(),
    }) {
        Ok(executor) => executor,
        Err(error) => {
            state.stack_state = Some(stack_state);
            return Err(error);
        }
    };

    let prepared = if retained.is_empty() {
        stack_state.prepare_for_teardown_with_lifecycle_filter(&lifecycles)
    } else {
        executor.prepare_for_deletion(&mut stack_state)
    };
    let prepared = match prepared.context(ErrorData::StackExecutionFailed {
        message: "Failed to prepare setup-owned resources for teardown".to_string(),
    }) {
        Ok(prepared) => prepared,
        Err(error) => {
            state.stack_state = Some(stack_state);
            return failed_setup_teardown(deployment_id, state, config, transport, error, 0).await;
        }
    };
    info!(
        deployment_id = %deployment_id,
        prepared_count = prepared.len(),
        prepared = ?prepared,
        "Prepared setup-owned resources for teardown"
    );

    state.stack_state = Some(stack_state);
    checkpoint_setup_teardown_state(deployment_id, state, config, transport, None, Vec::new())
        .await?;

    for step_count in 1..=policy.max_steps {
        let status = setup_teardown_status(
            state.stack_state.as_ref().ok_or_else(|| {
                AlienError::new(ErrorData::MissingConfiguration {
                    message: "Stack state required during setup teardown".to_string(),
                })
            })?,
            &lifecycles,
            |resource_id| executor.preserves_resource(resource_id),
        )?;

        match status {
            StackStatus::Deleted if !retained.is_empty() => {
                // The record stays, so this checkpoint decides the outcome.
                state.status = DeploymentStatus::Retained;
                state.error = None;
                checkpoint_setup_teardown_state(
                    deployment_id,
                    state,
                    config,
                    transport,
                    None,
                    Vec::new(),
                )
                .await?;
                info!(
                    deployment_id = %deployment_id,
                    retained = ?retained,
                    "Setup teardown finished; data retained"
                );
                return Ok(Some(RunnerResult {
                    loop_result: LoopResult {
                        stop_reason: LoopStopReason::Synced,
                        outcome: LoopOutcome::Success,
                        final_status: state.status,
                    },
                    steps_executed: step_count - 1,
                    state_persisted: true,
                }));
            }
            StackStatus::Deleted => {
                state.status = DeploymentStatus::Deleted;
                state.error = None;
                // Every setup-authority caller finishes with a final reconcile of this same
                // state, which decides whether the deletion was recorded: it succeeds when the
                // manager persists it and treats a record that is already gone as deleted. A
                // failure here must not decide the outcome on its own, because a manager can
                // remove the record and then fail work it does after that commit.
                let checkpoint = checkpoint_setup_teardown_state(
                    deployment_id,
                    state,
                    config,
                    transport,
                    None,
                    Vec::new(),
                )
                .await;
                if let Err(error) = &checkpoint {
                    warn!(
                        deployment_id = %deployment_id,
                        error = %error,
                        "Deleted checkpoint failed; the final reconcile retries it"
                    );
                }
                return Ok(Some(RunnerResult {
                    loop_result: LoopResult {
                        stop_reason: LoopStopReason::Deleted,
                        outcome: LoopOutcome::Success,
                        final_status: state.status,
                    },
                    steps_executed: step_count - 1,
                    state_persisted: checkpoint.is_ok(),
                }));
            }
            StackStatus::Failure => {
                let error = setup_resource_teardown_error(state.stack_state.as_ref());
                return failed_setup_teardown(
                    deployment_id,
                    state,
                    config,
                    transport,
                    error,
                    step_count - 1,
                )
                .await;
            }
            StackStatus::Pending | StackStatus::InProgress | StackStatus::Running => {}
        }

        // Keep the last checkpoint in `state` while the cloud operation is in flight. Lease loss
        // cancels this future; retaining the checkpoint lets the next owner resume safely even if
        // cancellation happens after the provider has started a long-running deletion.
        let current_stack_state = state.stack_state.clone().ok_or_else(|| {
            AlienError::new(ErrorData::MissingConfiguration {
                message: "Stack state required for setup teardown step".to_string(),
            })
        })?;
        let step_result = match executor.step(current_stack_state).await.context(
            ErrorData::StackExecutionFailed {
                message: "Failed to execute setup teardown step".to_string(),
            },
        ) {
            Ok(step_result) => step_result,
            Err(error) => {
                return failed_setup_teardown(
                    deployment_id,
                    state,
                    config,
                    transport,
                    error,
                    step_count,
                )
                .await;
            }
        };
        let suggested_delay_ms = step_result.suggested_delay_ms;
        let heartbeats = step_result.heartbeats.clone();
        state.stack_state = Some(step_result.next_state);

        checkpoint_setup_teardown_state(
            deployment_id,
            state,
            config,
            transport,
            suggested_delay_ms,
            heartbeats,
        )
        .await?;

        if let Some(delay_ms) = suggested_delay_ms {
            if policy.delay_strategy == DelayStrategy::Yield {
                debug!(
                    deployment_id = %deployment_id,
                    delay_ms,
                    "Setup teardown step requested a delay; yielding"
                );
                return Ok(Some(RunnerResult {
                    loop_result: LoopResult {
                        stop_reason: LoopStopReason::Delayed,
                        outcome: LoopOutcome::Neutral,
                        final_status: state.status,
                    },
                    steps_executed: step_count,
                    state_persisted: true,
                }));
            }
            sleep(Duration::from_millis(delay_ms)).await;
        }
    }

    let error = AlienError::new(ErrorData::StackExecutionFailed {
        message: format!(
            "Setup-owned resource teardown did not complete within {} steps",
            policy.max_steps
        ),
    });
    fail_setup_teardown(deployment_id, state, config, transport, error.clone()).await?;

    Ok(Some(RunnerResult {
        loop_result: LoopResult {
            stop_reason: LoopStopReason::BudgetExceeded,
            outcome: LoopOutcome::Failure,
            final_status: state.status,
        },
        steps_executed: policy.max_steps,
        state_persisted: true,
    }))
}

/// The next object each sandbox's scaffolding teardown waits on. The record drops each object once
/// it is gone, so this is what AWS has not released.
fn outstanding_scaffolding(state: &DeploymentState) -> String {
    let outstanding: Vec<String> = state
        .runtime_metadata
        .iter()
        .flat_map(|metadata| &metadata.setup_scaffolding)
        .map(|(resource_id, scaffolding)| match scaffolding {
            SetupScaffolding::AwsSandbox { image_arn: Some(image), .. } => {
                format!("sandbox '{resource_id}': MicroVM image '{image}'")
            }
            SetupScaffolding::AwsSandbox { egress: Some(egress), build_role_name, image_arn: None } => {
                match (&egress.connector_request, &egress.connector_arn, &egress.security_group_id) {
                    (Some(request), _, _) => format!(
                        "sandbox '{resource_id}': Cloud Control request '{request}' for its network connector"
                    ),
                    (None, Some(connector), _) => {
                        format!("sandbox '{resource_id}': network connector '{connector}'")
                    }
                    (None, None, Some(group)) => format!(
                        "sandbox '{resource_id}': security group '{group}', which network interfaces still hold"
                    ),
                    (None, None, None) => format!(
                        "sandbox '{resource_id}': roles '{}' and '{build_role_name}'",
                        egress.operator_role_name
                    ),
                }
            }
            SetupScaffolding::AwsSandbox { egress: None, build_role_name, image_arn: None } => {
                format!("sandbox '{resource_id}': role '{build_role_name}'")
            }
        })
        .chain(
            state
                .runtime_metadata
                .iter()
                .flat_map(|metadata| &metadata.gcp_sandbox_scaffolding)
                .map(|(resource_id, record)| {
                    format!(
                        "sandbox '{resource_id}': image repository '{}' and role '{}'",
                        record.image_repository, record.write_role
                    )
                }),
        )
        .collect();
    if outstanding.is_empty() {
        "nothing recorded".to_string()
    } else {
        outstanding.join("; ")
    }
}

/// How long to wait before reading DynamoDB TTL status again while it is disabling.
const RETAINED_PROTECTION_DELAY_MS: u64 = 30_000;

/// How long to wait before asking again whether AWS has released what holds a scaffolding object.
const SCAFFOLDING_TEARDOWN_DELAY_MS: u64 = 15_000;

/// Only a direct setup scaffolds; an imported setup's template owns and removes its own. A stack
/// that scaffolds anything counts even with an empty record, which a lost checkpoint can leave.
pub(crate) fn has_setup_scaffolding(
    runtime_metadata: Option<&RuntimeMetadata>,
    platform: alien_core::Platform,
) -> bool {
    runtime_metadata.is_some_and(|metadata| {
        metadata.initial_setup_authority == InitialSetupAuthority::DirectSetup
            && (!metadata.setup_scaffolding.is_empty()
                || !metadata.gcp_sandbox_scaffolding.is_empty()
                || metadata
                    .prepared_stack
                    .as_ref()
                    .is_some_and(|stack| setup_scaffolding::scaffolds_any(stack, platform)))
    })
}

async fn teardown_setup_scaffolding(
    state: &mut DeploymentState,
    client_config: &ClientConfig,
    service_provider: &dyn alien_infra::PlatformServiceProvider,
) -> Result<ScaffoldingProgress> {
    let platform = state.platform;
    if !has_setup_scaffolding(state.runtime_metadata.as_ref(), platform) {
        return Ok(ScaffoldingProgress::Done);
    }
    let Some(runtime_metadata) = state.runtime_metadata.as_mut() else {
        return Ok(ScaffoldingProgress::Done);
    };
    let resource_prefix = state
        .stack_state
        .as_ref()
        .map(|stack_state| stack_state.resource_prefix.clone())
        .ok_or_else(|| {
            AlienError::new(ErrorData::MissingConfiguration {
                message: "Stack state required for setup teardown".to_string(),
            })
        })?;
    let ctx = SetupScaffoldingContext {
        client_config,
        service_provider,
        resource_prefix: &resource_prefix,
    };
    if let Some(stack) = runtime_metadata.prepared_stack.as_ref() {
        setup_scaffolding::recover_unrecorded(
            &ctx,
            stack,
            platform,
            &mut runtime_metadata.setup_scaffolding,
            &mut runtime_metadata.gcp_sandbox_scaffolding,
        )
        .await
        .context(ErrorData::StackExecutionFailed {
            message: "Failed to look for setup scaffolding the record does not hold".to_string(),
        })?;
    }
    setup_scaffolding::teardown(
        &ctx,
        &mut runtime_metadata.setup_scaffolding,
        &mut runtime_metadata.gcp_sandbox_scaffolding,
    )
    .await
    .context(ErrorData::StackExecutionFailed {
        message: "Failed to delete setup scaffolding".to_string(),
    })
}

/// Records a failed setup teardown and reports the failure as persisted.
///
/// Persisting the failure (keeping `RetentionRequired` when data remains) ends this attempt.
/// The caller must then
/// only release its lease: a further reconcile addresses an attempt that no longer exists, is
/// refused, and that refusal would be reported in place of `error`. With `state_persisted` set,
/// the caller releases the lease and reports `state.error`.
async fn failed_setup_teardown(
    deployment_id: &str,
    state: &mut DeploymentState,
    config: &mut DeploymentConfig,
    transport: &dyn DeploymentLoopTransport,
    error: AlienError<ErrorData>,
    steps_executed: usize,
) -> Result<Option<RunnerResult>> {
    fail_setup_teardown(deployment_id, state, config, transport, error).await?;
    Ok(Some(RunnerResult {
        loop_result: LoopResult {
            stop_reason: LoopStopReason::Failed,
            outcome: LoopOutcome::Failure,
            final_status: state.status,
        },
        steps_executed,
        state_persisted: true,
    }))
}

/// The teardown error for setup-owned resources that failed to delete, caused by the first
/// failed resource's own error, so the reason (for example a denied delete and the objects it
/// left) reaches whoever ran the teardown.
fn setup_resource_teardown_error(stack_state: Option<&StackState>) -> AlienError<ErrorData> {
    let mut failed: Vec<_> = stack_state
        .into_iter()
        .flat_map(|stack_state| stack_state.resources.iter())
        .filter(|(_, resource)| resource.status == ResourceStatus::DeleteFailed)
        .filter_map(|(id, resource)| resource.error.as_ref().map(|error| (id, error)))
        .collect();
    failed.sort_by(|(a, _), (b, _)| a.cmp(b));
    let Some((_, cause)) = failed.first() else {
        return AlienError::new(ErrorData::StackExecutionFailed {
            message: "Setup-owned resource teardown failed".to_string(),
        });
    };
    let ids = failed
        .iter()
        .map(|(id, _)| format!("'{id}'"))
        .collect::<Vec<_>>()
        .join(", ");
    (*cause).clone().context(ErrorData::StackExecutionFailed {
        message: format!("Setup-owned resource teardown failed for {ids}"),
    })
}

async fn fail_setup_teardown(
    deployment_id: &str,
    state: &mut DeploymentState,
    config: &mut DeploymentConfig,
    transport: &dyn DeploymentLoopTransport,
    error: AlienError<ErrorData>,
) -> Result<()> {
    state.status = if state.status == DeploymentStatus::RetentionRequired {
        DeploymentStatus::RetentionRequired
    } else {
        DeploymentStatus::TeardownFailed
    };
    state.error = Some(error.into_generic());
    checkpoint_setup_teardown_state(deployment_id, state, config, transport, None, Vec::new()).await
}

async fn checkpoint_setup_teardown_state(
    deployment_id: &str,
    state: &mut DeploymentState,
    config: &mut DeploymentConfig,
    transport: &dyn DeploymentLoopTransport,
    suggested_delay_ms: Option<u64>,
    heartbeats: Vec<alien_core::ResourceHeartbeat>,
) -> Result<()> {
    match transport
        .reconcile_step(
            deployment_id,
            state,
            config,
            false,
            suggested_delay_ms,
            heartbeats,
            Vec::new(),
        )
        .await
        .context(ErrorData::StackExecutionFailed {
            message: "Failed to checkpoint setup teardown".to_string(),
        }) {
        Ok(reconciled) => {
            if let Some(updated_state) = reconciled.state {
                *state = updated_state;
            }
            if let Some(updated_config) = reconciled.config {
                *config = updated_config;
            }
            config.deployment_id = Some(deployment_id.to_string());
            Ok(())
        }
        Err(error) => {
            warn!(deployment_id = %deployment_id, error = %error, "Failed to checkpoint setup teardown");
            Err(error)
        }
    }
}

fn setup_teardown_status(
    stack_state: &StackState,
    lifecycles: &[ResourceLifecycle],
    preserved: impl Fn(&str) -> bool,
) -> Result<StackStatus> {
    let mut statuses = Vec::new();
    for (resource_id, resource) in &stack_state.resources {
        if preserved(resource_id) {
            continue;
        }
        match resource.lifecycle {
            Some(lifecycle) if lifecycles.contains(&lifecycle) => statuses.push(resource.status),
            Some(_) => {}
            None => {
                return Err(AlienError::new(ErrorData::MissingConfiguration {
                    message: format!(
                        "Resource '{}' is missing lifecycle metadata required for setup teardown",
                        resource.config.id()
                    ),
                }));
            }
        }
    }

    if statuses.is_empty() {
        return Ok(StackStatus::Deleted);
    }

    StackState::compute_stack_status_from_resources(&statuses).context(
        ErrorData::StackExecutionFailed {
            message: "Failed to compute setup teardown status".to_string(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::StepReconcileResult;
    use alien_aws_clients::{iam::MockIamApi, AwsClientConfig, AwsClientConfigExt as _};
    use alien_core::{EnvironmentVariablesSnapshot, Platform, SetupScaffolding, StackSettings};
    use alien_infra::MockPlatformServiceProvider;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// Teardown also looks for groups setup made that the record lost; these tests have none.
    fn no_other_tagged_group(ec2: &mut alien_aws_clients::ec2::MockEc2Api) {
        ec2.expect_describe_security_groups().returning(|_| {
            Ok(alien_aws_clients::ec2::DescribeSecurityGroupsResponse {
                security_group_info: None,
                next_token: None,
            })
        });
    }

    const BUILD_ROLE: &str = "test-agents-build";

    #[derive(Default)]
    struct RecordingTransport {
        checkpoints: Mutex<Vec<DeploymentState>>,
    }

    #[async_trait::async_trait]
    impl DeploymentLoopTransport for RecordingTransport {
        async fn reconcile_step(
            &self,
            _deployment_id: &str,
            state: &DeploymentState,
            _config: &DeploymentConfig,
            _update_heartbeat: bool,
            _suggested_delay_ms: Option<u64>,
            _heartbeats: Vec<alien_core::ResourceHeartbeat>,
            _observed_inventory_batches: Vec<alien_core::ObservedInventoryBatch>,
        ) -> std::result::Result<StepReconcileResult, AlienError> {
            self.checkpoints.lock().unwrap().push(state.clone());
            Ok(StepReconcileResult {
                state: None,
                config: None,
            })
        }
    }

    /// Records every checkpoint and fails the ones reporting `fail_status`.
    struct FailingTransport {
        fail_status: DeploymentStatus,
        checkpoints: Mutex<Vec<DeploymentStatus>>,
    }

    #[async_trait::async_trait]
    impl DeploymentLoopTransport for FailingTransport {
        async fn reconcile_step(
            &self,
            _deployment_id: &str,
            state: &DeploymentState,
            _config: &DeploymentConfig,
            _update_heartbeat: bool,
            _suggested_delay_ms: Option<u64>,
            _heartbeats: Vec<alien_core::ResourceHeartbeat>,
            _observed_inventory_batches: Vec<alien_core::ObservedInventoryBatch>,
        ) -> std::result::Result<StepReconcileResult, AlienError> {
            self.checkpoints.lock().unwrap().push(state.status);
            if state.status == self.fail_status {
                // What a manager answers when work after its commit fails.
                return Err(AlienError::new(alien_error::GenericError {
                    message: "Internal server error".to_string(),
                }));
            }
            Ok(StepReconcileResult {
                state: None,
                config: None,
            })
        }
    }

    /// A checkpoint that answers with the stored configuration, which never holds the id.
    struct ReplacingTransport;

    #[async_trait::async_trait]
    impl DeploymentLoopTransport for ReplacingTransport {
        async fn reconcile_step(
            &self,
            _deployment_id: &str,
            _state: &DeploymentState,
            config: &DeploymentConfig,
            _update_heartbeat: bool,
            _suggested_delay_ms: Option<u64>,
            _heartbeats: Vec<alien_core::ResourceHeartbeat>,
            _observed_inventory_batches: Vec<alien_core::ObservedInventoryBatch>,
        ) -> std::result::Result<StepReconcileResult, AlienError> {
            let mut stored = config.clone();
            stored.deployment_id = None;
            Ok(StepReconcileResult {
                state: None,
                config: Some(stored),
            })
        }
    }

    /// Teardown started from a configuration without the deployment id (the deploy CLI's
    /// deletion and a resumed destroy build one) sets it, and a checkpoint that replaces the
    /// configuration cannot drop it: controllers recognise what setup created by that id.
    #[tokio::test]
    async fn teardown_sets_the_deployment_id_and_keeps_it_through_a_checkpoint() {
        let mut state = DeploymentState {
            runtime_metadata: None,
            ..teardown_required(InitialSetupAuthority::DirectSetup)
        };
        let mut config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(alien_core::ExternalBindings::default())
            .allow_frozen_changes(false)
            .build();
        assert!(config.deployment_id.is_none());
        run_setup_teardown_after_handoff(
            &mut state,
            &mut config,
            &ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
            "dep_test",
            &RunnerPolicy {
                operation: LoopOperation::Delete,
                delay_strategy: DelayStrategy::Inline,
                ..Default::default()
            },
            &ReplacingTransport,
            Some(Arc::new(MockPlatformServiceProvider::new())),
        )
        .await
        .expect("teardown runs");
        assert_eq!(config.deployment_id.as_deref(), Some("dep_test"));
    }

    /// Setup teardown with nothing left to delete: no scaffolding, no setup-owned resources.
    async fn teardown_of_empty_setup(
        fail_status: DeploymentStatus,
    ) -> (
        DeploymentState,
        Result<Option<RunnerResult>>,
        Vec<DeploymentStatus>,
    ) {
        let transport = FailingTransport {
            fail_status,
            checkpoints: Mutex::new(Vec::new()),
        };
        let mut state = DeploymentState {
            runtime_metadata: None,
            ..teardown_required(InitialSetupAuthority::DirectSetup)
        };
        let mut config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(alien_core::ExternalBindings::default())
            .allow_frozen_changes(false)
            .build();
        let result = run_setup_teardown_after_handoff(
            &mut state,
            &mut config,
            &ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
            "dep_test",
            &RunnerPolicy {
                operation: LoopOperation::Delete,
                delay_strategy: DelayStrategy::Inline,
                ..Default::default()
            },
            &transport,
            Some(Arc::new(MockPlatformServiceProvider::new())),
        )
        .await;
        let checkpoints = transport.checkpoints.into_inner().unwrap();
        (state, result, checkpoints)
    }

    /// The manager can remove the record on the `Deleted` checkpoint and still answer with an
    /// error. Teardown is done; the caller's final reconcile of the same state decides.
    #[tokio::test]
    async fn a_failed_deleted_checkpoint_leaves_the_outcome_to_the_final_reconcile() {
        let (state, result, checkpoints) = teardown_of_empty_setup(DeploymentStatus::Deleted).await;

        let result = result
            .expect("teardown that deleted everything must not fail on its last checkpoint")
            .expect("teardown ran");
        assert_eq!(result.loop_result.outcome, LoopOutcome::Success);
        assert_eq!(result.loop_result.stop_reason, LoopStopReason::Deleted);
        assert_eq!(result.loop_result.final_status, DeploymentStatus::Deleted);
        assert!(
            !result.state_persisted,
            "an unconfirmed deletion must be left to the final reconcile"
        );
        assert_eq!(state.status, DeploymentStatus::Deleted);
        assert!(state.error.is_none());
        assert_eq!(
            checkpoints.last(),
            Some(&DeploymentStatus::Deleted),
            "the deleted state was sent before teardown returned"
        );
    }

    /// An earlier checkpoint still fails teardown: the record remains, and the next run resumes it.
    #[tokio::test]
    async fn a_failed_checkpoint_before_deletion_fails_teardown() {
        let (state, result, checkpoints) =
            teardown_of_empty_setup(DeploymentStatus::TeardownRequired).await;

        result.expect_err("a lost progress checkpoint must fail teardown");
        assert_eq!(checkpoints, vec![DeploymentStatus::TeardownRequired]);
        assert_eq!(state.status, DeploymentStatus::TeardownRequired);
    }

    fn teardown_required(authority: InitialSetupAuthority) -> DeploymentState {
        DeploymentState {
            status: DeploymentStatus::TeardownRequired,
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
                initial_setup_authority: authority,
                setup_scaffolding: BTreeMap::from([(
                    "agents".to_string(),
                    SetupScaffolding::AwsSandbox {
                        build_role_name: BUILD_ROLE.to_string(),
                        egress: None,
                        image_arn: None,
                    },
                )]),
                ..Default::default()
            }),
        }
    }

    async fn run(
        state: &mut DeploymentState,
        provider: MockPlatformServiceProvider,
        transport: &RecordingTransport,
    ) -> Result<Option<RunnerResult>> {
        run_with(state, provider, transport, DelayStrategy::Inline).await
    }

    async fn run_with(
        state: &mut DeploymentState,
        provider: MockPlatformServiceProvider,
        transport: &RecordingTransport,
        delay_strategy: DelayStrategy,
    ) -> Result<Option<RunnerResult>> {
        let mut config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(alien_core::ExternalBindings::default())
            .allow_frozen_changes(false)
            .build();
        run_setup_teardown_after_handoff(
            state,
            &mut config,
            &ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
            "dep_test",
            &RunnerPolicy {
                operation: LoopOperation::Delete,
                delay_strategy,
                ..Default::default()
            },
            transport,
            Some(Arc::new(provider)),
        )
        .await
    }

    const TABLE_ARN: &str = "arn:aws:dynamodb:us-east-1:123456789012:table/test-ledger";

    /// A legacy (no recorded choice) deletion that runtime cleanup handed off with setup-owned
    /// data: a bucket with an expiry rule, a table with TTL, and the sandbox build role.
    fn legacy_retained_handoff() -> DeploymentState {
        let mut state = teardown_required(InitialSetupAuthority::DirectSetup);
        state.protocol_version = 3;
        let stack = state.stack_state.as_mut().unwrap();
        let mut data = alien_core::StackResourceState::new_pending(
            "storage".to_string(),
            alien_core::Resource::new(alien_core::Storage::new("data".to_string()).build()),
            None,
            Vec::new(),
        );
        data.lifecycle = Some(ResourceLifecycle::Frozen);
        data.status = ResourceStatus::Running;
        data.internal_state = Some(serde_json::json!({
            "type": "AwsStorageController",
            "_controllerStateVersion": 1,
            "state": "ready",
            "bucketName": "test-data",
        }));
        stack.resources.insert("data".into(), data);
        let mut ledger = alien_core::StackResourceState::new_pending(
            "kv".to_string(),
            alien_core::Resource::new(alien_core::Kv::new("ledger".to_string()).build()),
            None,
            Vec::new(),
        );
        ledger.lifecycle = Some(ResourceLifecycle::Frozen);
        ledger.status = ResourceStatus::Running;
        ledger.internal_state = Some(serde_json::json!({
            "type": "AwsKvController",
            "_controllerStateVersion": 1,
            "state": "ready",
            "tableName": "test-ledger",
            "tableArn": TABLE_ARN,
        }));
        stack.resources.insert("ledger".into(), ledger);
        let mut old = serde_json::to_value(state).unwrap();
        old["runtimeMetadata"]
            .as_object_mut()
            .unwrap()
            .remove("deletionPolicy");
        serde_json::from_value(old).unwrap()
    }

    /// S3 with one expiry rule until it is deleted.
    fn s3_with_expiry(lifecycle_deletes: usize) -> alien_aws_clients::s3::MockS3Api {
        let mut s3 = alien_aws_clients::s3::MockS3Api::new();
        s3.expect_get_bucket_tagging().returning(|bucket| {
            assert_eq!(bucket, "test-data");
            Ok(alien_core::standard_resource_tags("test", "data"))
        });
        let rules = Arc::new(Mutex::new(true));
        let read = rules.clone();
        s3.expect_get_bucket_lifecycle_configuration()
            .returning(move |_| {
                if *read.lock().unwrap() {
                    Ok(alien_aws_clients::s3::LifecycleConfiguration {
                        rules: vec![alien_aws_clients::s3::LifecycleRule::builder()
                            .id("expire".into())
                            .status(alien_aws_clients::s3::LifecycleRuleStatus::Enabled)
                            .filter(alien_aws_clients::s3::LifecycleRuleFilter::default())
                            .expiration(
                                alien_aws_clients::s3::LifecycleExpiration::builder()
                                    .days(1)
                                    .build(),
                            )
                            .build()],
                        ..Default::default()
                    })
                } else {
                    Ok(alien_aws_clients::s3::LifecycleConfiguration::default())
                }
            });
        s3.expect_delete_bucket_lifecycle()
            .times(lifecycle_deletes)
            .returning(move |bucket| {
                assert_eq!(bucket, "test-data");
                *rules.lock().unwrap() = false;
                Ok(())
            });
        s3
    }

    fn dynamodb_with_ttl(
        status: Arc<Mutex<&'static str>>,
        disables: usize,
    ) -> alien_aws_clients::dynamodb::MockDynamoDbApi {
        let mut dynamodb = alien_aws_clients::dynamodb::MockDynamoDbApi::new();
        dynamodb.expect_describe_table().returning(|request| {
            assert_eq!(request.table_name, "test-ledger");
            Ok(
                serde_json::from_value(serde_json::json!({"Table":{"TableArn":TABLE_ARN}}))
                    .unwrap(),
            )
        });
        dynamodb.expect_list_tags_of_resource().returning(|_| {
            let tags: Vec<serde_json::Value> = alien_core::standard_resource_tags("test", "ledger")
                .into_iter()
                .map(|(key, value)| serde_json::json!({"Key":key,"Value":value}))
                .collect();
            Ok(serde_json::from_value(serde_json::json!({"Tags":tags})).unwrap())
        });
        let read = status.clone();
        dynamodb.expect_describe_time_to_live().returning(move |_| {
            Ok(serde_json::from_value(serde_json::json!({"TimeToLiveDescription":{"TimeToLiveStatus":*read.lock().unwrap(),"AttributeName":"expiresAt"}})).unwrap())
        });
        dynamodb
            .expect_update_time_to_live()
            .times(disables)
            .returning(move |request| {
                assert!(!request.time_to_live_specification.enabled);
                *status.lock().unwrap() = "DISABLING";
                Ok(alien_aws_clients::dynamodb::UpdateTimeToLiveResponse {
                    time_to_live_specification: None,
                })
            });
        dynamodb
    }

    fn data_provider(
        s3: alien_aws_clients::s3::MockS3Api,
        dynamodb: alien_aws_clients::dynamodb::MockDynamoDbApi,
        iam: Option<MockIamApi>,
    ) -> MockPlatformServiceProvider {
        let s3 = Arc::new(s3);
        let dynamodb = Arc::new(dynamodb);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_s3_client()
            .returning(move |_| Ok(s3.clone()));
        provider
            .expect_get_aws_dynamodb_client()
            .returning(move |_| Ok(dynamodb.clone()));
        if let Some(iam) = iam {
            let iam = Arc::new(iam);
            provider
                .expect_get_aws_iam_client()
                .returning(move |_| Ok(iam.clone()));
        }
        provider
    }

    fn build_role_deleted_once() -> MockIamApi {
        let mut iam = MockIamApi::new();
        iam.expect_delete_role_policy()
            .withf(|role, policy| role == BUILD_ROLE && policy == "sandbox-image-build")
            .times(1)
            .returning(|_, _| Ok(()));
        iam.expect_delete_role()
            .withf(|role| role == BUILD_ROLE)
            .times(1)
            .returning(|_| Ok(()));
        iam
    }

    /// Retention ends at `Retained`: expiry is off on setup-owned data, the access setup made is
    /// gone, and the data keeps its installed checkpoints for a later explicit erase.
    #[tokio::test]
    async fn legacy_retained_teardown_stops_expiry_removes_access_and_keeps_data() {
        let transport = RecordingTransport::default();
        let mut state = legacy_retained_handoff();
        let before = state.stack_state.as_ref().unwrap().resources.clone();
        let ttl = Arc::new(Mutex::new("DISABLED"));
        let provider = data_provider(
            s3_with_expiry(1),
            dynamodb_with_ttl(ttl, 0),
            Some(build_role_deleted_once()),
        );

        let result = run(&mut state, provider, &transport)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(result.loop_result.outcome, LoopOutcome::Success);
        assert_eq!(result.loop_result.stop_reason, LoopStopReason::Synced);
        assert_eq!(state.status, DeploymentStatus::Retained);
        assert!(state
            .runtime_metadata
            .as_ref()
            .unwrap()
            .setup_scaffolding
            .is_empty());
        for id in ["data", "ledger"] {
            assert_eq!(
                serde_json::to_value(&state.stack_state.as_ref().unwrap().resources[id]).unwrap(),
                serde_json::to_value(&before[id]).unwrap(),
                "{id} keeps its installed checkpoint"
            );
        }
        let checkpoints = transport.checkpoints.lock().unwrap();
        assert_eq!(
            checkpoints[0].protocol_version,
            alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION
        );
        // After the protocol upgrade, which rewrites the record as it was, no checkpoint offers
        // the legacy teardown state that cached clients would destroy.
        assert!(checkpoints[1..]
            .iter()
            .all(|checkpoint| checkpoint.status != DeploymentStatus::TeardownRequired));
        assert_eq!(
            checkpoints.last().unwrap().status,
            DeploymentStatus::Retained
        );
        drop(checkpoints);

        // Finished retention is not run again.
        assert!(
            run(&mut state, MockPlatformServiceProvider::new(), &transport)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn retained_teardown_failure_keeps_retention_required_with_error() {
        let transport = RecordingTransport::default();
        let mut state = legacy_retained_handoff();
        let mut iam = MockIamApi::new();
        iam.expect_delete_role_policy()
            .times(1)
            .returning(|role, _| {
                Err(AlienError::new(
                    alien_aws_clients::ErrorData::RemoteAccessDenied {
                        resource_type: "IAM role".to_string(),
                        resource_name: role.to_string(),
                        message: "permission denied".to_string(),
                    },
                ))
            });
        let provider = data_provider(
            s3_with_expiry(1),
            dynamodb_with_ttl(Arc::new(Mutex::new("DISABLED")), 0),
            Some(iam),
        );
        let result = run(&mut state, provider, &transport)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.loop_result.outcome, LoopOutcome::Failure);
        assert_eq!(state.status, DeploymentStatus::RetentionRequired);
        assert!(state
            .error
            .as_ref()
            .unwrap()
            .to_string()
            .contains(BUILD_ROLE));
        let checkpoints = transport.checkpoints.lock().unwrap();
        let last = checkpoints.last().unwrap();
        assert_eq!(last.status, DeploymentStatus::RetentionRequired);
        assert!(last.error.is_some());
        assert!(checkpoints
            .iter()
            .all(|checkpoint| checkpoint.status != DeploymentStatus::TeardownFailed));
    }

    /// TTL takes time to turn off. Nothing is removed until it is off, and a reloaded record
    /// resumes without disabling it twice.
    #[tokio::test]
    async fn retained_teardown_waits_for_ttl_and_resumes_after_reload() {
        let transport = RecordingTransport::default();
        let mut state = legacy_retained_handoff();
        let ttl = Arc::new(Mutex::new("ENABLED"));
        // No IAM client: removing access before expiry is off fails this run.
        let provider = data_provider(s3_with_expiry(0), dynamodb_with_ttl(ttl.clone(), 1), None);

        let result = run_with(&mut state, provider, &transport, DelayStrategy::Yield)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.loop_result.stop_reason, LoopStopReason::Delayed);
        assert_eq!(state.status, DeploymentStatus::RetentionRequired);
        assert_eq!(
            state
                .runtime_metadata
                .as_ref()
                .unwrap()
                .setup_scaffolding
                .len(),
            1
        );

        let mut reloaded: DeploymentState =
            serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
        *ttl.lock().unwrap() = "DISABLED";
        let provider = data_provider(
            s3_with_expiry(1),
            dynamodb_with_ttl(ttl, 0),
            Some(build_role_deleted_once()),
        );
        run(&mut reloaded, provider, &transport)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded.status, DeploymentStatus::Retained);
    }

    #[tokio::test]
    async fn a_record_without_stack_state_fails_before_anything_is_checkpointed() {
        let transport = RecordingTransport::default();
        let mut state = DeploymentState {
            status: DeploymentStatus::TeardownFailed,
            stack_state: None,
            error: Some(AlienError::new(alien_error::GenericError {
                message: "the earlier failure".to_string(),
            })),
            ..teardown_required(InitialSetupAuthority::DirectSetup)
        };

        assert!(
            run(&mut state, MockPlatformServiceProvider::new(), &transport)
                .await
                .is_err()
        );
        assert!(transport.checkpoints.lock().unwrap().is_empty());
        assert_eq!(state.status, DeploymentStatus::TeardownFailed);
        assert!(state.error.is_some(), "the earlier failure stays recorded");
    }

    /// A teardown that cannot load the release's extensions keeps the failure it is retrying.
    #[tokio::test]
    async fn a_teardown_without_the_release_extensions_keeps_the_recorded_failure() {
        let transport = RecordingTransport::default();
        let stack: alien_core::Stack = serde_json::from_value(serde_json::json!({
            "id": "app",
            "resources": {},
            "extensions": [{
                "name": "acme",
                "version": "1.0.0",
                "digest": "sha256:0",
                "resourceTypes": {}
            }]
        }))
        .unwrap();
        let mut state = DeploymentState {
            status: DeploymentStatus::TeardownFailed,
            current_release: Some(alien_core::ReleaseInfo {
                release_id: Some("rel_1".to_string()),
                version: None,
                description: None,
                stack,
                signed: None,
                signer_lists: Vec::new(),
            }),
            error: Some(AlienError::new(alien_error::GenericError {
                message: "the earlier failure".to_string(),
            })),
            ..teardown_required(InitialSetupAuthority::DirectSetup)
        };
        let mut config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(alien_core::ExternalBindings::default())
            .allow_frozen_changes(false)
            .build();

        let refused = run_setup_teardown_after_handoff(
            &mut state,
            &mut config,
            &ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
            "dep_test",
            &RunnerPolicy {
                operation: LoopOperation::Delete,
                ..Default::default()
            },
            &transport,
            None,
        )
        .await
        .expect_err("no provider loaded the release's extensions");

        assert!(refused.message.contains("acme"), "{refused}");
        assert!(transport.checkpoints.lock().unwrap().is_empty());
        assert_eq!(state.status, DeploymentStatus::TeardownFailed);
        assert_eq!(
            state.error.as_ref().map(|error| error.message.as_str()),
            Some("the earlier failure")
        );
    }

    #[tokio::test]
    async fn direct_teardown_deletes_the_recorded_build_role() {
        let mut iam = MockIamApi::new();
        iam.expect_delete_role_policy()
            .withf(|role, policy| role == BUILD_ROLE && policy == "sandbox-image-build")
            .times(1)
            .returning(|_, _| Ok(()));
        iam.expect_delete_role()
            .withf(|role| role == BUILD_ROLE)
            .times(1)
            .returning(|_| Ok(()));
        let iam = Arc::new(iam);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(iam.clone()));
        let transport = RecordingTransport::default();
        let mut state = teardown_required(InitialSetupAuthority::DirectSetup);

        run(&mut state, provider, &transport).await.unwrap();

        assert_eq!(state.status, DeploymentStatus::Deleted);
        assert!(state.runtime_metadata.unwrap().setup_scaffolding.is_empty());
        let first = &transport.checkpoints.lock().unwrap()[0];
        assert!(
            first
                .runtime_metadata
                .as_ref()
                .unwrap()
                .setup_scaffolding
                .is_empty(),
            "the deleted role leaves the persisted record before anything else is torn down"
        );
    }

    /// The record lost the role's name to a checkpoint that never landed; its setup tags still
    /// mark it as this deployment's.
    #[tokio::test]
    async fn direct_teardown_deletes_a_tagged_build_role_the_record_never_held() {
        teardown_after_a_lost_record(ResourceLifecycle::Live, MockPlatformServiceProvider::new())
            .await;
    }

    /// A Frozen sandbox's image goes with the record: recovery finds it by the name the controller
    /// gives it, and teardown deletes it once.
    #[tokio::test]
    async fn direct_teardown_deletes_the_image_of_a_frozen_sandbox_the_record_never_held() {
        let mut microvms = alien_aws_clients::lambda_microvms::MockLambdaMicrovmsApi::new();
        microvms
            .expect_get_microvm_image()
            .withf(|image| image == SANDBOX_IMAGE)
            .returning(|image| {
                Ok(alien_aws_clients::lambda_microvms::MicrovmImage {
                    description: None,
                    image_identifier: Some(image.to_string()),
                    image_arn: Some(image.to_string()),
                    image_version: Some("1.0".to_string()),
                    state: Some("CREATED".to_string()),
                })
            });
        microvms
            .expect_delete_microvm_image()
            .withf(|image| image == SANDBOX_IMAGE)
            .times(1)
            .returning(|_| Ok(()));
        teardown_after_a_lost_record(ResourceLifecycle::Frozen, microvms_provider(microvms)).await;
    }

    /// Recovery runs on every teardown pass, so an image already deleted must not come back into
    /// the record and be deleted again. The mock panics on any delete.
    #[tokio::test]
    async fn a_frozen_image_already_gone_is_not_recovered() {
        let mut microvms = alien_aws_clients::lambda_microvms::MockLambdaMicrovmsApi::new();
        microvms
            .expect_get_microvm_image()
            .withf(|image| image == SANDBOX_IMAGE)
            .returning(|image| {
                Err(AlienError::new(
                    alien_aws_clients::ErrorData::RemoteResourceNotFound {
                        resource_type: "MicroVM image".to_string(),
                        resource_name: image.to_string(),
                    },
                ))
            });
        teardown_after_a_lost_record(ResourceLifecycle::Frozen, microvms_provider(microvms)).await;
    }

    /// Live AWS refused the first image delete of a setup teardown with "Cannot delete MicroVM
    /// image in its current state" and accepted the same call on the next run. Teardown waits
    /// that out within its step budget instead of failing, and keeps the image recorded until
    /// the delete succeeds.
    #[tokio::test(start_paused = true)]
    async fn an_image_still_settling_is_deleted_on_a_later_teardown_step() {
        let attempts = Arc::new(Mutex::new(0_usize));
        let mut microvms = alien_aws_clients::lambda_microvms::MockLambdaMicrovmsApi::new();
        let seen = attempts.clone();
        microvms
            .expect_delete_microvm_image()
            .withf(|image| image == SANDBOX_IMAGE)
            .times(2)
            .returning(move |image| {
                let mut seen = seen.lock().unwrap();
                *seen += 1;
                if *seen == 1 {
                    Err(AlienError::new(
                        alien_aws_clients::ErrorData::RemoteResourceConflict {
                            resource_type: "Microvm".to_string(),
                            resource_name: image.to_string(),
                            message: "Cannot delete MicroVM image in its current state".to_string(),
                        },
                    ))
                } else {
                    Ok(())
                }
            });
        let mut provider = microvms_provider(microvms);
        let mut iam = MockIamApi::new();
        iam.expect_delete_role_policy()
            .withf(|role, policy| role == BUILD_ROLE && policy == "sandbox-image-build")
            .times(1)
            .returning(|_, _| Ok(()));
        iam.expect_delete_role()
            .withf(|role| role == BUILD_ROLE)
            .times(1)
            .returning(|_| Ok(()));
        let iam = Arc::new(iam);
        provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(iam.clone()));
        let mut state = teardown_required(InitialSetupAuthority::DirectSetup);
        state.runtime_metadata.as_mut().unwrap().setup_scaffolding = BTreeMap::from([(
            "agents".to_string(),
            SetupScaffolding::AwsSandbox {
                build_role_name: BUILD_ROLE.to_string(),
                egress: None,
                image_arn: Some(SANDBOX_IMAGE.to_string()),
            },
        )]);
        let transport = RecordingTransport::default();

        run(&mut state, provider, &transport)
            .await
            .expect("a settling image does not fail teardown");

        assert_eq!(state.status, DeploymentStatus::Deleted);
        assert_eq!(*attempts.lock().unwrap(), 2);
        assert!(state.runtime_metadata.unwrap().setup_scaffolding.is_empty());
        let checkpoints = transport.checkpoints.lock().unwrap();
        assert!(
            matches!(
                &checkpoints[0].runtime_metadata.as_ref().unwrap().setup_scaffolding["agents"],
                SetupScaffolding::AwsSandbox { image_arn: Some(image), .. } if image == SANDBOX_IMAGE
            ),
            "the refused image stays recorded until its delete succeeds"
        );
    }

    fn microvms_provider(
        microvms: alien_aws_clients::lambda_microvms::MockLambdaMicrovmsApi,
    ) -> MockPlatformServiceProvider {
        let microvms = Arc::new(microvms);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_microvms_client()
            .returning(move |_| Ok(microvms.clone()));
        provider
    }

    async fn teardown_after_a_lost_record(
        lifecycle: ResourceLifecycle,
        mut provider: MockPlatformServiceProvider,
    ) {
        let mut iam = MockIamApi::new();
        iam.expect_get_role()
            .withf(|role| role == BUILD_ROLE)
            .returning(|role| {
                Ok(alien_aws_clients::iam::GetRoleResponse {
                    get_role_result: alien_aws_clients::iam::GetRoleResult {
                        role: alien_aws_clients::iam::Role {
                            path: "/".to_string(),
                            role_name: role.to_string(),
                            role_id: "AROAEXAMPLE".to_string(),
                            arn: format!("arn:aws:iam::123456789012:role/{role}"),
                            create_date: "2026-09-23T00:00:00Z".to_string(),
                            assume_role_policy_document: None,
                            description: None,
                            max_session_duration: None,
                            permissions_boundary: None,
                            tags: Some(alien_aws_clients::iam::Tags {
                                member: alien_core::setup_resource_tags(
                                    "test", "agents", "sandbox",
                                )
                                .into_iter()
                                .map(|(key, value)| alien_aws_clients::iam::Tag { key, value })
                                .collect(),
                            }),
                            role_last_used: None,
                        },
                    },
                })
            });
        iam.expect_get_role()
            .withf(|role| role == "test-agents-egress")
            .returning(|role| {
                Err(AlienError::new(
                    alien_aws_clients::ErrorData::RemoteResourceNotFound {
                        resource_type: "IAM Resource".to_string(),
                        resource_name: role.to_string(),
                    },
                ))
            });
        iam.expect_delete_role_policy()
            .withf(|role, _| role == BUILD_ROLE)
            .times(1)
            .returning(|_, _| Ok(()));
        iam.expect_delete_role()
            .withf(|role| role == BUILD_ROLE)
            .times(1)
            .returning(|_| Ok(()));
        let iam = Arc::new(iam);
        provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(iam.clone()));
        let mut state = teardown_required(InitialSetupAuthority::DirectSetup);
        let metadata = state.runtime_metadata.as_mut().unwrap();
        metadata.setup_scaffolding.clear();
        metadata.prepared_stack = Some(
            alien_core::Stack::new("acme".to_string())
                .add(
                    alien_core::Sandbox::new("agents".to_string())
                        .code(alien_core::SandboxCode::Image {
                            image: "s3://acme-artifacts/sandbox-bundle/f00dcafe/bundle.zip"
                                .to_string(),
                            bundled_from: None,
                        })
                        .egress(alien_core::SandboxEgress::Internet)
                        .lifecycle(alien_core::SandboxLifecyclePolicy {
                            max_lifetime_seconds: None,
                            idle_pause_seconds: None,
                            ..Default::default()
                        })
                        .build(),
                    lifecycle,
                )
                .build(),
        );

        run(&mut state, provider, &RecordingTransport::default())
            .await
            .unwrap();

        assert_eq!(state.status, DeploymentStatus::Deleted);
        assert!(state.runtime_metadata.unwrap().setup_scaffolding.is_empty());
    }

    /// A provider with no expectations panics on any cloud call.
    #[tokio::test]
    async fn imported_teardown_leaves_scaffolding_to_the_template() {
        let transport = RecordingTransport::default();
        let mut state = teardown_required(InitialSetupAuthority::ImportedHandoff);

        run(&mut state, MockPlatformServiceProvider::new(), &transport)
            .await
            .unwrap();

        assert_eq!(state.status, DeploymentStatus::Deleted);
    }

    /// The network's teardown would fail while the deny group still holds interfaces in its
    /// subnets, so a group AWS has not released yet stops setup teardown until a later call.
    #[tokio::test]
    async fn frozen_teardown_waits_for_a_deny_group_aws_has_not_released() {
        let mut cloudcontrol = alien_aws_clients::cloudcontrol::MockCloudControlApi::new();
        cloudcontrol.expect_list_resources().returning(|_, _| {
            Ok(alien_aws_clients::cloudcontrol::ListResourcesResponse {
                resource_descriptions: vec![],
                next_token: None,
            })
        });
        let mut ec2 = alien_aws_clients::ec2::MockEc2Api::new();
        no_other_tagged_group(&mut ec2);
        ec2.expect_delete_security_group()
            .withf(|group| group == "sg-held")
            .times(1)
            .returning(|group| {
                Err(AlienError::new(
                    alien_aws_clients::ErrorData::RemoteResourceConflict {
                        message: "DependencyViolation".to_string(),
                        resource_type: "SecurityGroup".to_string(),
                        resource_name: group.to_string(),
                    },
                ))
            });
        let (cloudcontrol, ec2) = (Arc::new(cloudcontrol), Arc::new(ec2));
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_cloudcontrol_client()
            .returning(move |_| Ok(cloudcontrol.clone()));
        provider
            .expect_get_aws_ec2_client()
            .returning(move |_| Ok(ec2.clone()));
        let mut state = teardown_required(InitialSetupAuthority::DirectSetup);
        state
            .stack_state
            .as_mut()
            .unwrap()
            .resources
            .insert("default-network".to_string(), running_frozen_network());
        let record = SetupScaffolding::AwsSandbox {
            build_role_name: BUILD_ROLE.to_string(),
            egress: Some(alien_core::AwsSandboxEgressScaffolding {
                operator_role_name: "test-agents-egress".to_string(),
                security_group_id: Some("sg-held".to_string()),
                connector_arn: None,
                connector_request: None,
            }),
            image_arn: None,
        };
        state
            .runtime_metadata
            .as_mut()
            .unwrap()
            .setup_scaffolding
            .insert("agents".to_string(), record.clone());
        let transport = RecordingTransport::default();

        let result = run_with(&mut state, provider, &transport, DelayStrategy::Yield)
            .await
            .unwrap()
            .expect("the runner reports why it stopped");

        assert_eq!(result.loop_result.stop_reason, LoopStopReason::Delayed);
        assert_eq!(state.status, DeploymentStatus::TeardownRequired);
        assert_eq!(
            state.runtime_metadata.as_ref().unwrap().setup_scaffolding["agents"],
            record,
            "the group stays recorded for the next call"
        );
        let checkpoints = transport.checkpoints.lock().unwrap();
        assert!(
            checkpoints
                .iter()
                .all(|checkpoint| checkpoint.status == DeploymentStatus::TeardownRequired),
            "nothing past the scaffolding may start"
        );
        for checkpoint in checkpoints.iter().chain([&state]) {
            let network = &checkpoint.stack_state.as_ref().unwrap().resources["default-network"];
            assert_eq!(
                network.status,
                alien_core::ResourceStatus::Running,
                "the network is not prepared for teardown while the group is held"
            );
        }
    }

    /// Both setup-teardown callers wait inline, so this budget is what ends a group AWS never
    /// releases, with the record kept for a later destroy.
    #[tokio::test(start_paused = true)]
    async fn a_group_that_is_never_released_fails_teardown_within_the_step_budget() {
        let mut cloudcontrol = alien_aws_clients::cloudcontrol::MockCloudControlApi::new();
        cloudcontrol.expect_list_resources().returning(|_, _| {
            Ok(alien_aws_clients::cloudcontrol::ListResourcesResponse {
                resource_descriptions: vec![],
                next_token: None,
            })
        });
        let mut ec2 = alien_aws_clients::ec2::MockEc2Api::new();
        no_other_tagged_group(&mut ec2);
        ec2.expect_delete_security_group()
            .times(3)
            .returning(|group| {
                Err(AlienError::new(
                    alien_aws_clients::ErrorData::RemoteResourceConflict {
                        message: "DependencyViolation".to_string(),
                        resource_type: "SecurityGroup".to_string(),
                        resource_name: group.to_string(),
                    },
                ))
            });
        let (cloudcontrol, ec2) = (Arc::new(cloudcontrol), Arc::new(ec2));
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_cloudcontrol_client()
            .returning(move |_| Ok(cloudcontrol.clone()));
        provider
            .expect_get_aws_ec2_client()
            .returning(move |_| Ok(ec2.clone()));
        let mut state = teardown_required(InitialSetupAuthority::DirectSetup);
        let record = SetupScaffolding::AwsSandbox {
            build_role_name: BUILD_ROLE.to_string(),
            egress: Some(alien_core::AwsSandboxEgressScaffolding {
                operator_role_name: "test-agents-egress".to_string(),
                security_group_id: Some("sg-held".to_string()),
                connector_arn: None,
                connector_request: None,
            }),
            image_arn: None,
        };
        state.runtime_metadata.as_mut().unwrap().setup_scaffolding =
            BTreeMap::from([("agents".to_string(), record.clone())]);
        let mut config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(alien_core::ExternalBindings::default())
            .allow_frozen_changes(false)
            .build();

        let result = run_setup_teardown_after_handoff(
            &mut state,
            &mut config,
            &ClientConfig::Aws(Box::new(AwsClientConfig::mock())),
            "dep_test",
            &RunnerPolicy {
                max_steps: 3,
                operation: LoopOperation::Delete,
                delay_strategy: DelayStrategy::Inline,
            },
            &RecordingTransport::default(),
            Some(Arc::new(provider)),
        )
        .await
        .expect("running out of steps is a failed run, not an error")
        .expect("teardown ran");

        assert_eq!(
            result.loop_result.stop_reason,
            LoopStopReason::BudgetExceeded
        );
        assert_eq!(result.loop_result.outcome, LoopOutcome::Failure);
        let error = state.error.clone().expect("the failure is recorded");
        assert!(
            error.message.contains("within 3 steps")
                && error.message.contains("security group 'sg-held'"),
            "the failure names what AWS has not released: {}",
            error.message
        );
        assert_eq!(state.status, DeploymentStatus::TeardownFailed);
        assert_eq!(
            state.runtime_metadata.unwrap().setup_scaffolding["agents"],
            record
        );
    }

    fn running_frozen_network() -> alien_core::StackResourceState {
        alien_core::StackResourceState::builder()
            .resource_type(alien_core::Network::RESOURCE_TYPE.to_string())
            .status(alien_core::ResourceStatus::Running)
            .config(alien_core::Resource::new(
                alien_core::Network::new("default-network".to_string())
                    .settings(alien_core::NetworkSettings::Create {
                        cidr: None,
                        availability_zones: 2,
                    })
                    .build(),
            ))
            .lifecycle(ResourceLifecycle::Frozen)
            .build()
    }

    const SANDBOX_IMAGE: &str = "arn:aws:lambda:us-east-1:123456789012:microvm-image:test-agents";
    const CONNECTOR: &str = "arn:aws:lambda:us-east-1:123456789012:network-connector:nc-1";

    fn serving_live_sandbox() -> alien_core::StackResourceState {
        let sandbox = alien_core::Sandbox::new("agents".to_string())
            .code(alien_core::SandboxCode::Image {
                image: "s3://acme-artifacts/sandbox-bundle/f00dcafe/bundle.zip".to_string(),
                bundled_from: None,
            })
            .egress(alien_core::SandboxEgress::None)
            .lifecycle(alien_core::SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        alien_core::StackResourceState::builder()
            .resource_type(alien_core::Sandbox::RESOURCE_TYPE.to_string())
            .status(alien_core::ResourceStatus::Running)
            .config(alien_core::Resource::new(sandbox))
            .internal_state(serde_json::json!({
                "_controllerStateVersion": 1,
                "type": "AwsSandboxController",
                "state": "ready",
                "allowEgress": false,
                "egressConnectorArns": [CONNECTOR],
                "previewPorts": [],
                "imageArn": SANDBOX_IMAGE,
                "imageIdentifier": SANDBOX_IMAGE,
                "activeVersion": "1.0",
                "region": "us-east-1",
                "buildRoleArn": format!("arn:aws:iam::123456789012:role/{BUILD_ROLE}"),
                "internalStayCount": null
            }))
            .lifecycle(ResourceLifecycle::Live)
            .controller_platform(Platform::Aws)
            .build()
    }

    /// Every deleting call, from runtime cleanup and setup teardown alike, in the order made.
    fn logging_provider(log: &Arc<Mutex<Vec<String>>>) -> MockPlatformServiceProvider {
        let mut microvms = alien_aws_clients::lambda_microvms::MockLambdaMicrovmsApi::new();
        let l = log.clone();
        microvms
            .expect_delete_microvm_image()
            .returning(move |image| {
                l.lock()
                    .unwrap()
                    .push(format!("lambda:DeleteMicrovmImage {image}"));
                Ok(())
            });
        let mut cloudcontrol = alien_aws_clients::cloudcontrol::MockCloudControlApi::new();
        let connector_deleted = Arc::new(Mutex::new(false));
        let deleted = connector_deleted.clone();
        cloudcontrol
            .expect_get_resource()
            .returning(move |_, identifier| {
                if *deleted.lock().unwrap() {
                    return Err(alien_error::AlienError::new(
                        alien_aws_clients::ErrorData::RemoteResourceNotFound {
                            resource_type: "network connector".to_string(),
                            resource_name: identifier.to_string(),
                        },
                    ));
                }
                Ok(alien_aws_clients::cloudcontrol::ResourceDescription {
                    identifier: identifier.to_string(),
                    properties: Some(
                        serde_json::json!({ "Arn": identifier, "Name": "test-agents" }).to_string(),
                    ),
                })
            });
        cloudcontrol.expect_list_resources().returning(|_, _| {
            Ok(alien_aws_clients::cloudcontrol::ListResourcesResponse {
                resource_descriptions: vec![],
                next_token: None,
            })
        });
        cloudcontrol
            .expect_get_resource_request_status()
            .returning(|token| {
                Ok(alien_aws_clients::cloudcontrol::ProgressEvent {
                    type_name: None,
                    identifier: None,
                    request_token: token.to_string(),
                    operation: None,
                    operation_status: alien_aws_clients::cloudcontrol::OperationStatus::Success,
                    status_message: None,
                    error_code: None,
                })
            });
        let l = log.clone();
        let deleted = connector_deleted.clone();
        cloudcontrol
            .expect_delete_resource()
            .returning(move |_, identifier| {
                *deleted.lock().unwrap() = true;
                l.lock()
                    .unwrap()
                    .push(format!("cloudcontrol:DeleteResource {identifier}"));
                Ok(alien_aws_clients::cloudcontrol::ProgressEvent {
                    type_name: None,
                    identifier: Some(identifier.to_string()),
                    request_token: "delete".to_string(),
                    operation: None,
                    operation_status: alien_aws_clients::cloudcontrol::OperationStatus::Success,
                    status_message: None,
                    error_code: None,
                })
            });
        let mut ec2 = alien_aws_clients::ec2::MockEc2Api::new();
        no_other_tagged_group(&mut ec2);
        let l = log.clone();
        ec2.expect_delete_security_group().returning(move |group| {
            l.lock()
                .unwrap()
                .push(format!("ec2:DeleteSecurityGroup {group}"));
            Ok(())
        });
        let mut iam = MockIamApi::new();
        let l = log.clone();
        iam.expect_delete_role_policy().returning(move |role, _| {
            l.lock()
                .unwrap()
                .push(format!("iam:DeleteRolePolicy {role}"));
            Ok(())
        });
        let l = log.clone();
        iam.expect_delete_role().returning(move |role| {
            l.lock().unwrap().push(format!("iam:DeleteRole {role}"));
            Ok(())
        });
        let (microvms, cloudcontrol, ec2, iam) = (
            Arc::new(microvms),
            Arc::new(cloudcontrol),
            Arc::new(ec2),
            Arc::new(iam),
        );
        let mut provider = MockPlatformServiceProvider::new();
        provider.expect_runtime_setup_authority().return_const(None);
        provider
            .expect_get_aws_microvms_client()
            .returning(move |_| Ok(microvms.clone()));
        provider
            .expect_get_aws_cloudcontrol_client()
            .returning(move |_| Ok(cloudcontrol.clone()));
        provider
            .expect_get_aws_ec2_client()
            .returning(move |_| Ok(ec2.clone()));
        provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(iam.clone()));
        provider
    }

    /// A Frozen sandbox's runtime cleanup leaves its image alone: the lifecycle check refuses it,
    /// whatever IAM a Live sibling grants. Setup deletes the image it built, before the role it was
    /// built with.
    #[tokio::test]
    async fn setup_teardown_deletes_the_image_a_frozen_sandbox_was_built_with() {
        let mut serving = serving_live_sandbox();
        serving.lifecycle = Some(ResourceLifecycle::Frozen);
        let mut state = teardown_required(InitialSetupAuthority::DirectSetup);
        state.status = DeploymentStatus::DeletePending;
        state
            .stack_state
            .as_mut()
            .unwrap()
            .resources
            .insert("agents".to_string(), serving);
        state.runtime_metadata.as_mut().unwrap().setup_scaffolding = BTreeMap::from([(
            "agents".to_string(),
            SetupScaffolding::AwsSandbox {
                build_role_name: BUILD_ROLE.to_string(),
                egress: None,
                image_arn: Some(SANDBOX_IMAGE.to_string()),
            },
        )]);
        let mut config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(alien_core::ExternalBindings::default())
            .allow_frozen_changes(false)
            .build();
        let client_config = ClientConfig::Aws(Box::new(AwsClientConfig::mock()));

        let runtime_calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut refused = alien_aws_clients::lambda_microvms::MockLambdaMicrovmsApi::new();
        let calls = runtime_calls.clone();
        refused
            .expect_delete_microvm_image()
            .returning(move |image| {
                calls.lock().unwrap().push(image.to_string());
                Err(AlienError::new(
                    alien_aws_clients::ErrorData::RemoteAccessDenied {
                        resource_type: "MicroVM image".to_string(),
                        resource_name: image.to_string(),
                        message: "permission denied".to_string(),
                    },
                ))
            });
        let refused = Arc::new(refused);
        let mut management = MockPlatformServiceProvider::new();
        management
            .expect_runtime_setup_authority()
            .return_const(None);
        management
            .expect_get_aws_microvms_client()
            .returning(move |_| Ok(refused.clone()));
        let management: Arc<dyn alien_infra::PlatformServiceProvider> = Arc::new(management);

        state = crate::deleting::handle_delete_pending(
            state,
            config.clone(),
            client_config.clone(),
            management.clone(),
        )
        .await
        .unwrap()
        .state;
        for _ in 0..10 {
            if state.status != DeploymentStatus::Deleting {
                break;
            }
            state = crate::deleting::handle_deleting(
                state,
                config.clone(),
                client_config.clone(),
                management.clone(),
            )
            .await
            .unwrap()
            .state;
        }
        assert_eq!(state.status, DeploymentStatus::TeardownRequired);
        assert!(
            runtime_calls.lock().unwrap().is_empty(),
            "runtime cleanup leaves the image to setup: {:?}",
            runtime_calls.lock().unwrap()
        );

        let log = Arc::new(Mutex::new(Vec::new()));
        run_setup_teardown_after_handoff(
            &mut state,
            &mut config,
            &client_config,
            "dep_test",
            &RunnerPolicy {
                operation: LoopOperation::Delete,
                delay_strategy: DelayStrategy::Inline,
                ..Default::default()
            },
            &RecordingTransport::default(),
            Some(Arc::new(logging_provider(&log))),
        )
        .await
        .unwrap();

        assert_eq!(state.status, DeploymentStatus::Deleted);
        assert!(state.runtime_metadata.unwrap().setup_scaffolding.is_empty());
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                format!("lambda:DeleteMicrovmImage {SANDBOX_IMAGE}"),
                format!("iam:DeleteRolePolicy {BUILD_ROLE}"),
                format!("iam:DeleteRole {BUILD_ROLE}"),
            ]
        );
    }

    /// A deny sandbox's sessions place interfaces in the connector's group and its image builds
    /// assume the build role, so the sandbox goes first and the scaffolding only after it.
    #[tokio::test]
    async fn the_sandbox_is_deleted_before_setup_deletes_its_scaffolding() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let provider: Arc<dyn alien_infra::PlatformServiceProvider> =
            Arc::new(logging_provider(&log));
        let mut state = teardown_required(InitialSetupAuthority::DirectSetup);
        state.status = DeploymentStatus::DeletePending;
        state
            .stack_state
            .as_mut()
            .unwrap()
            .resources
            .insert("agents".to_string(), serving_live_sandbox());
        state.runtime_metadata.as_mut().unwrap().setup_scaffolding = BTreeMap::from([(
            "agents".to_string(),
            SetupScaffolding::AwsSandbox {
                build_role_name: BUILD_ROLE.to_string(),
                egress: Some(alien_core::AwsSandboxEgressScaffolding {
                    operator_role_name: "test-agents-egress".to_string(),
                    security_group_id: Some("sg-deny".to_string()),
                    connector_arn: Some(CONNECTOR.to_string()),
                    connector_request: None,
                }),
                image_arn: None,
            },
        )]);
        let mut config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(alien_core::ExternalBindings::default())
            .allow_frozen_changes(false)
            .build();
        let client_config = ClientConfig::Aws(Box::new(AwsClientConfig::mock()));

        state = crate::deleting::handle_delete_pending(
            state,
            config.clone(),
            client_config.clone(),
            provider.clone(),
        )
        .await
        .unwrap()
        .state;
        for _ in 0..10 {
            if state.status != DeploymentStatus::Deleting {
                break;
            }
            state = crate::deleting::handle_deleting(
                state,
                config.clone(),
                client_config.clone(),
                provider.clone(),
            )
            .await
            .unwrap()
            .state;
        }
        assert_eq!(state.status, DeploymentStatus::TeardownRequired);
        assert_eq!(
            state.stack_state.as_ref().unwrap().resources["agents"].status,
            alien_core::ResourceStatus::Deleted
        );

        let transport = RecordingTransport::default();
        run_setup_teardown_after_handoff(
            &mut state,
            &mut config,
            &client_config,
            "dep_test",
            &RunnerPolicy {
                operation: LoopOperation::Delete,
                delay_strategy: DelayStrategy::Inline,
                ..Default::default()
            },
            &transport,
            Some(provider),
        )
        .await
        .unwrap();

        assert_eq!(state.status, DeploymentStatus::Deleted);
        assert!(state.runtime_metadata.unwrap().setup_scaffolding.is_empty());
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                format!("lambda:DeleteMicrovmImage {SANDBOX_IMAGE}"),
                format!("cloudcontrol:DeleteResource {CONNECTOR}"),
                "ec2:DeleteSecurityGroup sg-deny".to_string(),
                "iam:DeleteRolePolicy test-agents-egress".to_string(),
                "iam:DeleteRole test-agents-egress".to_string(),
                format!("iam:DeleteRolePolicy {BUILD_ROLE}"),
                format!("iam:DeleteRole {BUILD_ROLE}"),
            ]
        );
    }

    /// Runtime repositories remain until the separate ownership/erase feature is enabled.
    #[tokio::test]
    async fn explicit_erase_leaves_runtime_registry_repositories() {
        // The registry never created its roles; its delete finds none to remove.
        let mut iam = build_role_deleted_once();
        iam.expect_get_role().returning(|role| {
            Err(AlienError::new(
                alien_aws_clients::ErrorData::RemoteResourceNotFound {
                    resource_type: "Role".to_string(),
                    resource_name: role.to_string(),
                },
            ))
        });
        let iam = Arc::new(iam);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(iam.clone()));

        let mut state = teardown_required(InitialSetupAuthority::DirectSetup);
        state.runtime_metadata.as_mut().unwrap().deletion_policy =
            alien_core::DeletionPolicy::Erase;
        let mut registry = alien_core::StackResourceState::new_pending(
            "artifact-registry".to_string(),
            alien_core::Resource::new(
                alien_core::ArtifactRegistry::new("images".to_string()).build(),
            ),
            None,
            Vec::new(),
        );
        registry.lifecycle = Some(ResourceLifecycle::Frozen);
        registry.status = ResourceStatus::Running;
        registry.internal_state = Some(serde_json::json!({
            "type": "AwsArtifactRegistryController",
            "_controllerStateVersion": 1,
            "state": "ready",
            "accountId": "123456789012",
            "region": "us-east-1",
            "repositoryPrefix": "test-images",
        }));
        state
            .stack_state
            .as_mut()
            .unwrap()
            .resources
            .insert("images".into(), registry);
        let transport = RecordingTransport::default();

        let result = run(&mut state, provider, &transport)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            result.loop_result.outcome,
            LoopOutcome::Success,
            "{state:?}"
        );
    }

    /// The chart's in-cluster database, as only the site's executor receives it.
    fn site_bindings() -> alien_core::ExternalBindings {
        serde_json::from_value(serde_json::json!({
            "database": {
                "type": "postgres",
                "service": "external",
                "host": "release-pg-database.site.svc",
                "port": 5432,
                "database": "database",
                "username": "postgres",
                "password": {"secretKeyRef": {"name": "release-pg-database", "key": "password"}},
                "sslMode": "disable"
            }
        }))
        .unwrap()
    }

    fn deployment_config(bindings: alien_core::ExternalBindings) -> DeploymentConfig {
        DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(bindings)
            .allow_frozen_changes(false)
            .build()
    }

    /// An erase handed to setup teardown after the site's executor adopted `database` from a
    /// binding that never left the site. The record goes through JSON, as it does through the
    /// manager.
    async fn erase_handoff_with_site_bound_database() -> DeploymentState {
        let stack = alien_core::Stack::new("site".to_string())
            .add(
                alien_core::Postgres::new("database".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let site = StackExecutor::builder(&stack, ClientConfig::Test)
            .deployment_config(&deployment_config(site_bindings()))
            .build()
            .unwrap();
        let installed = site
            .run_until_synced(StackState::new(Platform::Test))
            .await
            .into_result()
            .unwrap();
        let stack_state: StackState =
            serde_json::from_value(serde_json::to_value(&installed).unwrap()).unwrap();
        DeploymentState {
            status: DeploymentStatus::TeardownRequired,
            platform: Platform::Test,
            current_release: None,
            target_release: None,
            stack_state: Some(stack_state),
            error: None,
            environment_info: None,
            retry_requested: false,
            protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
            runtime_metadata: Some(RuntimeMetadata {
                deletion_policy: alien_core::DeletionPolicy::Erase,
                ..Default::default()
            }),
        }
    }

    /// Setup teardown as the deploy CLI runs it: its config holds only what the manager
    /// stores, which never includes the site's bindings.
    async fn erase_without_site_bindings(
        state: &mut DeploymentState,
    ) -> Result<Option<RunnerResult>> {
        run_setup_teardown_after_handoff(
            state,
            &mut deployment_config(alien_core::ExternalBindings::default()),
            &ClientConfig::Test,
            "dep_test",
            &RunnerPolicy {
                operation: LoopOperation::Delete,
                delay_strategy: DelayStrategy::Inline,
                ..Default::default()
            },
            &RecordingTransport::default(),
            None,
        )
        .await
    }

    /// Setup teardown runs controller deletes under the persisted policy: an erase reaches
    /// the store's controller as `Erase`, and a retained delete leaves the store alone.
    #[tokio::test]
    async fn setup_teardown_runs_controller_deletes_under_the_persisted_policy() {
        for policy in [
            alien_core::DeletionPolicy::Erase,
            alien_core::DeletionPolicy::Retain,
        ] {
            let store_id = format!("teardown-policy-store-{policy:?}").to_lowercase();
            let stack = alien_core::Stack::new("site".to_string())
                .add(
                    alien_core::Storage::new(store_id.clone()).build(),
                    ResourceLifecycle::Frozen,
                )
                .build();
            let config = deployment_config(alien_core::ExternalBindings::default());
            let installed = StackExecutor::builder(&stack, ClientConfig::Test)
                .deployment_config(&config)
                .build()
                .unwrap()
                .run_until_synced(StackState::new(Platform::Test))
                .await
                .into_result()
                .unwrap();
            let mut state = DeploymentState {
                status: DeploymentStatus::TeardownRequired,
                platform: Platform::Test,
                current_release: None,
                target_release: None,
                stack_state: Some(installed),
                error: None,
                environment_info: None,
                retry_requested: false,
                protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
                runtime_metadata: Some(RuntimeMetadata {
                    deletion_policy: policy,
                    ..Default::default()
                }),
            };

            erase_without_site_bindings(&mut state)
                .await
                .expect("teardown")
                .expect("teardown ran");

            let expected = match policy {
                alien_core::DeletionPolicy::Erase => vec![policy],
                alien_core::DeletionPolicy::Retain => vec![],
            };
            assert_eq!(
                alien_infra::test_storage_delete_policies(&store_id),
                expected
            );
        }
    }

    /// The site's executor records the adoption, so a teardown that never saw the binding
    /// releases the database instead of failing on its missing controller.
    #[tokio::test]
    async fn erase_releases_a_database_bound_at_the_site() {
        let mut state = erase_handoff_with_site_bound_database().await;
        let adopted = &state.stack_state.as_ref().unwrap().resources["database"];
        assert_eq!(adopted.status, ResourceStatus::Running);
        assert!(adopted.internal_state.is_none());
        assert!(adopted.external_binding, "adoption must be recorded");

        let result = erase_without_site_bindings(&mut state)
            .await
            .expect("teardown")
            .expect("teardown ran");

        assert_eq!(
            result.loop_result.outcome,
            LoopOutcome::Success,
            "{state:?}"
        );
        assert_eq!(state.status, DeploymentStatus::Deleted);
        assert!(state.error.is_none());
        let released = &state.stack_state.as_ref().unwrap().resources["database"];
        assert_eq!(released.status, ResourceStatus::Deleted);
        assert!(released.internal_state.is_none());
        assert!(released.outputs.is_none());
        assert!(released.error.is_none());
    }

    /// The record as an Operator without adoption recording wrote it: `database` has no
    /// controller and nothing says it was adopted from a binding.
    fn without_recorded_adoption(state: &mut DeploymentState) {
        let mut legacy = serde_json::to_value(state.stack_state.as_ref().unwrap()).unwrap();
        legacy["resources"]["database"]
            .as_object_mut()
            .unwrap()
            .remove("externalBinding");
        state.stack_state = Some(serde_json::from_value(legacy).unwrap());
    }

    /// The failed delete an erase on a version without adoption recording leaves behind: the
    /// database stays in the record as delete-failed, with that version's error.
    fn as_left_by_a_failed_erase_before_adoption_was_recorded(state: &mut DeploymentState) {
        let database = state
            .stack_state
            .as_mut()
            .unwrap()
            .resources
            .get_mut("database")
            .unwrap();
        *database = database.with_failure(
            ResourceStatus::DeleteFailed,
            AlienError::new(alien_infra::ErrorData::ResourceStateSerializationFailed {
                resource_id: "database".to_string(),
                message: "Missing controller state for non-external resource deletion".to_string(),
            })
            .into_generic(),
        );
        state.status = DeploymentStatus::TeardownFailed;
    }

    /// The false erase: a record written before adoption was recorded can't be told apart from
    /// a resource that lost its controller. Teardown must fail on every attempt and keep the
    /// database in the record. Before, the second attempt read the failed delete as never
    /// created, dropped the record and reported the deployment erased while the database was
    /// still running.
    #[tokio::test]
    async fn erase_of_a_controllerless_resource_not_recorded_as_bound_fails_on_every_attempt() {
        let mut state = erase_handoff_with_site_bound_database().await;
        without_recorded_adoption(&mut state);

        let recorded_config = state.stack_state.as_ref().unwrap().resources["database"]
            .config
            .clone();

        for attempt in 1..=2 {
            if attempt == 2 {
                // Start the retry from the error an older version recorded, so only a retry
                // that ran the delete again can record why it refused.
                as_left_by_a_failed_erase_before_adoption_was_recorded(&mut state);
            }
            let result = erase_without_site_bindings(&mut state).await;
            let failed = match result {
                Ok(Some(result)) => result.loop_result.outcome == LoopOutcome::Failure,
                Ok(None) => false,
                Err(_) => true,
            };
            assert!(failed, "attempt {attempt} must fail: {state:?}");
            assert_eq!(
                state.status,
                DeploymentStatus::TeardownFailed,
                "attempt {attempt} must not report the deployment erased"
            );
            let database = &state.stack_state.as_ref().unwrap().resources["database"];
            assert_eq!(
                database.status,
                ResourceStatus::DeleteFailed,
                "attempt {attempt}"
            );
            assert_eq!(
                database.config, recorded_config,
                "attempt {attempt} must keep the database in the record"
            );
            let error = database
                .error
                .as_ref()
                .expect("the database names why it can't be deleted");
            assert_eq!(
                error.code, "RESOURCE_PROVENANCE_UNKNOWN",
                "attempt {attempt} must retry the delete and refuse it again"
            );
            assert!(error.message.contains("'database'"), "{}", error.message);
            assert!(!error.internal, "the operator must see why");
        }
    }
}
