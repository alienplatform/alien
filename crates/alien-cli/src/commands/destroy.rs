//! Destroy command — tears down a deployment's cloud resources via the manager.
//!
//! Flow:
//! 1. Resolve the deployment from a token, local tracking, or authenticated manager state
//! 2. Discover manager (resolve_manager)
//! 3. Request deletion via manager
//! 4. Run deletion step loop (acquire → step → reconcile → release)

use crate::commands::deploy::deployment_manager_http_client;
use crate::deployment_tracking::{
    validate_token, DeploymentToken, DeploymentTracker, TrackedDeployment,
};
use crate::error::{ErrorData, Result};
use crate::execution_context::{ExecutionMode, ManagerContext};
use crate::interaction::{ConfirmationMode, InteractionMode};
use crate::output::prompt_confirm;
use crate::ui::{command, contextual_heading, dim_label, success_line, FixedSteps};
use alien_core::{
    ClientConfig, DeployerSecretReport, DeploymentConfig, DeploymentState, DeploymentStatus,
    Platform,
};
use alien_deployment::loop_contract::{LoopOperation, LoopOutcome};
use alien_deployment::manager_api_transport::{
    acquire_setup_delete_deployment, combine_operation_and_finalization, finalize_step_loop,
    release_deployment, ManagerApiTransport, SetupDeleteAcquireOutcome,
};
use alien_deployment::runner::{RunnerPolicy, RunnerResult};
use alien_error::{AlienError, Context, ContextError, IntoAlienError};
use alien_infra::ClientConfigExt;
use alien_manager_api::SdkResultExt as _;
#[cfg(feature = "platform")]
use alien_platform_api::SdkResultExt as _;
use clap::Parser;
use std::str::FromStr;
use tracing::info;
use uuid::Uuid;

#[derive(Parser, Debug, Clone)]
#[command(
    about = "Destroy resources from a deployment",
    long_about = "Destroy a deployment's cloud resources via the manager.",
    after_help = "EXAMPLES:
    # Destroy a tracked deployment
    alien destroy --name production --platform aws

    # Force-destroy (skip resource teardown)
    alien destroy --name production --platform aws --force"
)]
pub struct DestroyArgs {
    /// Deployment API key for setup teardown (optional with local tracking or an Alien login)
    #[arg(long)]
    pub token: Option<String>,

    /// Deployment ID, <group>/<name>, or a unique deployment name in the selected project
    #[arg(long)]
    pub name: String,

    /// Target platform (required by `alien destroy`; `alien dev destroy` is always local)
    #[arg(long)]
    pub platform: Option<String>,

    /// Force-destroy: skip resource teardown and delete the record immediately.
    #[arg(long)]
    pub force: bool,

    /// Permanently erase durable data instead of retaining it. Also erases data an
    /// earlier destroy kept.
    #[arg(long, conflicts_with = "force")]
    pub erase_data: bool,

    /// Skip confirmation for cloud destruction (local dev destruction never prompts)
    #[arg(long)]
    pub yes: bool,
}

pub async fn destroy_task(args: DestroyArgs, ctx: ExecutionMode) -> Result<()> {
    info!("Starting destroy command");
    let platform_name = args.platform.clone().ok_or_else(|| {
        AlienError::new(ErrorData::ValidationError {
            field: "platform".to_string(),
            message: "--platform is required".to_string(),
        })
    })?;
    let platform = Platform::from_str(&platform_name).map_err(|e| {
        AlienError::new(ErrorData::ValidationError {
            field: "platform".to_string(),
            message: e,
        })
    })?;

    let confirmation = InteractionMode::current(false).confirmation_mode(
        args.yes,
        "Destruction requires confirmation. Pass --yes to run non-interactively.",
    )?;

    let tracker = if args.token.is_none() {
        Some(DeploymentTracker::new()?)
    } else {
        None
    };
    let tracked = tracker
        .as_ref()
        .and_then(|tracker| tracker.get_deployment(&args.name).cloned());
    let (mut tracked_deployment, manager_ctx) =
        resolve_destroy_target(&args, &ctx, &platform_name, tracked, tracker.as_ref()).await?;
    if matches!(confirmation, ConfirmationMode::Prompt)
        && !prompt_confirm(
            &if args.force {
                format!(
                    "Forget deployment '{}' ({}) and leave its resources running?",
                    tracked_deployment.name, tracked_deployment.deployment_id
                )
            } else if args.erase_data {
                format!(
                    "Destroy deployment '{}' ({}) and permanently erase its data?",
                    tracked_deployment.name, tracked_deployment.deployment_id
                )
            } else {
                format!(
                    "Stop deployment '{}' ({}) and retain its durable data?",
                    tracked_deployment.name, tracked_deployment.deployment_id
                )
            },
            false,
        )?
    {
        println!("Destruction cancelled.");
        return Ok(());
    }
    let steps = FixedSteps::new(&["Resolve deployment", "Resolve manager", "Delete resources"]);
    ensure_destroy_token(&args, &ctx, &mut tracked_deployment).await?;
    println!(
        "{}",
        contextual_heading("Destroying", &tracked_deployment.name, &[])
    );
    steps.complete(
        0,
        Some(format!(
            "{} ({})",
            tracked_deployment.name, tracked_deployment.deployment_id
        )),
    );
    steps.activate(1, Some("Discovering manager...".to_string()));

    steps.complete(1, Some(format!("Manager: {}", manager_ctx.manager_url)));

    destroy_tracked_deployment(&args, platform, &tracked_deployment, manager_ctx, steps).await
}

/// Resolve cloud cleanup independently of the machine that installed it.
///
/// `tracked` is this machine's saved entry for the name the user typed. A deployment
/// referenced another way still uses the key `tracker` saved for it at deploy time, so
/// only a deployment this machine did not deploy needs a newly minted token.
async fn resolve_destroy_target(
    args: &DestroyArgs,
    ctx: &ExecutionMode,
    platform: &str,
    tracked: Option<TrackedDeployment>,
    tracker: Option<&DeploymentTracker>,
) -> Result<(TrackedDeployment, ManagerContext)> {
    if let Some(token) = &args.token {
        let DeploymentToken::Deployment {
            deployment_id,
            project_id,
            workspace_id,
        } = validate_token(token, &ctx.base_url()).await?
        else {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "token".to_string(),
                message: "Destroy requires a deployment-scoped token".to_string(),
            }));
        };
        let token_ctx = match ctx {
            ExecutionMode::Standalone { server_url, .. } => ExecutionMode::Standalone {
                server_url: server_url.clone(),
                api_key: token.clone(),
            },
            #[cfg(feature = "platform")]
            ExecutionMode::Platform {
                base_url,
                no_browser,
                workspace,
                project,
                ..
            } => ExecutionMode::Platform {
                base_url: base_url.clone(),
                api_key: Some(token.clone()),
                no_browser: *no_browser,
                workspace: workspace.clone(),
                project: project.clone(),
            },
            ExecutionMode::Dev { .. } => ctx.clone(),
        };
        let manager = token_ctx
            .resolve_manager_metadata_only(&project_id, platform)
            .await?;
        let deployment = manager
            .client
            .get_deployment()
            .id(&deployment_id)
            .send()
            .await
            .into_sdk_error()
            .await
            .context(ErrorData::ConfigurationError {
                message: "Failed to resolve the deployment token's target".to_string(),
            })?
            .into_inner();
        let reference_matches = if let Some((group, name)) = args.name.split_once('/') {
            let parent = deployment.deployment_group.as_ref().ok_or_else(|| {
                AlienError::new(ErrorData::ValidationError {
                    field: "name".to_string(),
                    message: format!(
                        "This manager does not expose the token target's group name. Use --name {deployment_id} with this token"
                    ),
                })
            })?;
            group == parent.name.as_str() && name == deployment.name.as_str()
        } else {
            args.name == deployment_id || args.name == deployment.name.as_str()
        };
        if !reference_matches {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "name".to_string(),
                message: "The supplied token belongs to a different deployment".to_string(),
            }));
        }
        if deployment.platform.to_string() != platform {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "platform".to_string(),
                message: format!("Deployment '{}' uses {}", args.name, deployment.platform),
            }));
        }
        return Ok((
            TrackedDeployment {
                name: deployment.name.to_string(),
                deployment_id,
                project_id,
                workspace_id,
                api_key: token.clone(),
            },
            manager,
        ));
    }
    if let Some(tracked) = tracked {
        let manager = ctx
            .resolve_manager_metadata_only(&tracked.project_id, platform)
            .await?;
        return Ok((tracked, manager));
    }

    let (project_id, _) = ctx.resolve_project(None, true).await?;
    #[cfg(feature = "platform")]
    let platform_target = if ctx.is_platform() {
        let reference = if args.name.starts_with("dep_") || args.name.contains('/') {
            args.name.clone()
        } else {
            resolve_platform_name(ctx, &args.name, &project_id).await?
        };
        Some(
            crate::platform_deployment_resolver::resolve_with_manager(ctx, &reference, None, true)
                .await?,
        )
    } else {
        None
    };
    // Only the platform knows which project a deployment belongs to. A manager
    // serves one project and reports a placeholder `projectId` for every
    // deployment, so its record cannot be compared with the selected project.
    #[cfg(feature = "platform")]
    let (manager, reference, owning_project_id) = if let Some(target) = platform_target {
        (
            target.manager,
            String::from(target.detail.id),
            Some(String::from(target.detail.project_id)),
        )
    } else {
        (
            ctx.resolve_manager_metadata_only(&project_id, platform)
                .await?,
            args.name.clone(),
            None,
        )
    };
    #[cfg(not(feature = "platform"))]
    let (manager, reference, owning_project_id) = (
        ctx.resolve_manager_metadata_only(&project_id, platform)
            .await?,
        args.name.clone(),
        None::<String>,
    );
    if owning_project_id.is_some_and(|owner| owner != project_id) {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "project".to_string(),
            message: format!(
                "Deployment '{}' belongs to a different project. Select its project with --project",
                args.name
            ),
        }));
    }
    let deployment = if reference.starts_with("dep_") || reference.contains('/') {
        crate::deployment_resolver::resolve(&manager.client, &reference, ctx.is_dev()).await?
    } else {
        resolve_untracked_name(ctx, &manager.client, &reference).await?
    };
    if deployment.platform.to_string() != platform {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "platform".to_string(),
            message: format!("Deployment '{}' uses {}", args.name, deployment.platform),
        }));
    }
    let saved_key = tracker
        .and_then(|tracker| tracker.get_deployment_by_id(deployment.id.as_str()))
        .filter(|saved| saved.project_id == project_id)
        .map(|saved| saved.api_key.clone());
    let api_key = saved_key.unwrap_or_default();
    Ok((
        TrackedDeployment {
            name: deployment.name.to_string(),
            deployment_id: deployment.id,
            project_id,
            workspace_id: deployment.workspace_id,
            api_key,
        },
        manager,
    ))
}

/// Mint teardown credentials only after the user accepts destruction.
async fn ensure_destroy_token(
    args: &DestroyArgs,
    ctx: &ExecutionMode,
    target: &mut TrackedDeployment,
) -> Result<()> {
    if args.force || !target.api_key.is_empty() {
        return Ok(());
    }
    if !ctx.is_platform() {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "token".to_string(),
            message: "Supply --token with the deployment token to run setup teardown".to_string(),
        }));
    }
    #[cfg(feature = "platform")]
    {
        let workspace = ctx.resolve_workspace_query_with_bootstrap(true).await?;
        let client = ctx.sdk_client().await?;
        let mut request = client
            .create_deployment_token()
            .id(target.deployment_id.as_str());
        if let Some(workspace) = workspace.as_deref() {
            request = request.workspace(workspace);
        }
        target.api_key = request
            .body(&alien_platform_api::types::CreateDeploymentTokenRequest {
                description: Some("CLI setup teardown".try_into().into_alien_error().context(
                    ErrorData::ConfigurationError {
                        message: "Invalid teardown token description".to_string(),
                    },
                )?),
                expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(24)),
            })
            .send()
            .await
            .into_sdk_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to create a deployment-scoped setup teardown token".to_string(),
            })?
            .into_inner()
            .token;
    }
    Ok(())
}

#[cfg(feature = "platform")]
async fn resolve_platform_name(
    ctx: &ExecutionMode,
    name: &str,
    project_id: &str,
) -> Result<String> {
    let mut ids: Vec<String> = Vec::new();
    let client = ctx.sdk_client().await?;
    let workspace = ctx.resolve_workspace_query_with_bootstrap(true).await?;
    let mut cursor: Option<String> = None;
    loop {
        let mut request = client.list_deployments().project(project_id);
        if let Some(workspace) = workspace.as_deref() {
            request = request.workspace(workspace);
        }
        if let Some(cursor) = cursor.as_deref() {
            request = request.cursor(cursor);
        }
        let page = request
            .send()
            .await
            .into_sdk_error()
            .context(ErrorData::ConfigurationError {
                message: format!("Failed to resolve deployment '{name}'"),
            })?
            .into_inner();
        ids.extend(
            page.items
                .into_iter()
                .filter(|d| d.name.as_str() == name)
                .map(|d| d.id.to_string()),
        );
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    if ids.len() != 1 {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "name".to_string(),
            message: format!("Expected one deployment named '{name}' in the selected project; found {}. Supply an ID or <group>/<name>", ids.len()),
        }));
    }
    Ok(ids.remove(0))
}

/// Legacy `--name` against a standalone or local manager remains usable, but
/// only for an exact, unique match. Such a manager serves a single project.
async fn resolve_untracked_name(
    ctx: &ExecutionMode,
    manager: &alien_manager_api::Client,
    name: &str,
) -> Result<alien_manager_api::types::DeploymentResponse> {
    // The manager only accepts a name filter together with a deployment group, so list
    // without one and match the exact name here.
    let page = manager
        .list_deployments()
        .send()
        .await
        .into_sdk_error()
        .await
        .context(ErrorData::ConfigurationError {
            message: format!("Failed to resolve deployment '{name}'"),
        })?
        .into_inner();
    if page.next_cursor.is_some() {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "name".to_string(),
            message: "This manager returned an incomplete list. Supply a deployment ID or <group>/<name> instead".to_string(),
        }));
    }
    let ids: Vec<String> = page
        .items
        .into_iter()
        .filter(|d| d.name.as_str() == name)
        .map(|d| d.id.to_string())
        .collect();
    if ids.len() != 1 {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "name".to_string(),
            message: if ids.is_empty() {
                format!("Deployment '{name}' was not found. Check `alien deployments ls`")
            } else {
                format!("Multiple deployments are named '{name}'. Supply a deployment ID or <group>/<name> instead")
            },
        }));
    }
    crate::deployment_resolver::resolve(manager, &ids[0], ctx.is_dev()).await
}

/// Drive local cleanup through the same setup-authority handoff as cloud cleanup.
pub(crate) async fn destroy_local_target(
    port: u16,
    deployment: alien_manager_api::types::DeploymentResponse,
    args: &DestroyArgs,
) -> Result<()> {
    let manager = ExecutionMode::Dev { port }
        .resolve_manager_metadata_only(&deployment.project_id, "local")
        .await?;
    let tracked = TrackedDeployment {
        name: deployment.name,
        deployment_id: deployment.id,
        project_id: deployment.project_id,
        workspace_id: deployment.workspace_id,
        api_key: String::new(),
    };
    let steps = FixedSteps::new(&["Resolve deployment", "Resolve manager", "Delete resources"]);
    destroy_tracked_deployment(args, Platform::Local, &tracked, manager, steps).await
}

/// Delete a tracked deployment through its resolved manager.
async fn destroy_tracked_deployment(
    args: &DestroyArgs,
    platform: Platform,
    tracked_deployment: &TrackedDeployment,
    manager_ctx: ManagerContext,
    steps: FixedSteps,
) -> Result<()> {
    // Manager discovery may authenticate as the user, but teardown drives the
    // manager's sync endpoints, which only accept the deployment's own token.
    let operator_client = manager_ctx.client;
    let manager_client = if platform == Platform::Local && manager_ctx.auth_token.is_none() {
        operator_client.clone()
    } else {
        alien_manager_api::Client::new_with_client(
            &manager_ctx.manager_url,
            deployment_manager_http_client(
                &tracked_deployment.api_key,
                manager_ctx.workspace.as_deref(),
            )?,
        )
    };

    // Step 3: Delete via manager
    steps.activate(2, Some(tracked_deployment.deployment_id.clone()));

    if args.force {
        operator_client
            .delete_deployment()
            .id(&tracked_deployment.deployment_id)
            .body(alien_manager_api::types::DeleteDeploymentRequest {
                action: alien_manager_api::types::DeleteDeploymentAction::Forget,
            })
            .send()
            .await
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to force-delete deployment record".to_string(),
            })?;

        steps.complete(2, Some("Force-deleted".to_string()));
        drop(steps);
        eprintln!();
        println!("{}", success_line("Deployment force-deleted."));
        return Ok(());
    }

    let pre_delete_deployment = manager_client
        .get_deployment()
        .id(&tracked_deployment.deployment_id)
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to get deployment from manager".to_string(),
        })?
        .into_inner();

    if let Some(action) = deletion_request(&pre_delete_deployment.status, args.erase_data) {
        operator_client
            .delete_deployment()
            .id(&tracked_deployment.deployment_id)
            .body(alien_manager_api::types::DeleteDeploymentRequest { action })
            .send()
            .await
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to request deployment deletion".to_string(),
            })?;
    } else {
        steps.activate(2, Some("Setup teardown required".to_string()));
    }

    // Run the deletion step loop
    let stored_environment_info: Option<alien_core::EnvironmentInfo> = pre_delete_deployment
        .environment_info
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to deserialize environment_info".to_string(),
        })?;
    let client_env =
        client_env_with_stored_region(std::env::vars().collect(), stored_environment_info.as_ref());
    let client_config = ClientConfig::from_env(platform, &client_env)
        .await
        .context(ErrorData::ConfigurationError {
            message: format!("Failed to build client config for platform {:?}", platform),
        })?;

    // Prepare from the record read before requesting deletion. The runtime can
    // remove it immediately after that request.
    let deployment = pre_delete_deployment;

    let status: DeploymentStatus =
        serde_json::from_value(serde_json::Value::String(deployment.status.clone()))
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: format!("Unknown deployment status: {}", deployment.status),
            })?;

    let mut current = DeploymentState {
        status,
        platform,
        current_release: None,
        target_release: None,
        stack_state: deployment
            .stack_state
            .map(serde_json::from_value)
            .transpose()
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to deserialize stack_state".to_string(),
            })?,
        error: None,
        environment_info: deployment
            .environment_info
            .map(serde_json::from_value)
            .transpose()
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to deserialize environment_info".to_string(),
            })?,
        runtime_metadata: deployment
            .runtime_metadata
            .map(|rm| serde_json::to_value(rm).and_then(serde_json::from_value))
            .transpose()
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to deserialize runtime_metadata".to_string(),
            })?,
        retry_requested: deployment.retry_requested,
        // The manager rejects a report that changes the recorded protocol.
        protocol_version: super::deploy::recorded_protocol_version(
            &deployment.id,
            deployment.deployment_protocol_version,
        )?,
    };

    // A delete acts in the namespace the record holds for the Helm release, not the shell's.
    let client_config = alien_deployment::delete_client_config::client_config_for_cli_delete(
        client_config,
        &current,
    );

    // Deployer secrets were written by the deployer, not Alien, so deletion
    // keeps them. Name each one with the command that deletes it.
    let kept_deployer_secrets = kept_deployer_secrets(current.runtime_metadata.as_ref());
    // Keys Alien created in the setup stay too: read before teardown removes their state.
    let kept_keys = alien_cli_common::kept_keys::kept_keys(current.stack_state.as_ref());
    // Container disks don't stay: say what does, also read before teardown.
    let kept_disks = alien_cli_common::kept_disks::kept_disks(current.stack_state.as_ref());

    let stack_settings: alien_core::StackSettings = deployment
        .stack_settings
        .map(serde_json::from_value)
        .transpose()
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to deserialize stack_settings".to_string(),
        })?
        .unwrap_or_default();

    let mut config: DeploymentConfig = serde_json::from_value(serde_json::json!({
        "stackSettings": serde_json::to_value(&stack_settings).unwrap_or_default(),
        "environmentVariables": {
            "variables": [],
            "hash": "",
            "createdAt": ""
        }
    }))
    .into_alien_error()
    .context(ErrorData::ConfigurationError {
        message: "Failed to construct deployment config".to_string(),
    })?;

    // Settling an adopted resource's deletion needs its binding, and the manager keeps
    // bindings in stack settings rather than on the deployment config the executor reads.
    if let Some(external_bindings) = stack_settings.external_bindings.clone() {
        config.external_bindings = external_bindings;
    }

    // Acquire → step loop → reconcile → release
    let session = format!("cli-destroy-{}", Uuid::new_v4());
    // The deletion this command requested removes the deployment's own token
    // with its record, so confirm a refused acquire with the operator's access.
    let acquire_outcome = acquire_setup_delete_deployment(
        &manager_client,
        &operator_client,
        &tracked_deployment.deployment_id,
        &session,
        stack_settings.deployment_model,
        "cli",
        args.erase_data,
    )
    .await
    .context(ErrorData::ConfigurationError {
        message: "Failed to acquire deployment lock for deletion".to_string(),
    })?;
    let (execution_claim, locked_deployment) = match acquire_outcome {
        SetupDeleteAcquireOutcome::Acquired {
            execution_claim,
            deployment,
        } => (execution_claim, *deployment),
        SetupDeleteAcquireOutcome::PolicyRefused { message } => {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "erase_data".to_string(),
                message,
            }));
        }
        SetupDeleteAcquireOutcome::LockedReadFailed { message } => {
            return Err(AlienError::new(ErrorData::ConfigurationError { message }));
        }
        SetupDeleteAcquireOutcome::AlreadyDeleted => return Ok(()),
    };

    let preparation: Result<()> = async {
        // The record the acquire read with the lock held.
        let deployment = locked_deployment;

        current.status =
            serde_json::from_value(serde_json::Value::String(deployment.status.clone()))
                .into_alien_error()
                .context(ErrorData::ConfigurationError {
                    message: format!("Unknown deployment status: {}", deployment.status),
                })?;
        current.stack_state = deployment
            .stack_state
            .map(serde_json::from_value)
            .transpose()
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to deserialize stack_state".to_string(),
            })?;
        // The deletion request recorded the retain or erase choice after the first read.
        current.runtime_metadata = deployment
            .runtime_metadata
            .map(|rm| serde_json::to_value(rm).and_then(serde_json::from_value))
            .transpose()
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to deserialize runtime_metadata".to_string(),
            })?;

        Ok(())
    }
    .await;
    if let Err(error) = preparation {
        let release = release_deployment(
            &manager_client,
            &tracked_deployment.deployment_id,
            &session,
            execution_claim.as_ref(),
        )
        .await;
        return combine_operation_and_finalization(Err(error), release).context(
            ErrorData::ConfigurationError {
                message: "Deployment teardown preparation failed".to_string(),
            },
        );
    }

    let transport = ManagerApiTransport::with_execution_claim(
        manager_client.clone(),
        session.clone(),
        execution_claim.clone(),
    );
    let policy = RunnerPolicy {
        max_steps: 400,
        operation: LoopOperation::Delete,
        delay_strategy: alien_deployment::runner::DelayStrategy::Inline,
    };

    // A deployment already handed to setup teardown (including one whose setup teardown failed
    // and is being retried) resumes there: the runtime loop has nothing left to run for it.
    let resumes_setup_teardown = matches!(
        current.status,
        DeploymentStatus::TeardownRequired
            | DeploymentStatus::RetentionRequired
            | DeploymentStatus::TeardownFailed
    );
    let runner_result = if resumes_setup_teardown {
        alien_deployment::setup_teardown::run_setup_teardown_after_handoff(
            &mut current,
            &mut config,
            &client_config,
            &tracked_deployment.deployment_id,
            &policy,
            &transport,
            None,
        )
        .await
        .map(|setup_result| {
            setup_result.unwrap_or_else(|| RunnerResult {
                loop_result: alien_deployment::loop_contract::LoopResult {
                    stop_reason: alien_deployment::loop_contract::LoopStopReason::Synced,
                    outcome: LoopOutcome::Neutral,
                    final_status: current.status,
                },
                steps_executed: 0,
                state_persisted: true,
            })
        })
    } else {
        alien_deployment::persisted_digest_key::use_user_secrets_digest_key();
        match alien_deployment::runner::run_step_loop(
            &mut current,
            &mut config,
            &client_config,
            &tracked_deployment.deployment_id,
            &policy,
            &transport,
            None,
            None,
        )
        .await
        {
            // Runtime cleanup hands off at TeardownRequired, or at RetentionRequired when data is
            // kept; this CLI holds the setup credentials that finish either.
            Ok(result)
                if (result.loop_result.outcome == LoopOutcome::Success
                    && current.status == DeploymentStatus::TeardownRequired)
                    || current.status == DeploymentStatus::RetentionRequired =>
            {
                alien_deployment::setup_teardown::run_setup_teardown_after_handoff(
                    &mut current,
                    &mut config,
                    &client_config,
                    &tracked_deployment.deployment_id,
                    &policy,
                    &transport,
                    None,
                )
                .await
                .map(|setup_result| setup_result.unwrap_or(result))
            }
            other => other,
        }
    };
    let semantic_failure_status = runner_result.as_ref().ok().and_then(|result| {
        (result.loop_result.outcome == LoopOutcome::Failure)
            .then(|| result.loop_result.final_status.clone())
    });

    let runner_result = finalize_step_loop(
        &manager_client,
        &tracked_deployment.deployment_id,
        &session,
        execution_claim.as_ref(),
        &current,
        runner_result,
    )
    .await;

    if let Some(status) = semantic_failure_status {
        steps.fail(2, Some(format!("{status:?}")));
    }

    let RunnerResult {
        loop_result,
        steps_executed,
        ..
    } = runner_result.context(ErrorData::GenericError {
        message: "deletion step loop failed".to_string(),
    })?;

    info!(
        steps_executed = steps_executed,
        stop_reason = ?loop_result.stop_reason,
        outcome = ?loop_result.outcome,
        final_status = ?loop_result.final_status,
        "Deletion loop finished"
    );

    match loop_result.outcome {
        LoopOutcome::Success if loop_result.final_status == DeploymentStatus::Retained => {
            steps.complete(2, Some("Data retained".to_string()));
            println!(
                "{}",
                success_line(
                    "Deployment destroyed. Its data was kept in your cloud account; run destroy again with --erase-data to remove it."
                )
            );
        }
        LoopOutcome::Success => {
            steps.complete(2, Some("Deleted".to_string()));
            println!("{}", success_line("Deployment destroyed."));
        }
        LoopOutcome::Failure => {
            steps.fail(2, Some(format!("{:?}", loop_result.final_status)));
            let failed = ErrorData::DeploymentFailed {
                message: format!("deletion failed at status {:?}", loop_result.final_status),
            };
            // The final state's headline error names each failed resource and its cause.
            return Err(
                match alien_deployment::deployment_headline_error_from_state(&current) {
                    Some(cause) => cause.context(failed),
                    None => AlienError::new(failed),
                },
            );
        }
        LoopOutcome::Neutral => {
            if loop_result.final_status == DeploymentStatus::Deleted {
                steps.complete(2, Some("Deleted".to_string()));
                println!("{}", success_line("Deployment destroyed."));
            } else {
                steps.complete(2, Some("Deletion in progress".to_string()));
            }
        }
    }
    drop(steps);

    let teardown = if matches!(loop_result.outcome, LoopOutcome::Success)
        || loop_result.final_status == DeploymentStatus::Deleted
    {
        alien_cli_common::kept_disks::Teardown::Finished
    } else {
        alien_cli_common::kept_disks::Teardown::Requested
    };
    print_kept_deployer_secrets(&kept_deployer_secrets);
    if !args.erase_data {
        alien_cli_common::kept_disks::print_kept_disks(&kept_disks, teardown);
    }
    alien_cli_common::kept_keys::print_kept_keys(&kept_keys);
    println!(
        "{} {} ({})",
        dim_label("Deployment"),
        args.name,
        tracked_deployment.deployment_id
    );
    if loop_result.final_status != DeploymentStatus::Deleted {
        println!(
            "{} {}",
            dim_label("Next"),
            command(&format!(
                "alien deployments get {}",
                tracked_deployment.deployment_id
            ))
        );
    }

    Ok(())
}

/// The deletion request this run sends, if any. A deletion already under way keeps its
/// recorded choice, and kept data stays kept unless this run asks to erase it.
fn deletion_request(
    status: &str,
    erase_data: bool,
) -> Option<alien_manager_api::types::DeleteDeploymentAction> {
    use alien_manager_api::types::DeleteDeploymentAction;
    match status {
        "teardown-required" | "teardown-failed" | "delete-pending" | "deleting" => None,
        "retention-required" | "retained" if !erase_data => None,
        _ if erase_data => Some(DeleteDeploymentAction::Erase),
        _ => Some(DeleteDeploymentAction::Retain),
    }
}

/// The deployer secret slots, all of them: a report can predate the deployer
/// writing the secret, so a slot last seen missing may hold a value by now.
pub(crate) fn kept_deployer_secrets(
    runtime_metadata: Option<&alien_core::RuntimeMetadata>,
) -> Vec<DeployerSecretReport> {
    runtime_metadata
        .map(|metadata| metadata.deployer_secrets.clone())
        .unwrap_or_default()
}

/// One line per kept deployer secret: what it is, where, and how to delete it.
fn kept_deployer_secret_lines(reports: &[DeployerSecretReport]) -> Vec<String> {
    reports
        .iter()
        .map(|report| {
            let location = match report.location.vault_name.as_deref() {
                Some(vault) => format!("{} in {vault}", report.location.name),
                None => report.location.name.clone(),
            };
            match report.location.delete_command.as_deref() {
                Some(delete) => format!("{} ({location}): {delete}", report.label),
                None => format!("{} ({location})", report.label),
            }
        })
        .collect()
}

pub(crate) fn print_kept_deployer_secrets(reports: &[DeployerSecretReport]) {
    if reports.is_empty() {
        return;
    }
    println!(
        "{}",
        dim_label(
            "Deployer secrets are kept (you write them, so Alien does not delete them). Delete any you wrote and no longer need:"
        )
    );
    for line in kept_deployer_secret_lines(reports) {
        println!("  {line}");
    }
}

/// The deployment already recorded its GCP region, so a laptop without
/// `GCP_REGION` set does not ask the metadata server (which only exists on Google
/// compute). An explicit `GCP_REGION` still wins.
fn client_env_with_stored_region(
    mut env: std::collections::HashMap<String, String>,
    stored: Option<&alien_core::EnvironmentInfo>,
) -> std::collections::HashMap<String, String> {
    if let Some(alien_core::EnvironmentInfo::Gcp(gcp)) = stored {
        if !env.contains_key("GCP_REGION") {
            env.insert("GCP_REGION".to_string(), gcp.region.clone());
        }
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::State,
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
        routing::{get, post},
        Json, Router,
    };
    use std::sync::{Arc, Mutex};

    const DEPLOYMENT_TOKEN: &str = "deployment-secret";

    #[tokio::test]
    async fn noninteractive_destroy_requires_yes_before_any_request() {
        let server = httpmock::MockServer::start_async().await;
        let requests = server
            .mock_async(|_when, then| {
                then.status(500);
            })
            .await;
        let error = destroy_task(
            DestroyArgs {
                token: None,
                name: "dep_test".to_string(),
                platform: Some("test".to_string()),
                force: false,
                erase_data: false,
                yes: false,
            },
            ExecutionMode::Standalone {
                server_url: server.base_url(),
                api_key: "operator".to_string(),
            },
        )
        .await
        .expect_err("automation must acknowledge destruction before resolving a target");
        assert!(error.message.contains("Pass --yes"), "{error}");
        requests.assert_hits_async(0).await;
    }

    fn deployer_secret(
        label: &str,
        status: alien_core::DeployerSecretStatus,
    ) -> DeployerSecretReport {
        let location = alien_core::deployer_secret_location(
            &alien_core::bindings::VaultBinding::parameter_store("stack-deployer-secrets"),
            &alien_core::deployer_secret_vault_key(label),
            &alien_core::DeployerSecretLocationContext {
                aws_region: Some("us-east-1".to_string()),
                ..Default::default()
            },
        )
        .expect("location");
        DeployerSecretReport {
            input_id: label.to_lowercase(),
            label: label.to_string(),
            required: true,
            status,
            message: None,
            version: None,
            location,
        }
    }

    #[test]
    fn destroy_names_every_deployer_secret_slot_with_its_delete_command() {
        use alien_core::DeployerSecretStatus::{Invalid, Missing, Present};

        let state = DeploymentState {
            status: DeploymentStatus::DeletePending,
            platform: Platform::Aws,
            current_release: None,
            target_release: None,
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: Some(alien_core::RuntimeMetadata {
                deployer_secrets: vec![
                    deployer_secret("Token", Present),
                    deployer_secret("Unwritten", Missing),
                    deployer_secret("Plaintext", Invalid),
                ],
                ..Default::default()
            }),
            retry_requested: false,
            protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
        };

        let kept = kept_deployer_secrets(state.runtime_metadata.as_ref());

        assert_eq!(
            kept_deployer_secret_lines(&kept),
            vec![
                "Token (stack-deployer-secrets-token): aws ssm delete-parameter --region us-east-1 --name 'stack-deployer-secrets-token'".to_string(),
                "Unwritten (stack-deployer-secrets-unwritten): aws ssm delete-parameter --region us-east-1 --name 'stack-deployer-secrets-unwritten'".to_string(),
                "Plaintext (stack-deployer-secrets-plaintext): aws ssm delete-parameter --region us-east-1 --name 'stack-deployer-secrets-plaintext'".to_string(),
            ],
            "a slot last reported missing may have been written since"
        );
    }

    #[derive(Default)]
    struct ManagerState {
        acquire_authorizations: Vec<String>,
        delete_authorizations: Vec<String>,
        deleted: bool,
        invalid_after_acquire: bool,
        release_count: usize,
    }

    type Shared = Arc<Mutex<ManagerState>>;

    async fn get_deployment(State(state): State<Shared>) -> Response {
        if state.lock().unwrap().deleted {
            return StatusCode::NOT_FOUND.into_response();
        }
        let mut record = deployment_record();
        let state = state.lock().unwrap();
        if state.invalid_after_acquire && !state.acquire_authorizations.is_empty() {
            record["status"] = serde_json::json!("invalid-status");
        }
        Json(record).into_response()
    }

    fn deployment_record() -> serde_json::Value {
        serde_json::json!({
            "id": "dep_test",
            "name": "test",
            "platform": "test",
            "status": "teardown-required",
            "deploymentGroupId": "dg_test",
            "deploymentProtocolVersion": 1,
            "projectId": "proj_test",
            "workspaceId": "ws_test",
            "retryRequested": false,"updateBlocked":false, "protected":false,
            "createdAt": "2026-10-05T00:00:00Z"
        })
    }

    async fn list_token_deployment() -> StatusCode {
        StatusCode::FORBIDDEN
    }

    /// Mirrors the platform: sync acquire only accepts deployment-scoped tokens.
    /// A granted acquire finds nothing left to tear down, so the deployment is gone.
    async fn acquire(State(state): State<Shared>, headers: HeaderMap) -> Response {
        let authorization = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let mut state = state.lock().unwrap();
        state.acquire_authorizations.push(authorization.clone());
        if authorization != format!("Bearer {DEPLOYMENT_TOKEN}") {
            return StatusCode::FORBIDDEN.into_response();
        }
        if state.invalid_after_acquire {
            return Json(
                serde_json::json!({ "deployments": [{ "deployment": deployment_record() }] }),
            )
            .into_response();
        }
        state.deleted = true;
        Json(serde_json::json!({ "deployments": [] })).into_response()
    }

    async fn release_after_preparation_failure(
        State(state): State<Shared>,
        Json(body): Json<serde_json::Value>,
    ) -> StatusCode {
        assert_eq!(body["deploymentId"], "dep_test");
        assert!(body["session"]
            .as_str()
            .unwrap()
            .starts_with("cli-destroy-"));
        state.lock().unwrap().release_count += 1;
        StatusCode::OK
    }

    async fn whoami() -> Json<serde_json::Value> {
        Json(serde_json::json!({
            "kind": "serviceAccount", "id": "sa_test", "workspaceId": "ws_test",
            "role": "deployment.manager",
            "scope": { "type": "deployment", "deploymentId": "dep_test", "projectId": "proj_test" }
        }))
    }

    #[cfg(feature = "platform")]
    #[test]
    fn destroy_requests_erase_only_when_asked_and_resumes_deletions_in_progress() {
        use alien_manager_api::types::DeleteDeploymentAction::{Erase, Retain};
        assert_eq!(deletion_request("running", false), Some(Retain));
        assert_eq!(deletion_request("running", true), Some(Erase));
        // Kept data can be erased later; without the flag a rerun only finishes retention.
        for status in ["retention-required", "retained"] {
            assert_eq!(deletion_request(status, false), None);
            assert_eq!(deletion_request(status, true), Some(Erase));
        }
        // The manager refuses a second request while one is under way; the run resumes it.
        for status in [
            "delete-pending",
            "deleting",
            "teardown-required",
            "teardown-failed",
        ] {
            assert_eq!(deletion_request(status, false), None);
            assert_eq!(deletion_request(status, true), None);
        }
    }

    #[tokio::test]
    async fn logged_in_destroy_mints_a_scoped_token_without_local_tracking() {
        const ID: &str = "dep_0000000000000000000000000000";
        const PROJECT: &str = "prj_0000000000000000000000000000";
        async fn project() -> Json<serde_json::Value> {
            Json(
                serde_json::json!({ "id": PROJECT, "name": "example", "workspaceId": "ws_000000000000000000000000", "createdAt": "2026-01-01T00:00:00Z" }),
            )
        }
        async fn deployment(State(state): State<Shared>) -> Response {
            let state = state.lock().unwrap();
            if state.deleted {
                return StatusCode::NOT_FOUND.into_response();
            }
            let status = if state.delete_authorizations.is_empty() {
                "running"
            } else {
                "teardown-required"
            };
            Json(
                serde_json::json!({ "id": ID, "name": "example", "platform": "test", "status": status, "deploymentGroupId": "dg_0000000000000000000000000000", "deploymentProtocolVersion": 1, "projectId": PROJECT, "workspaceId": "ws_000000000000000000000000", "managerId":"mgr_0000000000000000000000000000", "purpose":"application", "releaseChannel":"stable", "stackSettings":{}, "updatedAt":"2026-01-01T00:00:00Z", "retryRequested": false,"updateBlocked":false, "protected":false, "createdAt": "2026-01-01T00:00:00Z" }),
            ).into_response()
        }
        async fn request_delete(
            State(state): State<Shared>,
            headers: HeaderMap,
            Json(body): Json<serde_json::Value>,
        ) -> (StatusCode, Json<serde_json::Value>) {
            assert_eq!(headers["authorization"], "Bearer user-session");
            assert_eq!(body["action"], "retain");
            state
                .lock()
                .unwrap()
                .delete_authorizations
                .push(headers["authorization"].to_str().unwrap().to_string());
            (
                StatusCode::ACCEPTED,
                Json(
                    serde_json::json!({ "action": "retain", "cleanupRequired": true, "message": "Deployment deletion accepted" }),
                ),
            )
        }
        async fn token(
            headers: HeaderMap,
            Json(body): Json<serde_json::Value>,
        ) -> (StatusCode, Json<serde_json::Value>) {
            assert_eq!(headers["authorization"], "Bearer user-session");
            assert!(body["expiresAt"].is_string());
            (
                StatusCode::CREATED,
                Json(serde_json::json!({ "deploymentId": ID, "token": DEPLOYMENT_TOKEN })),
            )
        }
        let state = Shared::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_url = format!("http://{}", listener.local_addr().unwrap());
        let manager_url = server_url.clone();
        let app = Router::new()
            .route("/v1/projects/{id}", get(project))
            // Current project routing is unrelated to the deployment's recorded manager.
            .route("/v1/resolve", get(|| async { StatusCode::BAD_GATEWAY }))
            .route("/v1/managers/{id}", get(move || async move {
                Json(serde_json::json!({
                    "id":"mgr_0000000000000000000000000000", "name":"original", "url":manager_url,
                    "workspaceId":"ws_000000000000000000000000", "createdAt":"2026-01-01T00:00:00Z",
                    "defaultProjectCount":0, "managedDeploymentCount":1, "managementConfigs":{},
                    "isSystem":false, "status":"healthy", "targets":["test"]
                }))
            }))
            .route("/v1/deployments/{id}", get(deployment))
            .route("/v1/deployments/{id}/delete", post(request_delete))
            .route("/v1/sync/acquire", post(acquire))
            .route("/v1/deployments/{id}/token", post(token))
            .with_state(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let ctx = ExecutionMode::Platform {
            base_url: server_url,
            api_key: Some("user-session".to_string()),
            workspace: Some("example".to_string()),
            project: Some("example".to_string()),
            no_browser: true,
        };
        let args = DestroyArgs {
            token: None,
            name: ID.to_string(),
            platform: Some("test".to_string()),
            force: false,
            erase_data: false,
            yes: true,
        };
        let (mut target, manager) = resolve_destroy_target(&args, &ctx, "test", None, None)
            .await
            .unwrap();
        assert!(target.api_key.is_empty());
        ensure_destroy_token(&args, &ctx, &mut target)
            .await
            .unwrap();
        assert_eq!(target.deployment_id, ID);
        assert_eq!(target.api_key, DEPLOYMENT_TOKEN);
        assert_eq!(manager.auth_token.as_deref(), Some("user-session"));
        destroy_tracked_deployment(
            &args,
            Platform::Test,
            &target,
            manager,
            FixedSteps::new(&["Resolve deployment", "Resolve manager", "Delete resources"]),
        )
        .await
        .unwrap();
        let state = state.lock().unwrap();
        assert!(state.deleted);
        assert_eq!(state.delete_authorizations, vec!["Bearer user-session"]);
        assert_eq!(
            state.acquire_authorizations,
            vec![format!("Bearer {DEPLOYMENT_TOKEN}")]
        );
    }

    /// A project API key cannot mint a deployment token, so destroying by ID has to find the key
    /// this machine saved when it deployed, exactly as destroying by name does. A deployment this
    /// machine did not deploy still asks the platform for a token and reports its refusal.
    #[cfg(feature = "platform")]
    #[tokio::test]
    async fn destroy_by_id_uses_the_key_saved_at_deploy_time() {
        const ID: &str = "dep_0000000000000000000000000000";
        const UNTRACKED: &str = "dep_1111111111111111111111111111";
        const PROJECT: &str = "prj_0000000000000000000000000000";
        const PROJECT_KEY: &str = "project-key";

        #[derive(Default)]
        struct Calls {
            deleted: bool,
            delete_authorizations: Vec<String>,
            acquire_authorizations: Vec<String>,
            token_requests: Vec<String>,
        }
        type Recorded = Arc<Mutex<Calls>>;

        fn record(id: &str, status: &str) -> serde_json::Value {
            serde_json::json!({ "id": id, "name": "example", "platform": "test", "status": status, "deploymentGroupId": "dg_0000000000000000000000000000", "deploymentProtocolVersion": 1, "projectId": PROJECT, "workspaceId": "ws_000000000000000000000000", "managerId":"mgr_0000000000000000000000000000", "purpose":"application", "releaseChannel":"stable", "stackSettings":{}, "updatedAt":"2026-01-01T00:00:00Z", "retryRequested": false,"updateBlocked":false, "protected":false, "createdAt": "2026-01-01T00:00:00Z" })
        }
        async fn deployment(
            State(state): State<Recorded>,
            axum::extract::Path(id): axum::extract::Path<String>,
        ) -> Response {
            let state = state.lock().unwrap();
            if state.deleted {
                return StatusCode::NOT_FOUND.into_response();
            }
            let status = if state.delete_authorizations.is_empty() {
                "running"
            } else {
                "teardown-required"
            };
            Json(record(&id, status)).into_response()
        }
        async fn request_delete(
            State(state): State<Recorded>,
            headers: HeaderMap,
        ) -> (StatusCode, Json<serde_json::Value>) {
            state
                .lock()
                .unwrap()
                .delete_authorizations
                .push(headers["authorization"].to_str().unwrap().to_string());
            (
                StatusCode::ACCEPTED,
                Json(
                    serde_json::json!({ "action": "retain", "cleanupRequired": true, "message": "Deployment deletion accepted" }),
                ),
            )
        }
        async fn acquire(State(state): State<Recorded>, headers: HeaderMap) -> Response {
            let authorization = headers["authorization"].to_str().unwrap().to_string();
            let mut state = state.lock().unwrap();
            state.acquire_authorizations.push(authorization.clone());
            if authorization != format!("Bearer {DEPLOYMENT_TOKEN}") {
                return StatusCode::FORBIDDEN.into_response();
            }
            state.deleted = true;
            Json(serde_json::json!({ "deployments": [] })).into_response()
        }
        // The platform refuses to let a project-scoped key hand out a deployment token.
        async fn token(
            State(state): State<Recorded>,
            axum::extract::Path(id): axum::extract::Path<String>,
        ) -> (StatusCode, Json<serde_json::Value>) {
            state.lock().unwrap().token_requests.push(id);
            (
                StatusCode::FORBIDDEN,
                Json(
                    serde_json::json!({ "code": "FORBIDDEN", "message": "Unauthorized", "retryable": false, "internal": false }),
                ),
            )
        }

        let state = Recorded::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_url = format!("http://{}", listener.local_addr().unwrap());
        let manager_url = server_url.clone();
        let app = Router::new()
            .route(
                "/v1/projects/{id}",
                get(|| async {
                    Json(
                        serde_json::json!({ "id": PROJECT, "name": "example", "workspaceId": "ws_000000000000000000000000", "createdAt": "2026-01-01T00:00:00Z" }),
                    )
                }),
            )
            // The project's current manager is not the deployment's; destroy must not use it.
            .route("/v1/resolve", get(|| async { StatusCode::BAD_GATEWAY }))
            .route("/v1/managers/{id}", get(move || async move {
                Json(serde_json::json!({
                    "id":"mgr_0000000000000000000000000000", "name":"original", "url":manager_url,
                    "workspaceId":"ws_000000000000000000000000", "createdAt":"2026-01-01T00:00:00Z",
                    "defaultProjectCount":0, "managedDeploymentCount":1, "managementConfigs":{},
                    "isSystem":false, "status":"healthy", "targets":["test"]
                }))
            }))
            .route("/v1/deployments/{id}", get(deployment))
            .route("/v1/deployments/{id}/delete", post(request_delete))
            .route("/v1/sync/acquire", post(acquire))
            .route("/v1/deployments/{id}/token", post(token))
            .with_state(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let ctx = ExecutionMode::Platform {
            base_url: server_url,
            api_key: Some(PROJECT_KEY.to_string()),
            workspace: Some("example".to_string()),
            project: Some("example".to_string()),
            no_browser: true,
        };

        let dir = tempfile::tempdir().unwrap();
        let mut tracker =
            DeploymentTracker::at(dir.path().join("tracked-deployments.json")).unwrap();
        tracker
            .track(
                "example".to_string(),
                DEPLOYMENT_TOKEN.to_string(),
                crate::deployment_tracking::ValidatedDeploymentInfo {
                    deployment_id: ID.to_string(),
                    workspace_id: "ws_000000000000000000000000".to_string(),
                    project_id: PROJECT.to_string(),
                },
            )
            .unwrap();

        let args = DestroyArgs {
            token: None,
            name: ID.to_string(),
            platform: Some("test".to_string()),
            force: false,
            erase_data: false,
            yes: true,
        };
        let (target, manager) = resolve_destroy_target(
            &args,
            &ctx,
            "test",
            tracker.get_deployment(&args.name).cloned(),
            Some(&tracker),
        )
        .await
        .expect("a tracked deployment resolves by ID without minting a token");
        assert_eq!(target.deployment_id, ID);
        assert_eq!(target.api_key, DEPLOYMENT_TOKEN);
        destroy_tracked_deployment(
            &args,
            Platform::Test,
            &target,
            manager,
            FixedSteps::new(&["Resolve deployment", "Resolve manager", "Delete resources"]),
        )
        .await
        .expect("the saved deployment key tears the deployment down");
        {
            let state = state.lock().unwrap();
            assert!(state.deleted);
            assert!(state.token_requests.is_empty());
            assert_eq!(
                state.delete_authorizations,
                vec![format!("Bearer {PROJECT_KEY}")]
            );
            assert_eq!(
                state.acquire_authorizations,
                vec![format!("Bearer {DEPLOYMENT_TOKEN}")]
            );
        }

        state.lock().unwrap().deleted = false;
        let untracked = DestroyArgs {
            name: UNTRACKED.to_string(),
            ..args
        };
        let (mut target, _) = resolve_destroy_target(
            &untracked,
            &ctx,
            "test",
            tracker.get_deployment(&untracked.name).cloned(),
            Some(&tracker),
        )
        .await
        .unwrap();
        assert!(target.api_key.is_empty());
        assert!(state.lock().unwrap().token_requests.is_empty());
        let error = ensure_destroy_token(&untracked, &ctx, &mut target)
            .await
            .expect_err("another deployment does not borrow the saved key");
        assert!(
            error
                .to_string()
                .contains("Failed to create a deployment-scoped setup teardown token"),
            "{error}"
        );
        assert_eq!(state.lock().unwrap().token_requests, vec![UNTRACKED]);
    }

    /// The project ID a manager reports for every deployment, as its
    /// `/v1/deployments` routes serialize it.
    const MANAGER_PLACEHOLDER_PROJECT: &str = "prj_standalone000000000000000000";

    fn manager_record(id: &str, name: &str) -> serde_json::Value {
        serde_json::json!({ "id": id, "name": name, "platform": "test", "status": "running", "deploymentGroupId": "dg_test", "deploymentProtocolVersion": 1, "projectId": MANAGER_PLACEHOLDER_PROJECT, "workspaceId": "ws_standalone00000000000000", "retryRequested": false,"updateBlocked":false, "createdAt": "2026-01-01T00:00:00Z" })
    }

    #[tokio::test]
    async fn standalone_names_resolve_by_exact_unique_name() {
        // Like the manager, refuse a name filter without a deployment group.
        async fn list(
            axum::extract::Query(query): axum::extract::Query<
                std::collections::HashMap<String, String>,
            >,
        ) -> axum::response::Response {
            use axum::response::IntoResponse;
            if query.contains_key("name") && !query.contains_key("deploymentGroupId") {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    "name filter requires deploymentGroupId",
                )
                    .into_response();
            }
            Json(serde_json::json!({ "items": [
                manager_record("dep_test", "test"),
                manager_record("dep_testing", "testing"),
                manager_record("dep_a", "duplicate"),
                manager_record("dep_b", "duplicate"),
            ] }))
            .into_response()
        }
        async fn get_one(
            axum::extract::Path(id): axum::extract::Path<String>,
        ) -> Json<serde_json::Value> {
            Json(manager_record(&id, "test"))
        }
        let app = Router::new()
            .route("/v1/deployments", get(list))
            .route("/v1/deployments/{id}", get(get_one));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let manager = alien_manager_api::Client::new(&server_url);
        let ctx = ExecutionMode::Standalone {
            server_url,
            api_key: "operator".to_string(),
        };

        let target = resolve_untracked_name(&ctx, &manager, "test")
            .await
            .expect("a unique name resolves although the manager reports a placeholder project");
        assert_eq!(target.id, "dep_test");
        let error = resolve_untracked_name(&ctx, &manager, "duplicate")
            .await
            .unwrap_err();
        assert_eq!(error.code, "VALIDATION_ERROR");
        assert!(error.message.contains("Multiple deployments"));
        let error = resolve_untracked_name(&ctx, &manager, "missing")
            .await
            .unwrap_err();
        assert_eq!(error.code, "VALIDATION_ERROR");
        assert!(error.message.contains("was not found"));
    }

    /// `alien destroy --name dep_...` against a standalone manager, whose
    /// records carry the placeholder project rather than the CLI's `default`.
    #[tokio::test]
    async fn standalone_destroy_by_id_resolves_despite_the_placeholder_project() {
        async fn get_one(
            axum::extract::Path(id): axum::extract::Path<String>,
        ) -> Json<serde_json::Value> {
            Json(manager_record(&id, "test"))
        }
        let app = Router::new().route("/v1/deployments/{id}", get(get_one));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let ctx = ExecutionMode::Standalone {
            server_url,
            api_key: "operator".to_string(),
        };
        let args = DestroyArgs {
            token: None,
            name: "dep_test".to_string(),
            platform: Some("test".to_string()),
            force: true,
            erase_data: false,
            yes: true,
        };
        let (target, _) = resolve_destroy_target(&args, &ctx, "test", None, None)
            .await
            .expect("a deployment ID on a single-project manager resolves");
        assert_eq!(target.deployment_id, "dep_test");
        assert_eq!(target.name, "test");
        assert_eq!(target.project_id, "default");
    }

    #[tokio::test]
    async fn explicit_token_destroys_without_a_local_tracking_entry() {
        let state = Shared::default();
        let app = Router::new()
            .route("/v1/whoami", get(whoami))
            .route("/v1/deployments", get(list_token_deployment))
            .route("/v1/deployments/{id}", get(get_deployment))
            .route("/v1/sync/acquire", post(acquire))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let ctx = ExecutionMode::Standalone {
            server_url,
            api_key: "wrong-session".to_string(),
        };
        let args = DestroyArgs {
            token: Some(DEPLOYMENT_TOKEN.to_string()),
            name: "dep_test".to_string(),
            platform: Some("test".to_string()),
            force: false,
            erase_data: false,
            yes: true,
        };
        let (target, manager) = resolve_destroy_target(&args, &ctx, "test", None, None)
            .await
            .unwrap();
        assert_eq!(target.deployment_id, "dep_test");
        assert_eq!(manager.auth_token.as_deref(), Some(DEPLOYMENT_TOKEN));
        destroy_tracked_deployment(
            &args,
            Platform::Test,
            &target,
            manager,
            FixedSteps::new(&["Resolve deployment", "Resolve manager", "Delete resources"]),
        )
        .await
        .unwrap();
        assert!(state.lock().unwrap().deleted);
        assert_eq!(
            state.lock().unwrap().acquire_authorizations,
            vec![format!("Bearer {DEPLOYMENT_TOKEN}")]
        );
    }

    #[tokio::test]
    async fn explicit_token_rejects_mismatched_name_and_platform() {
        let state = Shared::default();
        let app = Router::new()
            .route("/v1/whoami", get(whoami))
            .route("/v1/deployments", get(list_token_deployment))
            .route("/v1/deployments/{id}", get(get_deployment))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let ctx = ExecutionMode::Standalone {
            server_url,
            api_key: "operator".to_string(),
        };
        for (name, platform, field) in [
            ("another", "test", "name"),
            ("other/test", "test", "name"),
            ("group/test", "test", "name"),
            ("dep_test", "aws", "platform"),
        ] {
            let args = DestroyArgs {
                token: Some(DEPLOYMENT_TOKEN.to_string()),
                name: name.to_string(),
                platform: Some(platform.to_string()),
                force: false,
                erase_data: false,
                yes: true,
            };
            let error = resolve_destroy_target(&args, &ctx, platform, None, None)
                .await
                .err()
                .expect("mismatched target must fail before mutation");
            assert_eq!(error.code, "VALIDATION_ERROR");
            assert!(error.message.contains(field));
            assert!(!state.lock().unwrap().deleted);
            assert!(state.lock().unwrap().acquire_authorizations.is_empty());
        }
    }

    #[cfg(feature = "platform")]
    const PLATFORM_DEPLOYMENT: &str = "dep_0000000000000000000000000000";
    #[cfg(feature = "platform")]
    const PLATFORM_PROJECT: &str = "prj_0000000000000000000000000000";

    /// A platform API and a separate manager, as `alien destroy` sees them
    /// when logged in. The platform records the deployment in
    /// `owning_project`; the manager reports its placeholder project.
    #[cfg(feature = "platform")]
    async fn platform_with_manager(owning_project: &'static str) -> ExecutionMode {
        let deployment_json = move || serde_json::json!({ "id": PLATFORM_DEPLOYMENT, "name": "prod", "platform": "test", "status": "running", "deploymentGroupId": "dg_0000000000000000000000000000", "deploymentProtocolVersion": 1, "projectId": owning_project, "workspaceId": "ws_000000000000000000000000", "managerId":"mgr_0000000000000000000000000000", "purpose":"application", "releaseChannel":"stable", "stackSettings":{}, "updatedAt":"2026-01-01T00:00:00Z", "retryRequested": false,"updateBlocked":false, "protected":false, "createdAt": "2026-01-01T00:00:00Z" });

        let manager_app = Router::new().route(
            "/v1/deployments/{id}",
            get(|| async { Json(manager_record(PLATFORM_DEPLOYMENT, "prod")) }),
        );
        let manager_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let manager_url = format!("http://{}", manager_listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(manager_listener, manager_app).await.unwrap() });

        let platform_app = Router::new()
            .route("/v1/projects/{id}", get(|| async {
                Json(serde_json::json!({ "id": PLATFORM_PROJECT, "name": "example", "workspaceId": "ws_000000000000000000000000", "createdAt": "2026-01-01T00:00:00Z" }))
            }))
            .route("/v1/managers/{id}", get(move || async move {
                Json(serde_json::json!({
                    "id":"mgr_0000000000000000000000000000", "name":"original", "url":manager_url,
                    "workspaceId":"ws_000000000000000000000000", "createdAt":"2026-01-01T00:00:00Z",
                    "defaultProjectCount":0, "managedDeploymentCount":1, "managementConfigs":{},
                    "isSystem":false, "status":"healthy", "targets":["test"]
                }))
            }))
            .route("/v1/deployment-groups", get(|| async {
                Json(serde_json::json!({ "items": [{ "id": "dg_0000000000000000000000000000", "name": "fleet", "externalId": null, "accessApprover": "customer", "projectId": PLATFORM_PROJECT, "workspaceId": "ws_000000000000000000000000", "createdAt": "2026-01-01T00:00:00Z" }], "nextCursor": null }))
            }))
            .route("/v1/deployments", get(move || async move {
                Json(serde_json::json!({ "items": [deployment_json()], "nextCursor": null }))
            }))
            .route("/v1/deployments/{id}", get(move || async move { Json(deployment_json()) }))
            .route("/v1/deployments/{id}/token", post(|| async {
                (
                    StatusCode::CREATED,
                    Json(serde_json::json!({ "deploymentId": PLATFORM_DEPLOYMENT, "token": DEPLOYMENT_TOKEN })),
                )
            }));
        let platform_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", platform_listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(platform_listener, platform_app).await.unwrap() });

        ExecutionMode::Platform {
            base_url,
            api_key: Some("user-session".to_string()),
            workspace: Some("example".to_string()),
            project: Some("example".to_string()),
            no_browser: true,
        }
    }

    /// `alien destroy --name dep_...` and `--name <group>/<name> --project`
    /// failed with "The deployment belongs to a different project": the
    /// manager's placeholder project was compared with the selected one.
    #[cfg(feature = "platform")]
    #[tokio::test]
    async fn platform_destroy_by_id_or_group_name_checks_the_platform_project() {
        let ctx = platform_with_manager(PLATFORM_PROJECT).await;
        for name in [PLATFORM_DEPLOYMENT, "fleet/prod"] {
            let args = DestroyArgs {
                token: None,
                name: name.to_string(),
                platform: Some("test".to_string()),
                force: false,
                erase_data: false,
                yes: true,
            };
            let (target, _) = resolve_destroy_target(&args, &ctx, "test", None, None)
                .await
                .unwrap_or_else(|error| panic!("{name} must resolve: {error}"));
            assert_eq!(target.deployment_id, PLATFORM_DEPLOYMENT, "{name}");
            assert_eq!(target.name, "prod", "{name}");
            assert_eq!(target.project_id, PLATFORM_PROJECT, "{name}");
            assert!(
                target.api_key.is_empty(),
                "lookup must not mint a token: {name}"
            );
        }
    }

    #[cfg(feature = "platform")]
    #[tokio::test]
    async fn platform_destroy_rejects_a_deployment_of_another_project() {
        let ctx = platform_with_manager("prj_1111111111111111111111111111").await;
        for force in [true, false] {
            let args = DestroyArgs {
                token: None,
                name: PLATFORM_DEPLOYMENT.to_string(),
                platform: Some("test".to_string()),
                force,
                erase_data: false,
                yes: true,
            };
            let error = resolve_destroy_target(&args, &ctx, "test", None, None)
                .await
                .err()
                .expect("a deployment of another project must be rejected before any mutation");
            assert_eq!(error.code, "VALIDATION_ERROR");
            assert!(
                error.message.contains("belongs to a different project"),
                "{}",
                error.message
            );
        }
    }

    #[tokio::test]
    async fn remote_local_teardown_acquires_with_the_deployment_token() {
        let state = Shared::default();
        let app = Router::new()
            .route("/v1/deployments/{id}", get(get_deployment))
            .route("/v1/sync/acquire", post(acquire))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind manager");
        let manager_url = format!("http://{}", listener.local_addr().expect("manager address"));
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve manager") });

        // Discovery authenticated as the user, as `alien destroy` does with a CLI login.
        let user_http_client =
            crate::auth::client_with_auth_and_workspace("Bearer user-session", "ws-name")
                .expect("user client");
        let manager_ctx = ManagerContext {
            manager_url: manager_url.clone(),
            manager_name: None,
            manager_is_system: None,
            manager_cloud: None,
            client: alien_manager_api::Client::new_with_client(
                &manager_url,
                user_http_client.clone(),
            ),
            http_client: user_http_client,
            auth_token: Some("user-session".to_string()),
            repository_name: None,
            repository_uri: None,
            workspace: Some("ws-name".to_string()),
            other_managers: Vec::new(),
        };
        let tracked = TrackedDeployment {
            name: "test".to_string(),
            deployment_id: "dep_test".to_string(),
            api_key: DEPLOYMENT_TOKEN.to_string(),
            workspace_id: "ws_test".to_string(),
            project_id: "proj_test".to_string(),
        };
        let args = DestroyArgs {
            token: None,
            name: "test".to_string(),
            platform: Some("local".to_string()),
            force: false,
            erase_data: false,
            yes: true,
        };

        destroy_tracked_deployment(
            &args,
            Platform::Local,
            &tracked,
            manager_ctx,
            FixedSteps::new(&["Resolve deployment", "Resolve manager", "Delete resources"]),
        )
        .await
        .expect("destroy should finish once the deployment is gone");

        assert_eq!(
            state.lock().unwrap().acquire_authorizations,
            vec![format!("Bearer {DEPLOYMENT_TOKEN}")]
        );
    }
    #[tokio::test]
    async fn failed_post_acquire_preparation_releases_the_deployment_lease() {
        let state = Shared::default();
        state.lock().unwrap().invalid_after_acquire = true;
        let app = Router::new()
            .route("/v1/deployments/{id}", get(get_deployment))
            .route("/v1/sync/acquire", post(acquire))
            .route("/v1/sync/release", post(release_after_preparation_failure))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind manager");
        let manager_url = format!("http://{}", listener.local_addr().expect("manager address"));
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve manager") });

        // Discovery authenticated as the user, as `alien destroy` does with a CLI login.
        let user_http_client =
            crate::auth::client_with_auth_and_workspace("Bearer user-session", "ws-name")
                .expect("user client");
        let manager_ctx = ManagerContext {
            manager_url: manager_url.clone(),
            manager_name: None,
            manager_is_system: None,
            manager_cloud: None,
            client: alien_manager_api::Client::new_with_client(
                &manager_url,
                user_http_client.clone(),
            ),
            http_client: user_http_client,
            auth_token: Some("user-session".to_string()),
            repository_name: None,
            repository_uri: None,
            workspace: Some("ws-name".to_string()),
            other_managers: Vec::new(),
        };
        let tracked = TrackedDeployment {
            name: "test".to_string(),
            deployment_id: "dep_test".to_string(),
            api_key: DEPLOYMENT_TOKEN.to_string(),
            workspace_id: "ws_test".to_string(),
            project_id: "proj_test".to_string(),
        };
        let args = DestroyArgs {
            token: None,
            name: "test".to_string(),
            platform: Some("local".to_string()),
            force: false,
            erase_data: false,
            yes: true,
        };

        let error = destroy_tracked_deployment(
            &args,
            Platform::Local,
            &tracked,
            manager_ctx,
            FixedSteps::new(&["Resolve deployment", "Resolve manager", "Delete resources"]),
        )
        .await
        .expect_err("invalid state must fail after acquiring");
        assert!(error.to_string().contains("invalid-status"));
        assert_eq!(state.lock().unwrap().release_count, 1);
        assert!(!state.lock().unwrap().deleted);

        assert_eq!(
            state.lock().unwrap().acquire_authorizations,
            vec![format!("Bearer {DEPLOYMENT_TOKEN}")]
        );
    }

    #[cfg(feature = "platform")]
    #[tokio::test]
    async fn destroy_retries_a_failed_setup_teardown_in_setup_teardown() {
        fn teardown_failed_record() -> serde_json::Value {
            let mut record = deployment_record();
            record["status"] = serde_json::json!("teardown-failed");
            record
        }
        async fn get_failed() -> Json<serde_json::Value> {
            Json(teardown_failed_record())
        }
        async fn acquire_failed(headers: HeaderMap) -> Response {
            let authorization = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            if authorization != format!("Bearer {DEPLOYMENT_TOKEN}") {
                return StatusCode::FORBIDDEN.into_response();
            }
            Json(serde_json::json!({
                "deployments": [{ "deployment": teardown_failed_record() }]
            }))
            .into_response()
        }

        let state = Shared::default();
        let app = Router::new()
            .route("/v1/deployments/{id}", get(get_failed))
            .route("/v1/sync/acquire", post(acquire_failed))
            .route("/v1/sync/release", post(release_after_preparation_failure))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind manager");
        let manager_url = format!("http://{}", listener.local_addr().expect("manager address"));
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve manager") });

        let http_client =
            crate::auth::client_with_auth_and_workspace("Bearer user-session", "ws-name")
                .expect("user client");
        let manager_ctx = ManagerContext {
            manager_url: manager_url.clone(),
            manager_name: None,
            manager_is_system: None,
            manager_cloud: None,
            client: alien_manager_api::Client::new_with_client(&manager_url, http_client.clone()),
            http_client,
            auth_token: Some("user-session".to_string()),
            repository_name: None,
            repository_uri: None,
            workspace: Some("ws-name".to_string()),
            other_managers: Vec::new(),
        };
        let tracked = TrackedDeployment {
            name: "test".to_string(),
            deployment_id: "dep_test".to_string(),
            api_key: DEPLOYMENT_TOKEN.to_string(),
            workspace_id: "ws_test".to_string(),
            project_id: "proj_test".to_string(),
        };
        let args = DestroyArgs {
            token: None,
            name: "test".to_string(),
            platform: Some("local".to_string()),
            force: false,
            erase_data: false,
            yes: true,
        };

        // The record carries no stack state, so reaching setup teardown is observable as its
        // own refusal; the runtime loop would instead stop at the failed status.
        let error = destroy_tracked_deployment(
            &args,
            Platform::Local,
            &tracked,
            manager_ctx,
            FixedSteps::new(&["Resolve deployment", "Resolve manager", "Delete resources"]),
        )
        .await
        .expect_err("a record without stack state cannot finish setup teardown");
        assert!(
            format!("{error:?}").contains("Stack state required for setup teardown"),
            "destroy must retry setup teardown, got: {error:?}"
        );
        assert_eq!(state.lock().unwrap().release_count, 1);
    }

    /// `alien destroy` never read the recorded deletion policy: a rerun without `--erase-data`
    /// after a delete that was requested with erase would erase. The acquire now reads the record
    /// under the lock, gives the lock back and refuses; nothing is deleted.
    #[cfg(feature = "platform")]
    #[tokio::test]
    async fn destroy_without_erase_data_refuses_a_delete_recorded_as_erase() {
        refuses_a_rerun_against_the_recorded_policy("erase", false, "requested with data erase")
            .await;
    }

    /// The other direction: `--erase-data` on a delete recorded as retain would erase data the
    /// first request kept.
    #[cfg(feature = "platform")]
    #[tokio::test]
    async fn destroy_with_erase_data_refuses_a_delete_recorded_as_retain() {
        refuses_a_rerun_against_the_recorded_policy("retain", true, "requested with data retained")
            .await;
    }

    #[cfg(feature = "platform")]
    async fn refuses_a_rerun_against_the_recorded_policy(
        policy: &'static str,
        erase_data: bool,
        refusal: &str,
    ) {
        let record = {
            let mut record = deployment_record();
            record["status"] = serde_json::json!("teardown-required");
            record["runtimeMetadata"] = serde_json::json!({"deletionPolicy": policy});
            record
        };
        let on_get = record.clone();
        let on_acquire = record;
        let state = Shared::default();
        let app = Router::new()
            .route(
                "/v1/deployments/{id}",
                get(move || async move { Json(on_get) }),
            )
            .route(
                "/v1/sync/acquire",
                post(move || async move {
                    Json(serde_json::json!({ "deployments": [{ "deployment": on_acquire }] }))
                }),
            )
            .route("/v1/sync/release", post(release_after_preparation_failure))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind manager");
        let manager_url = format!("http://{}", listener.local_addr().expect("manager address"));
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve manager") });

        let http_client =
            crate::auth::client_with_auth_and_workspace("Bearer user-session", "ws-name")
                .expect("user client");
        let manager_ctx = ManagerContext {
            manager_url: manager_url.clone(),
            manager_name: None,
            manager_is_system: None,
            manager_cloud: None,
            client: alien_manager_api::Client::new_with_client(&manager_url, http_client.clone()),
            http_client,
            auth_token: Some("user-session".to_string()),
            repository_name: None,
            repository_uri: None,
            workspace: Some("ws-name".to_string()),
            other_managers: Vec::new(),
        };
        let tracked = TrackedDeployment {
            name: "test".to_string(),
            deployment_id: "dep_test".to_string(),
            api_key: DEPLOYMENT_TOKEN.to_string(),
            workspace_id: "ws_test".to_string(),
            project_id: "proj_test".to_string(),
        };
        let args = DestroyArgs {
            token: None,
            name: "test".to_string(),
            platform: Some("local".to_string()),
            force: false,
            erase_data,
            yes: true,
        };

        let error = destroy_tracked_deployment(
            &args,
            Platform::Local,
            &tracked,
            manager_ctx,
            FixedSteps::new(&["Resolve deployment", "Resolve manager", "Delete resources"]),
        )
        .await
        .expect_err("a changed policy is refused");
        assert!(format!("{error:?}").contains(refusal), "{error:?}");
        assert_eq!(
            state.lock().unwrap().release_count,
            1,
            "the lock is given back"
        );
    }

    #[test]
    fn stored_gcp_region_fills_missing_gcp_region_only() {
        let stored = alien_core::EnvironmentInfo::Gcp(alien_core::GcpEnvironmentInfo {
            project_number: "1".to_string(),
            project_id: "p".to_string(),
            region: "europe-west4".to_string(),
        });
        let env = client_env_with_stored_region(Default::default(), Some(&stored));
        assert_eq!(
            env.get("GCP_REGION").map(String::as_str),
            Some("europe-west4")
        );

        let explicit = [("GCP_REGION".to_string(), "us-east1".to_string())]
            .into_iter()
            .collect();
        let env = client_env_with_stored_region(explicit, Some(&stored));
        assert_eq!(env.get("GCP_REGION").map(String::as_str), Some("us-east1"));

        let env = client_env_with_stored_region(Default::default(), None);
        assert!(!env.contains_key("GCP_REGION"));
    }
}
