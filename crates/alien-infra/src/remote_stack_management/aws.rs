use std::{
    collections::{BTreeMap, HashSet},
    time::Duration,
};
use tracing::{info, warn};

use crate::core::{
    aws_permissions_boundary_for_stack, ResourceControllerContext, ResourcePermissionsHelper,
};
use crate::error::{ErrorData, Result};
use alien_aws_clients::{
    iam::{CreateRoleRequest, CreateRoleTag, IamApi},
    ssm::GetParameterRequest,
};
use alien_core::{
    standard_resource_tags, AwsRemoteStackManagementHeartbeatData, HeartbeatBackend,
    InitialSetupAuthority, KubernetesCluster, Network, NetworkSettings, ObservedHealth, Platform,
    ProviderLifecycleState, RemoteStackManagement, RemoteStackManagementHeartbeatData,
    RemoteStackManagementHeartbeatStatus, RemoteStackManagementOutputs, ResourceHeartbeat,
    ResourceHeartbeatData, ResourceLifecycle, ResourceOutputs, ResourceStatus, Worker,
};
use alien_error::{AlienError, Context, ContextError, IntoAlienError};
use alien_macros::controller;
use alien_permissions::{
    generators::{
        ensure_unique_statement_sids, pack_managed_policy_statements, AwsIamPolicy,
        AwsIamStatement, AwsRuntimePermissionsGenerator, MAX_ATTACHED_MANAGEMENT_POLICIES,
        MAX_MANAGED_POLICY_BYTES,
    },
    AwsNetworkScope, BindingTarget, PermissionContext,
};
use chrono::Utc;

fn permissions_boundary_name(prefix: &str) -> String {
    format!("{prefix}-deployment-management-boundary")
}

/// Generates the AWS IAM role name for RemoteStackManagement.
pub(crate) fn aws_management_role_name(prefix: &str) -> String {
    format!("{}-management", prefix)
}

const LEGACY_INLINE_POLICY_NAME: &str = "alien-management-policy";
const MANAGED_POLICY_BASE_NAME: &str = "deployment-management";
const IAM_POLICY_NAME_MAX_LEN: usize = 128;
/// Stale numbered management policies are looked for at every index below this, even past a
/// missing one. Earlier releases detached and deleted stale policies one at a time, so an
/// interrupted cleanup there can leave a gap with a detached policy above it. None of those
/// releases created more than 22 numbered policies, and this code creates at most
/// [`MAX_ATTACHED_MANAGEMENT_POLICIES`].
const NUMBERED_POLICY_SCAN_END: usize = 32;

#[controller]
pub struct AwsRemoteStackManagementController {
    /// The ARN of the created IAM role.
    pub(crate) role_arn: Option<String>,
    /// The name of the created IAM role.
    pub(crate) role_name: Option<String>,
    /// Setup-owned permissions boundary, absent on older deployments.
    #[serde(
        default,
        alias = "awsPermissionsBoundaryArn",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) permissions_boundary_arn: Option<String>,
    /// Installed policy approved by setup, retained for release compatibility checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) permissions_boundary_document: Option<serde_json::Value>,
    /// Whether management permissions have been applied
    pub(crate) management_permissions_applied: bool,
    /// Revision of the management permissions last applied. Missing on
    /// controllers from before revisions were recorded.
    #[serde(default)]
    pub(crate) management_permissions_revision: Option<String>,
    /// A digest of each management permission set's body, by set id, as of the recorded
    /// revision. Lets setup drift name the sets whose content changed under an unchanged id.
    /// Absent on installs from before it was recorded.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) management_permission_set_digests: BTreeMap<String, String>,
    /// Reads of the install's signing settings in a row that AWS could not answer. Named so a
    /// user's retry of a failed step starts counting again.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) wait_for_signing_read_iterations: u32,
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

#[controller]
impl AwsRemoteStackManagementController {
    // ─────────────── CREATE FLOW ──────────────────────────────

    #[flow_entry(Create)]
    #[handler(
        state = CreatingRole,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn creating_role(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let config = ctx.desired_resource_config::<RemoteStackManagement>()?;
        let aws_config = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_iam_client(aws_config).await?;

        let role_name = aws_management_role_name(ctx.resource_prefix);

        // Get management role ARN from stack settings (required for cross-account management)
        let aws_management = ctx.get_aws_management_config()?
            .ok_or_else(|| AlienError::new(ErrorData::InfrastructureError {
                message: "AWS management configuration is required for RemoteStackManagement. Please configure management settings in your stack.".to_string(),
                operation: Some("create_cross_account_role".to_string()),
                resource_id: Some(config.id.clone()),
            }))?;
        let managing_role_arn = &aws_management.managing_role_arn;

        // Fail before the first IAM write if the grant can't fit the role.
        self.planned_management_policy_documents(ctx, &role_name)?;

        let assume_role_policy = Self::generate_cross_account_trust_policy(managing_role_arn);

        info!(
            role_name = %role_name,
            managing_role_arn = %managing_role_arn,
            "Creating cross-account management IAM role"
        );

        let role_request = CreateRoleRequest::builder()
            .role_name(role_name.clone())
            .assume_role_policy_document(assume_role_policy)
            .description(match ctx.deployment_name_for_metadata() {
                Some(deployment_name) => format!(
                    "Cross-account management IAM role for {deployment_name}. Resource prefix: {}.",
                    ctx.resource_prefix
                ),
                None => format!(
                    "Cross-account management IAM role. Resource prefix: {}.",
                    ctx.resource_prefix
                ),
            })
            .tags(
                standard_resource_tags(ctx.resource_prefix, &config.id)
                    .into_iter()
                    .map(|(key, value)| CreateRoleTag { key, value })
                    .collect(),
            )
            .build();

        let created_role =
            client
                .create_role(role_request)
                .await
                .context(ErrorData::CloudPlatformError {
                    message: format!(
                        "Failed to create cross-account management IAM role '{}'",
                        role_name
                    ),
                    resource_id: Some(config.id.clone()),
                })?;

        let role_arn = created_role.create_role_result.role.arn;

        info!(
            role_name = %role_name,
            role_arn = %role_arn,
            "Cross-account management IAM role created successfully"
        );

        self.role_name = Some(role_name);
        self.role_arn = Some(role_arn);

        Ok(HandlerAction::Continue {
            state: ApplyingManagementPermissions,
            suggested_delay: None,
        })
    }

    #[handler(
        state = ApplyingManagementPermissions,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn applying_management_permissions(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        if !refuse_a_config_without_the_installs_signing(
            ctx,
            &mut self.wait_for_signing_read_iterations,
        )
        .await?
        {
            return Ok(HandlerAction::Continue {
                state: ApplyingManagementPermissions,
                suggested_delay: Some(SIGNING_READ_RETRY_DELAY),
            });
        }
        let role_name = self.role_name.clone().unwrap();
        let policy_documents = self.planned_management_policy_documents(ctx, &role_name)?;
        self.install_permissions_boundary(ctx).await?;
        let aws_config = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_iam_client(aws_config).await?;
        let role_name = &role_name;

        info!(
            role_name = %role_name,
            "Applying management permission sets to cross-account IAM role"
        );

        // Never empty: the grant always lets the role read itself.
        self.apply_management_policy_documents(ctx, client.as_ref(), role_name, &policy_documents)
            .await?;
        info!(
            role_name = %role_name,
            "Management permissions applied successfully"
        );

        self.management_permissions_applied = true;
        self.management_permissions_revision = super::management_permissions_revision(ctx)?;
        self.management_permission_set_digests =
            super::management_permission_set_digests(ctx.desired_stack)?;

        Ok(HandlerAction::Continue {
            state: Ready,
            suggested_delay: None,
        })
    }

    // ─────────────── READY STATE ──────────────────────────────

    #[handler(state = Ready, on_failure = RefreshFailed, status = ResourceStatus::Running)]
    async fn ready(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<HandlerAction> {
        let aws_config = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_iam_client(aws_config).await?;
        let role_name = self.role_name.as_ref().unwrap();

        // Heartbeat check: verify role still exists
        let role = client
            .get_role(role_name)
            .await
            .context(ErrorData::CloudPlatformError {
                message: "Failed to get cross-account management IAM role during heartbeat check"
                    .to_string(),
                resource_id: Some(
                    ctx.desired_resource_config::<RemoteStackManagement>()?
                        .id
                        .clone(),
                ),
            })?;

        // Check if role ARN matches what we expect
        if let Some(expected_arn) = &self.role_arn {
            if role.get_role_result.role.arn != *expected_arn {
                return Err(AlienError::new(ErrorData::ResourceDrift {
                    resource_id: ctx
                        .desired_resource_config::<RemoteStackManagement>()?
                        .id
                        .clone(),
                    message: format!(
                        "Role ARN changed from {} to {}",
                        expected_arn, role.get_role_result.role.arn
                    ),
                }));
            }
        }

        emit_aws_remote_stack_management_heartbeat(ctx, self)?;

        Ok(HandlerAction::Continue {
            state: Ready,
            suggested_delay: Some(Duration::from_secs(30)), // Check again in 30 seconds
        })
    }

    // ─────────────── UPDATE FLOW ──────────────────────────────

    #[flow_entry(Update, from = [Ready, RefreshFailed])]
    #[handler(
        state = UpdateStart,
        on_failure = UpdateFailed,
        status = ResourceStatus::Updating,
    )]
    async fn update_start(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<HandlerAction> {
        // Outside a setup run this role may not write its own policies, attachments or
        // boundary: the update makes no cloud call and keeps the recorded permissions
        // revision and boundary as setup left them. The next setup run still sees any
        // difference (`needs_update`) and applies it.
        if !ctx.deployment_config.setup_run {
            info!("Management permissions are setup-owned; leaving them as setup made them");
            return Ok(HandlerAction::Continue {
                state: Ready,
                suggested_delay: None,
            });
        }
        if !refuse_a_config_without_the_installs_signing(
            ctx,
            &mut self.wait_for_signing_read_iterations,
        )
        .await?
        {
            return Ok(HandlerAction::Continue {
                state: UpdateStart,
                suggested_delay: Some(SIGNING_READ_RETRY_DELAY),
            });
        }
        let role_name = self.role_name.clone().unwrap();
        let policy_documents = self.planned_management_policy_documents(ctx, &role_name)?;
        self.install_permissions_boundary(ctx).await?;
        let aws_config = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_iam_client(aws_config).await?;
        let role_name = &role_name;

        info!(
            role_name = %role_name,
            "Updating cross-account management IAM role policies"
        );

        // Never empty: the grant always lets the role read itself.
        self.apply_management_policy_documents(ctx, client.as_ref(), role_name, &policy_documents)
            .await?;

        info!(
            role_name = %role_name,
            "Cross-account management IAM role policies updated successfully"
        );
        self.management_permissions_revision = super::management_permissions_revision(ctx)?;
        self.management_permission_set_digests =
            super::management_permission_set_digests(ctx.desired_stack)?;

        Ok(HandlerAction::Continue {
            state: Ready,
            suggested_delay: None,
        })
    }

    // ─────────────── DELETE FLOW ──────────────────────────────

    #[flow_entry(Delete)]
    #[handler(
        state = DeleteStart,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn delete_start(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<HandlerAction> {
        let role_name = match &self.role_name {
            Some(name) => name,
            None => {
                // A boundary may remain after an interrupted cleanup.
                return Ok(HandlerAction::Continue {
                    state: DeletingPermissionsBoundary,
                    suggested_delay: None,
                });
            }
        };

        let aws_config = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_iam_client(aws_config).await?;

        info!(
            role_name = %role_name,
            "Starting comprehensive policy cleanup before management role deletion"
        );

        // Step 1: List and detach all managed (attached) policies
        match client.list_attached_role_policies(role_name).await {
            Ok(response) => {
                if let Some(attached_policies) = response
                    .list_attached_role_policies_result
                    .attached_policies
                {
                    for policy in &attached_policies.member {
                        info!(
                            role_name = %role_name,
                            policy_arn = %policy.policy_arn,
                            "Detaching managed policy from management role"
                        );
                        let detach_result = client
                            .detach_role_policy(role_name, &policy.policy_arn)
                            .await;
                        match detach_result {
                            Ok(_) => {}
                            Err(e) => {
                                if let Some(
                                    alien_client_core::ErrorData::RemoteResourceNotFound { .. },
                                ) = &e.error
                                {
                                    warn!(role_name = %role_name, policy_arn = %policy.policy_arn, "Managed policy already detached");
                                } else {
                                    return Err(e.context(ErrorData::CloudPlatformError {
                                        message: format!(
                                            "Failed to detach managed policy '{}' from management role",
                                            policy.policy_arn
                                        ),
                                        resource_id: Some("remote-stack-management".to_string()),
                                    }).into());
                                }
                            }
                        }

                        if self.is_owned_management_policy_name(
                            ctx.resource_prefix,
                            &policy.policy_name,
                        ) {
                            self.delete_owned_policy(client.as_ref(), &policy.policy_arn)
                                .await?;
                        }
                    }
                }
            }
            Err(e) => {
                if let Some(alien_client_core::ErrorData::RemoteResourceNotFound { .. }) = &e.error
                {
                    warn!(role_name = %role_name, "Management role not found when listing attached policies");
                } else {
                    return Err(e
                        .context(ErrorData::CloudPlatformError {
                            message: "Failed to list attached policies on management role"
                                .to_string(),
                            resource_id: Some("remote-stack-management".to_string()),
                        })
                        .into());
                }
            }
        }

        // Numbered policies an interrupted setup or update created or detached are no longer
        // attached, so the role's list above doesn't show them.
        self.delete_stale_management_policies(ctx, client.as_ref(), 0)
            .await?;

        // Step 2: List and delete all inline policies
        match client.list_role_policies(role_name).await {
            Ok(response) => {
                if let Some(policy_names) = response.list_role_policies_result.policy_names {
                    for policy_name in &policy_names.member {
                        info!(
                            role_name = %role_name,
                            policy_name = %policy_name,
                            "Deleting inline policy from management role"
                        );
                        match client.delete_role_policy(role_name, policy_name).await {
                            Ok(_) => {}
                            Err(e) => {
                                if let Some(
                                    alien_client_core::ErrorData::RemoteResourceNotFound { .. },
                                ) = &e.error
                                {
                                    warn!(role_name = %role_name, policy_name = %policy_name, "Inline policy already deleted");
                                } else {
                                    return Err(e.context(ErrorData::CloudPlatformError {
                                        message: format!(
                                            "Failed to delete inline policy '{}' from management role",
                                            policy_name
                                        ),
                                        resource_id: Some("remote-stack-management".to_string()),
                                    }).into());
                                }
                            }
                        }
                    }
                }
            }
            Err(e) => {
                if let Some(alien_client_core::ErrorData::RemoteResourceNotFound { .. }) = &e.error
                {
                    warn!(role_name = %role_name, "Management role not found when listing inline policies");
                } else {
                    return Err(e
                        .context(ErrorData::CloudPlatformError {
                            message: "Failed to list inline policies on management role"
                                .to_string(),
                            resource_id: Some("remote-stack-management".to_string()),
                        })
                        .into());
                }
            }
        }

        info!(
            role_name = %role_name,
            "Policy cleanup completed, proceeding to management role deletion"
        );

        Ok(HandlerAction::Continue {
            state: DeletingRole,
            suggested_delay: None,
        })
    }

    #[handler(
        state = DeletingRole,
        on_failure = DeleteFailed,
        status = ResourceStatus::Deleting,
    )]
    async fn deleting_role(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let role_name = self.role_name.as_ref().unwrap();
        let aws_config = ctx.get_aws_config()?;
        let client = ctx.service_provider.get_aws_iam_client(aws_config).await?;

        info!(
            role_name = %role_name,
            "Deleting cross-account management IAM role"
        );

        match client.delete_role(role_name).await {
            Ok(_) => {
                info!(
                    role_name = %role_name,
                    "Cross-account management IAM role deleted successfully"
                );
            }
            Err(e) => {
                // Check if it's a resource not found error (role doesn't exist)
                if let Some(alien_client_core::ErrorData::RemoteResourceNotFound { .. }) = &e.error
                {
                    warn!(role_name = %role_name, "Cross-account management IAM role already deleted");
                } else {
                    return Err(e
                        .context(ErrorData::CloudPlatformError {
                            message: "Failed to delete cross-account management IAM role"
                                .to_string(),
                            resource_id: Some(
                                ctx.desired_resource_config::<RemoteStackManagement>()?
                                    .id
                                    .clone(),
                            ),
                        })
                        .into());
                }
            }
        }

        self.role_name = None;
        self.role_arn = None;
        self.management_permissions_applied = false;

        Ok(HandlerAction::Continue {
            state: DeletingPermissionsBoundary,
            suggested_delay: None,
        })
    }

    #[handler(state = DeletingPermissionsBoundary, on_failure = DeleteFailed, status = ResourceStatus::Deleting)]
    async fn deleting_permissions_boundary(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        if let Some(arn) = &self.permissions_boundary_arn {
            let client = ctx
                .service_provider
                .get_aws_iam_client(ctx.get_aws_config()?)
                .await?;
            let description = permissions_boundary_description(ctx.resource_prefix);
            match created_by_setup(client.as_ref(), arn, &description).await? {
                Some(true) => self.delete_owned_policy(client.as_ref(), arn).await?,
                Some(false) => warn!(
                    policy_arn = %arn,
                    "Not deleting permissions boundary: the policy with its name was not created by this setup"
                ),
                None => {}
            }
            self.permissions_boundary_arn = None;
            self.permissions_boundary_document = None;
        }
        Ok(HandlerAction::Continue {
            state: Deleted,
            suggested_delay: None,
        })
    }

    // ─────────────── TERMINAL STATES ──────────────────────────

    terminal_state!(
        state = CreateFailed,
        status = ResourceStatus::ProvisionFailed
    );
    terminal_state!(state = UpdateFailed, status = ResourceStatus::UpdateFailed);
    terminal_state!(state = DeleteFailed, status = ResourceStatus::DeleteFailed);
    terminal_state!(state = Deleted, status = ResourceStatus::Deleted);
    terminal_state!(
        state = RefreshFailed,
        status = ResourceStatus::RefreshFailed
    );

    fn needs_update(&self, ctx: &ResourceControllerContext<'_>) -> Result<bool> {
        if ctx.initial_setup_authority == InitialSetupAuthority::DirectSetup
            && ctx.deployment_config.setup_run
        {
            let required = self.required_permissions_boundary(ctx)?;
            if self.permissions_boundary_arn.is_none()
                || self.permissions_boundary_document.as_ref() != Some(&required)
            {
                return Ok(true);
            }
        }
        super::management_permissions_need_refresh(
            ctx,
            self.management_permissions_revision.as_deref(),
        )
    }

    fn build_outputs(&self) -> Option<ResourceOutputs> {
        if let (Some(role_arn), Some(_role_name)) = (&self.role_arn, &self.role_name) {
            Some(ResourceOutputs::new(RemoteStackManagementOutputs {
                management_resource_id: role_arn.clone(),
                access_configuration: role_arn.clone(),
                legacy_remote_bindings_access: None,
            }))
        } else {
            None
        }
    }
}

fn emit_aws_remote_stack_management_heartbeat(
    ctx: &ResourceControllerContext<'_>,
    controller: &AwsRemoteStackManagementController,
) -> Result<()> {
    let config = ctx.desired_resource_config::<RemoteStackManagement>()?;

    ctx.emit_heartbeat(ResourceHeartbeat {
        deployment_id: None,
        resource_id: config.id.clone(),
        resource_type: RemoteStackManagement::RESOURCE_TYPE,
        controller_platform: Platform::Aws,
        backend: HeartbeatBackend::Aws,
        observed_at: Utc::now(),
        data: ResourceHeartbeatData::RemoteStackManagement(
            RemoteStackManagementHeartbeatData::AwsIamRole(AwsRemoteStackManagementHeartbeatData {
                status: RemoteStackManagementHeartbeatStatus {
                    health: ObservedHealth::Healthy,
                    lifecycle: ProviderLifecycleState::Running,
                    message: controller.role_name.as_ref().map(|role_name| {
                        format!("AWS management role '{}' is reachable", role_name)
                    }),
                    stale: false,
                    partial: false,
                    collection_issues: vec![],
                },
                role_name: controller.role_name.clone(),
                role_arn: controller.role_arn.clone(),
                management_permissions_applied: controller.management_permissions_applied,
            }),
        ),
        raw: vec![],
    });

    Ok(())
}

/// The stack's network, for the management policy: the VPC and subnet IDs once they are known
/// (the installer named them, or the network has been created), the stack's tags for a network
/// the Alien network controller has not finished creating, and nothing for the account's default
/// VPC before it is discovered, which keeps the account-wide reach.
///
/// IDs come from the network controller only once the network has finished creating: during the
/// first create its subnet list can be partial (the VPC exists before its subnets, sandbox
/// gateway subnets come last), and a policy pinned to part of the network would deny the rest of
/// it. After that the lists are always whole: an update replaces an existing VPC's subnets in
/// one step when it starts, and records sandbox gateway subnets in one step when they all exist,
/// keeping the previous ones until then. So an updating, failed-update or failed-refresh network
/// still names its subnets.
pub(crate) fn aws_network_scope(ctx: &ResourceControllerContext<'_>) -> Option<AwsNetworkScope> {
    aws_network_scope_of(ctx.desired_stack, ctx.state)
}

/// [`aws_network_scope`] from the stack and state alone, so setup drift can be judged without a
/// controller context.
pub(crate) fn aws_network_scope_of(
    desired_stack: &alien_core::Stack,
    state: &alien_core::StackState,
) -> Option<AwsNetworkScope> {
    use crate::core::state_utils::StackResourceStateExt;

    let (network_id, network) = desired_stack
        .resources
        .iter()
        .find_map(|(id, entry)| entry.config.downcast_ref::<Network>().map(|n| (id, n)))?;
    let controller = state
        .resources
        .get(network_id)
        .filter(|state| {
            matches!(
                state.status,
                ResourceStatus::Running
                    | ResourceStatus::Updating
                    | ResourceStatus::UpdateFailed
                    | ResourceStatus::RefreshFailed
            )
        })
        .and_then(|state| {
            state
                .get_internal_controller_typed::<crate::network::AwsNetworkController>()
                .ok()
        });
    // Sandbox gateway subnets hold the internal load balancers that link sandboxes to
    // containers.
    let gateway_subnet_ids = || {
        controller
            .as_ref()
            .and_then(|controller| controller.sandbox_network.as_ref())
            .map(|sandbox| sandbox.gateway_subnet_ids.clone())
            .unwrap_or_default()
    };
    match &network.settings {
        NetworkSettings::ByoVpcAws {
            vpc_id,
            public_subnet_ids,
            private_subnet_ids,
            ..
        } => Some(AwsNetworkScope::Vpc {
            vpc_id: vpc_id.clone(),
            subnet_ids: [
                public_subnet_ids.clone(),
                private_subnet_ids.clone(),
                gateway_subnet_ids(),
            ]
            .concat(),
        }),
        NetworkSettings::Create { .. } | NetworkSettings::UseDefault => {
            match controller.as_ref().and_then(|c| c.vpc_id.clone()) {
                Some(vpc_id) => {
                    let controller = controller.as_ref().expect("checked");
                    Some(AwsNetworkScope::Vpc {
                        vpc_id,
                        subnet_ids: [
                            controller.public_subnet_ids.clone(),
                            controller.private_subnet_ids.clone(),
                            gateway_subnet_ids(),
                        ]
                        .concat(),
                    })
                }
                None if matches!(network.settings, NetworkSettings::Create { .. }) => {
                    Some(AwsNetworkScope::StackTagged)
                }
                None => None,
            }
        }
        NetworkSettings::ByoVpcGcp { .. } | NetworkSettings::ByoVnetAzure { .. } => None,
    }
}

/// The permissions boundary document setup installs, from a permission context that carries the
/// install's account, region, prefix and managing account. Setup and the drift check both call
/// this, so they cannot disagree about what "the boundary this binary installs" is.
pub(crate) fn desired_permissions_boundary(
    stack: &alien_core::Stack,
    state: &alien_core::StackState,
    mut context: PermissionContext,
    account_id: &str,
) -> Result<serde_json::Value> {
    context.aws_permissions_boundary_arn = Some(format!(
        "arn:aws:iam::{account_id}:policy/{}",
        permissions_boundary_name(&state.resource_prefix)
    ));
    // The boundary is a ceiling and management checks it without the stack's network
    // (`validate_installed_aws_permissions_boundary`); the network narrows the role's own
    // policies only.
    context.aws_network = None;
    aws_permissions_boundary_for_stack(stack, state, &context)
}

// Separate impl block for helper methods
impl AwsRemoteStackManagementController {
    /// Generate trust policy for cross-account access with specific role restriction
    fn generate_cross_account_trust_policy(managing_role_arn: &str) -> String {
        format!(
            r#"{{
                "Version": "2012-10-17",
                "Statement": [
                    {{
                        "Sid": "AllowOnlySpecificSourceRole",
                        "Effect": "Allow",
                        "Principal": {{
                            "AWS": "{}"
                        }},
                        "Action": "sts:AssumeRole",
                        "Condition": {{
                            "StringEquals": {{
                                "aws:PrincipalArn": "{}"
                            }}
                        }}
                    }}
                ]
            }}"#,
            managing_role_arn, managing_role_arn
        )
    }

    fn permission_context(&self, ctx: &ResourceControllerContext<'_>) -> Result<PermissionContext> {
        let aws_config = ctx.get_aws_config()?;
        let mut permission_context = PermissionContext::new()
            .with_stack_prefix(ctx.resource_prefix.to_string())
            .with_aws_region(aws_config.region.clone())
            .with_aws_account_id(aws_config.account_id.clone());

        permission_context.aws_permissions_boundary_arn = self.permissions_boundary_arn.clone();
        permission_context = permission_context.with_signing(&ctx.deployment_config.stack_settings);
        permission_context.aws_network = aws_network_scope(ctx);

        // Add managing role ARN from stack settings for cross-account access (required)
        let aws_management = ctx.get_aws_management_config()?
            .ok_or_else(|| AlienError::new(ErrorData::InfrastructureError {
                message: "AWS management configuration is required for RemoteStackManagement permissions. Please configure management settings in your stack.".to_string(),
                operation: Some("apply_management_permissions".to_string()),
                resource_id: Some("management".to_string()),
            }))?;
        permission_context =
            permission_context.with_managing_role_arn(aws_management.managing_role_arn.clone());

        // Extract and set managing account ID from role ARN
        if let Some(managing_account_id) =
            alien_permissions::PermissionContext::extract_account_id_from_role_arn(
                &aws_management.managing_role_arn,
            )
        {
            permission_context = permission_context.with_managing_account_id(managing_account_id);
        }

        Ok(permission_context)
    }

    fn required_permissions_boundary(
        &self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<serde_json::Value> {
        let context = self.permission_context(ctx)?;
        let account_id = ctx.get_aws_config()?.account_id.clone();
        desired_permissions_boundary(ctx.desired_stack, ctx.state, context, &account_id)
    }

    async fn install_permissions_boundary(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<()> {
        if ctx.initial_setup_authority != InitialSetupAuthority::DirectSetup {
            return Err(AlienError::new(ErrorData::SetupRerunRequired {
                resource_id: ctx.desired_config.id().to_string(),
                message: "Only direct setup may install the AWS permissions boundary".to_string(),
            }));
        }
        let document = self.required_permissions_boundary(ctx)?;
        if self.permissions_boundary_arn.is_some()
            && self.permissions_boundary_document.as_ref() == Some(&document)
        {
            return Ok(());
        }
        let aws = ctx.get_aws_config()?;
        let name = permissions_boundary_name(ctx.resource_prefix);
        let arn = self.management_policy_arn(&aws.account_id, &name);
        let serialized = serde_json::to_string(&document)
            .into_alien_error()
            .context(ErrorData::InfrastructureError {
                message: "Cannot serialize AWS permissions boundary".to_string(),
                operation: Some("install_permissions_boundary".to_string()),
                resource_id: Some(ctx.desired_config.id().to_string()),
            })?;
        let client = ctx.service_provider.get_aws_iam_client(aws).await?;
        self.write_permissions_boundary(
            client.as_ref(),
            &name,
            &arn,
            &serialized,
            &permissions_boundary_description(ctx.resource_prefix),
            ctx.desired_config.id(),
        )
        .await?;
        // Record the accepted document before any management-policy write can fail.
        self.permissions_boundary_document = Some(document);
        Ok(())
    }

    async fn write_permissions_boundary(
        &mut self,
        client: &dyn IamApi,
        name: &str,
        arn: &str,
        document: &str,
        description: &str,
        resource_id: &str,
    ) -> Result<()> {
        let not_owned = || {
            AlienError::new(ErrorData::ExistingCloudResourceNotOwned {
                resource_id: resource_id.to_string(),
                object: format!("IAM policy '{arn}'"),
            })
        };
        // Keep the cleanup target even if AWS accepts the request but its response is lost.
        let recorded = self.permissions_boundary_arn.replace(arn.to_string());
        match client
            .create_policy(name, document, None, Some(description.to_string()))
            .await
        {
            Ok(_) => Ok(()),
            // Only a policy this deployment recorded and created is replaced. The recorded ARN
            // alone does not show that the create landed: another policy may have taken the
            // name after a failed attempt.
            Err(error) if is_remote_conflict(&error) && recorded.as_deref() == Some(arn) => {
                match created_by_setup(client, arn, description).await? {
                    Some(true) => {
                        self.create_default_policy_version(client, arn, document)
                            .await
                    }
                    Some(false) => {
                        self.permissions_boundary_arn = None;
                        Err(not_owned())
                    }
                    // IAM just said the name exists, so a read that cannot find it is either
                    // lagging behind the create or racing a delete. Both pass, and the next
                    // attempt creates the policy or reads it.
                    None => Err(AlienError::new(ErrorData::InfrastructureError {
                        message: format!(
                            "Permissions boundary '{arn}' exists but could not be read yet"
                        ),
                        operation: Some("install_permissions_boundary".to_string()),
                        resource_id: Some(resource_id.to_string()),
                    })),
                }
            }
            Err(error) if is_remote_conflict(&error) => {
                self.permissions_boundary_arn = recorded;
                Err(not_owned())
            }
            Err(error) => Err(error
                .context(ErrorData::CloudPlatformError {
                    message: format!("Failed to install permissions boundary '{arn}'"),
                    resource_id: Some(resource_id.to_string()),
                })
                .into()),
        }
    }

    /// The management policy documents this role will hold once its boundary is installed,
    /// computed before any IAM write so a grant that can't fit fails without a half-built role.
    fn planned_management_policy_documents(
        &self,
        ctx: &ResourceControllerContext<'_>,
        role_name: &str,
    ) -> Result<Vec<String>> {
        let aws = ctx.get_aws_config()?;
        let boundary_arn = self.management_policy_arn(
            &aws.account_id,
            &permissions_boundary_name(ctx.resource_prefix),
        );
        let statements = self.management_policy_statements(ctx, role_name, &boundary_arn)?;
        let resource_id = &ctx.desired_resource_config::<RemoteStackManagement>()?.id;
        self.chunk_management_policy_documents(resource_id, statements)
    }

    /// The IAM statements the management role gets from the stack's management profile, for
    /// the role `role_name` under the boundary `boundary_arn`, before they're packed.
    fn management_policy_statements(
        &self,
        ctx: &ResourceControllerContext<'_>,
        role_name: &str,
        boundary_arn: &str,
    ) -> Result<Vec<AwsIamStatement>> {
        // Get the management permission profile from the stack
        // The stack processor should have processed the management permissions
        let management_permissions = ctx.desired_stack.management();
        let management_profile = management_permissions.profile()
            .ok_or_else(|| AlienError::new(ErrorData::InfrastructureError {
                message: "Management permissions not configured or set to Auto. Management permissions must be explicitly configured for remote stack management.".to_string(),
                operation: Some("generate_management_policy_document".to_string()),
                resource_id: Some("management".to_string()),
            }))?;

        let mut permission_context = self.permission_context(ctx)?;
        permission_context.aws_permissions_boundary_arn = Some(boundary_arn.to_string());

        // Include all permission sets from the management profile in the stack-level
        // management policies. Generate each permission set independently so IAM
        // statement effects and conditions remain intact.
        let generator = AwsRuntimePermissionsGenerator::new();
        let mut all_statements = Vec::new();
        // Unfiltered, the first update re-grants the reach the package withheld; see
        // `alien_permissions::management_identity_global_refs`.
        let global_refs = alien_permissions::management_identity_global_refs(
            ctx.desired_stack.resources.values(),
            management_profile,
        );
        for permission_set_ref in global_refs {
            let permission_set = super::resolve_management_permission_set(
                ctx.desired_stack,
                permission_set_ref,
                "management",
            )?;
            if permission_set.platforms.aws.is_none() {
                continue;
            }

            let policy = generator
                .generate_policy(&permission_set, BindingTarget::Stack, &permission_context)
                .context(ErrorData::InfrastructureError {
                    message: format!(
                        "Failed to generate IAM policy for management permission set '{}'",
                        permission_set.id
                    ),
                    operation: Some("generate_management_policy_document".to_string()),
                    resource_id: Some("management".to_string()),
                })?;
            all_statements.extend(policy.statement);
        }

        self.append_resource_scoped_management_statements(
            ctx,
            management_profile,
            &permission_context,
            &generator,
            &mut all_statements,
        )?;

        // The management role always needs to read itself during heartbeat.
        all_statements.push(AwsIamStatement {
            sid: "ReadOwnManagementRole".to_string(),
            effect: "Allow".to_string(),
            action: vec!["iam:GetRole".to_string()],
            resource: vec![format!(
                "arn:aws:iam::{}:role/{}",
                ctx.get_aws_config()?.account_id,
                role_name
            )],
            not_resource: Vec::new(),
            condition: None,
        });

        ensure_unique_statement_sids(&mut all_statements);
        Ok(all_statements)
    }

    fn append_resource_scoped_management_statements(
        &self,
        ctx: &ResourceControllerContext<'_>,
        management_profile: &alien_core::permissions::PermissionProfile,
        base_permission_context: &PermissionContext,
        generator: &AwsRuntimePermissionsGenerator,
        all_statements: &mut Vec<AwsIamStatement>,
    ) -> Result<()> {
        let mut seen = HashSet::new();
        for (resource_id, permission_set_refs) in management_profile
            .0
            .iter()
            .filter(|(scope, _)| *scope != "*")
        {
            let Some(resource_entry) = ctx.desired_stack.resources.get(resource_id) else {
                continue;
            };
            if resource_entry.lifecycle != ResourceLifecycle::Live {
                continue;
            }
            let permission_context = Self::resource_scoped_management_permission_context(
                ctx,
                base_permission_context,
                resource_id,
                resource_entry,
            )?;

            for permission_set_ref in permission_set_refs {
                if !seen.insert((resource_id.clone(), permission_set_ref.id().to_string())) {
                    continue;
                }
                if permission_set_ref.id().ends_with("/provision") {
                    continue;
                }
                let permission_set = super::resolve_management_permission_set(
                    ctx.desired_stack,
                    permission_set_ref,
                    &resource_id,
                )?;
                if permission_set.platforms.aws.is_none() {
                    continue;
                }

                let policy = generator
                    .generate_policy(&permission_set, BindingTarget::Resource, &permission_context)
                    .context(ErrorData::InfrastructureError {
                        message: format!(
                            "Failed to generate resource-scoped IAM policy for management permission set '{}'",
                            permission_set.id
                        ),
                        operation: Some("generate_management_policy_document".to_string()),
                        resource_id: Some(resource_id.clone()),
                    })?;
                all_statements.extend(policy.statement);
            }
        }

        Ok(())
    }

    fn resource_scoped_management_permission_context(
        ctx: &ResourceControllerContext<'_>,
        base_permission_context: &PermissionContext,
        resource_id: &str,
        resource_entry: &alien_core::ResourceEntry,
    ) -> Result<PermissionContext> {
        if let Some(cluster) = resource_entry.config.downcast_ref::<KubernetesCluster>() {
            return ResourcePermissionsHelper::aws_kubernetes_cluster_permission_context(
                ctx, cluster,
            )
            .map(|mut context| {
                // This setup step may have installed the boundary since ctx.state was read.
                context.aws_permissions_boundary_arn =
                    base_permission_context.aws_permissions_boundary_arn.clone();
                context.with_resource_id(resource_id.to_string())
            });
        }

        let mut context = base_permission_context
            .clone()
            .with_resource_id(resource_id.to_string());
        context.resource_name = None;

        if resource_entry.config.downcast_ref::<Worker>().is_some() {
            return Ok(
                context.with_resource_name(format!("{}-{}", ctx.resource_prefix, resource_id))
            );
        }

        Ok(context)
    }

    /// Packs the statements with the shared packer (see [`pack_managed_policy_statements`])
    /// into compact JSON documents for `-0`, `-1`, ...
    ///
    /// An update rewrites these policies one at a time, from `-0` up, and a statement that
    /// moves to another policy is missing from the role until that policy is written. So:
    /// - every `Deny` statement goes into `-0`, which holds nothing else and is written first:
    ///   the role is never without them, whatever layout it had before;
    /// - statements are ordered by Sid and content before packing, so where each one lands
    ///   doesn't depend on the order the permission sets were generated in.
    ///
    /// Refuses a grant that needs more than [`MAX_ATTACHED_MANAGEMENT_POLICIES`] policies:
    /// AWS attaches at most 20 managed policies to a role by default, and a retry can't
    /// change that.
    fn chunk_management_policy_documents(
        &self,
        resource_id: &str,
        statements: Vec<AwsIamStatement>,
    ) -> Result<Vec<String>> {
        let mut keyed = Vec::with_capacity(statements.len());
        for statement in statements {
            let content = serde_json::to_string(&statement)
                .into_alien_error()
                .context(ErrorData::InfrastructureError {
                    message: format!("Failed to serialize IAM statement '{}'", statement.sid),
                    operation: Some("chunk_management_policy_documents".to_string()),
                    resource_id: Some(resource_id.to_string()),
                })?;
            keyed.push((statement.sid.clone(), content, statement));
        }
        keyed.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        let (denies, allows): (Vec<_>, Vec<_>) = keyed
            .into_iter()
            .map(|(_, _, statement)| statement)
            .partition(|statement| statement.effect == "Deny");

        let pack = |statements: Vec<AwsIamStatement>| {
            pack_managed_policy_statements(
                statements,
                MAX_MANAGED_POLICY_BYTES,
                |statements: &[AwsIamStatement]| self.management_policy_document_size(statements),
            )
        };
        let deny_chunks = pack(denies)?;
        if deny_chunks.len() > 1 {
            // Not retryable: the grant is the same on every attempt.
            return Err(AlienError::new(ErrorData::ResourceConfigInvalid {
                message: format!(
                    "The management grant's Deny statements need {} managed policies; they must fit in one, so an update never leaves the role without them",
                    deny_chunks.len()
                ),
                resource_id: Some(resource_id.to_string()),
            }));
        }
        let chunks: Vec<Vec<AwsIamStatement>> =
            deny_chunks.into_iter().chain(pack(allows)?).collect();

        for chunk in &chunks {
            if let [statement] = chunk.as_slice() {
                if self.management_policy_document_size(chunk)? > MAX_MANAGED_POLICY_BYTES {
                    return Err(AlienError::new(ErrorData::ResourceConfigInvalid {
                        message: format!(
                            "AWS IAM statement '{}' is too large for a managed policy",
                            statement.sid
                        ),
                        resource_id: Some(resource_id.to_string()),
                    }));
                }
            }
        }
        if chunks.len() > MAX_ATTACHED_MANAGEMENT_POLICIES {
            return Err(AlienError::new(
                ErrorData::ManagementPoliciesExceedRoleLimit {
                    resource_id: resource_id.to_string(),
                    policy_count: chunks.len(),
                    limit: MAX_ATTACHED_MANAGEMENT_POLICIES,
                },
            ));
        }

        chunks
            .into_iter()
            .map(|chunk| self.serialize_management_policy_document(chunk))
            .collect()
    }

    fn management_policy_document_size(&self, statements: &[AwsIamStatement]) -> Result<usize> {
        self.serialize_management_policy_document(statements.to_vec())
            .map(|policy| policy.len())
    }

    /// Compact JSON: AWS counts a policy's size without whitespace, and stores it as sent.
    fn serialize_management_policy_document(
        &self,
        statements: Vec<AwsIamStatement>,
    ) -> Result<String> {
        let policy = AwsIamPolicy {
            version: "2012-10-17".to_string(),
            statement: statements,
        };

        serde_json::to_string(&policy)
            .into_alien_error()
            .context(ErrorData::InfrastructureError {
                message: "Failed to serialize management IAM policy document".to_string(),
                operation: Some("generate_management_policy_document".to_string()),
                resource_id: Some("management".to_string()),
            })
    }

    async fn apply_management_policy_documents(
        &self,
        ctx: &ResourceControllerContext<'_>,
        client: &dyn IamApi,
        role_name: &str,
        policy_documents: &[String],
    ) -> Result<()> {
        // Write the new documents into -0, -1, ... in order; then detach what the role no longer
        // needs before attaching anything new, so the role never holds more of these policies
        // than it did before or will after. While the documents are written, an Allow statement
        // that moves to a later policy is missing until that policy is written; the Deny
        // statements are all in -0, written first, so they're never missing.
        let desired_policy_arns = self
            .ensure_desired_management_policies(ctx, client, policy_documents)
            .await?;
        self.detach_stale_management_policies(ctx, client, role_name, &desired_policy_arns)
            .await?;
        for policy_arn in &desired_policy_arns {
            client
                .attach_role_policy(role_name, policy_arn)
                .await
                .context(ErrorData::CloudPlatformError {
                    message: format!(
                        "Failed to attach management policy '{}' to IAM role '{}'",
                        policy_arn, role_name
                    ),
                    resource_id: Some("remote-stack-management".to_string()),
                })?;
        }

        self.delete_stale_management_policies(ctx, client, desired_policy_arns.len())
            .await?;
        self.delete_legacy_inline_policy(client, role_name).await?;

        Ok(())
    }

    async fn ensure_desired_management_policies(
        &self,
        ctx: &ResourceControllerContext<'_>,
        client: &dyn IamApi,
        policy_documents: &[String],
    ) -> Result<Vec<String>> {
        let aws_config = ctx.get_aws_config()?;
        let mut policy_arns = Vec::new();

        for (idx, policy_document) in policy_documents.iter().enumerate() {
            let policy_name = self.management_policy_name(ctx.resource_prefix, idx);
            let policy_arn = self.management_policy_arn(&aws_config.account_id, &policy_name);

            match client
                .create_policy(&policy_name, policy_document, None, None)
                .await
            {
                Ok(response) => {
                    policy_arns.push(response.create_policy_result.policy.arn);
                }
                Err(e) if is_remote_conflict(&e) => {
                    self.create_default_policy_version(client, &policy_arn, policy_document)
                        .await?;
                    policy_arns.push(policy_arn);
                }
                Err(e) => {
                    return Err(e
                        .context(ErrorData::CloudPlatformError {
                            message: format!(
                                "Failed to create management IAM policy '{}'",
                                policy_name
                            ),
                            resource_id: Some("remote-stack-management".to_string()),
                        })
                        .into());
                }
            }
        }

        Ok(policy_arns)
    }

    async fn create_default_policy_version(
        &self,
        client: &dyn IamApi,
        policy_arn: &str,
        policy_document: &str,
    ) -> Result<()> {
        self.prune_policy_versions_for_new_default(client, policy_arn)
            .await?;
        client
            .create_policy_version(policy_arn, policy_document, true)
            .await
            .context(ErrorData::CloudPlatformError {
                message: format!("Failed to create new default version for '{}'", policy_arn),
                resource_id: Some("remote-stack-management".to_string()),
            })?;
        Ok(())
    }

    async fn prune_policy_versions_for_new_default(
        &self,
        client: &dyn IamApi,
        policy_arn: &str,
    ) -> Result<()> {
        let versions = client.list_policy_versions(policy_arn).await.context(
            ErrorData::CloudPlatformError {
                message: format!("Failed to list policy versions for '{}'", policy_arn),
                resource_id: Some("remote-stack-management".to_string()),
            },
        )?;
        let versions = versions
            .list_policy_versions_result
            .versions
            .map(|versions| versions.member)
            .unwrap_or_default();

        if versions.len() < 5 {
            return Ok(());
        }

        let Some(version_to_delete) = versions
            .iter()
            .filter(|version| !version.is_default_version)
            .min_by_key(|version| version.create_date.as_deref().unwrap_or(""))
        else {
            return Ok(());
        };

        client
            .delete_policy_version(policy_arn, &version_to_delete.version_id)
            .await
            .context(ErrorData::CloudPlatformError {
                message: format!(
                    "Failed to delete old policy version '{}' for '{}'",
                    version_to_delete.version_id, policy_arn
                ),
                resource_id: Some("remote-stack-management".to_string()),
            })?;
        Ok(())
    }

    /// Detaches this role's numbered management policies that aren't in `desired_policy_arns`.
    /// They are deleted afterwards by [`Self::delete_stale_management_policies`].
    async fn detach_stale_management_policies(
        &self,
        ctx: &ResourceControllerContext<'_>,
        client: &dyn IamApi,
        role_name: &str,
        desired_policy_arns: &[String],
    ) -> Result<()> {
        let desired: HashSet<&str> = desired_policy_arns.iter().map(String::as_str).collect();
        let response = client
            .list_attached_role_policies(role_name)
            .await
            .context(ErrorData::CloudPlatformError {
                message: format!(
                    "Failed to list attached policies for management role '{}'",
                    role_name
                ),
                resource_id: Some("remote-stack-management".to_string()),
            })?;
        let attached = response
            .list_attached_role_policies_result
            .attached_policies
            .map(|attached| attached.member)
            .unwrap_or_default();

        for policy in attached {
            if !self.is_owned_management_policy_name(ctx.resource_prefix, &policy.policy_name)
                || desired.contains(policy.policy_arn.as_str())
            {
                continue;
            }

            client
                .detach_role_policy(role_name, &policy.policy_arn)
                .await
                .context(ErrorData::CloudPlatformError {
                    message: format!(
                        "Failed to detach stale management policy '{}' from role '{}'",
                        policy.policy_arn, role_name
                    ),
                    resource_id: Some("remote-stack-management".to_string()),
                })?;
        }

        Ok(())
    }

    /// Deletes numbered management policies from `first_stale` up, attached or not: an earlier
    /// attempt can stop after creating a policy and before attaching it, or after detaching it
    /// and before deleting it. Every index below [`NUMBERED_POLICY_SCAN_END`] is checked, even
    /// past a missing one; above it, the search ends at the first missing index. Deleting from
    /// the highest index down means this code never leaves a gap if it stops part way.
    async fn delete_stale_management_policies(
        &self,
        ctx: &ResourceControllerContext<'_>,
        client: &dyn IamApi,
        first_stale: usize,
    ) -> Result<()> {
        let aws_config = ctx.get_aws_config()?;
        let mut stale = Vec::new();
        for idx in first_stale.. {
            let policy_name = self.management_policy_name(ctx.resource_prefix, idx);
            let policy_arn = self.management_policy_arn(&aws_config.account_id, &policy_name);
            match client.get_policy(&policy_arn).await {
                Ok(_) => stale.push(policy_arn),
                Err(e) if is_remote_not_found(&e) => {
                    if idx + 1 >= NUMBERED_POLICY_SCAN_END {
                        break;
                    }
                }
                Err(e) => {
                    return Err(e
                        .context(ErrorData::CloudPlatformError {
                            message: format!(
                                "Failed to read management IAM policy '{}'",
                                policy_name
                            ),
                            resource_id: Some("remote-stack-management".to_string()),
                        })
                        .into());
                }
            }
        }
        for policy_arn in stale.iter().rev() {
            self.delete_owned_policy(client, policy_arn).await?;
        }
        Ok(())
    }

    async fn delete_legacy_inline_policy(
        &self,
        client: &dyn IamApi,
        role_name: &str,
    ) -> Result<()> {
        match client
            .delete_role_policy(role_name, LEGACY_INLINE_POLICY_NAME)
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if is_remote_not_found(&e) => Ok(()),
            Err(e) => Err(e
                .context(ErrorData::CloudPlatformError {
                    message: format!(
                        "Failed to delete legacy inline management policy from role '{}'",
                        role_name
                    ),
                    resource_id: Some("remote-stack-management".to_string()),
                })
                .into()),
        }
    }

    async fn delete_owned_policy(&self, client: &dyn IamApi, policy_arn: &str) -> Result<()> {
        let versions = match client.list_policy_versions(policy_arn).await {
            Ok(response) => response
                .list_policy_versions_result
                .versions
                .map(|versions| versions.member)
                .unwrap_or_default(),
            Err(e) if is_remote_not_found(&e) => return Ok(()),
            Err(e) => {
                return Err(e
                    .context(ErrorData::CloudPlatformError {
                        message: format!("Failed to list policy versions for '{}'", policy_arn),
                        resource_id: Some("remote-stack-management".to_string()),
                    })
                    .into());
            }
        };

        for version in versions {
            if version.is_default_version {
                continue;
            }
            match client
                .delete_policy_version(policy_arn, &version.version_id)
                .await
            {
                Ok(_) => {}
                Err(e) if is_remote_not_found(&e) => {}
                Err(e) => {
                    return Err(e
                        .context(ErrorData::CloudPlatformError {
                            message: format!(
                                "Failed to delete policy version '{}' for '{}'",
                                version.version_id, policy_arn
                            ),
                            resource_id: Some("remote-stack-management".to_string()),
                        })
                        .into());
                }
            }
        }

        match client.delete_policy(policy_arn).await {
            Ok(_) => Ok(()),
            Err(e) if is_remote_not_found(&e) => Ok(()),
            Err(e) => Err(e
                .context(ErrorData::CloudPlatformError {
                    message: format!("Failed to delete management policy '{}'", policy_arn),
                    resource_id: Some("remote-stack-management".to_string()),
                })
                .into()),
        }
    }

    fn management_policy_name(&self, resource_prefix: &str, idx: usize) -> String {
        let suffix = format!("-{idx}");
        let base =
            sanitize_iam_policy_name(&format!("{resource_prefix}-{MANAGED_POLICY_BASE_NAME}"));
        if base.len() + suffix.len() <= IAM_POLICY_NAME_MAX_LEN {
            return format!("{base}{suffix}");
        }

        let max_base_len = IAM_POLICY_NAME_MAX_LEN - suffix.len();
        format!("{}{}", &base[..max_base_len], suffix)
    }

    fn management_policy_arn(&self, account_id: &str, policy_name: &str) -> String {
        format!("arn:aws:iam::{account_id}:policy/{policy_name}")
    }

    fn is_owned_management_policy_name(&self, resource_prefix: &str, policy_name: &str) -> bool {
        let Some((_, suffix)) = policy_name.rsplit_once('-') else {
            return false;
        };
        let Ok(index) = suffix.parse::<usize>() else {
            return false;
        };
        policy_name == self.management_policy_name(resource_prefix, index)
    }

    /// Creates a controller in a ready state with mock values for testing purposes.
    #[cfg(feature = "test-utils")]
    pub fn mock_ready(role_name: &str) -> Self {
        Self {
            state: AwsRemoteStackManagementState::Ready,
            role_arn: Some(format!("arn:aws:iam::123456789012:role/{}", role_name)),
            role_name: Some(role_name.to_string()),
            management_permissions_applied: true,
            management_permissions_revision: None,
            management_permission_set_digests: BTreeMap::new(),
            wait_for_signing_read_iterations: 0,
            permissions_boundary_arn: None,
            permissions_boundary_document: None,
            _internal_stay_count: None,
        }
    }
}

fn sanitize_iam_policy_name(input: &str) -> String {
    input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '=' | ',' | '.' | '@' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn is_remote_conflict(error: &alien_error::AlienError<alien_client_core::ErrorData>) -> bool {
    matches!(
        error.error,
        Some(alien_client_core::ErrorData::RemoteResourceConflict { .. })
    )
}

/// Written on the permissions boundary when setup creates it. IAM keeps a policy's description
/// for its lifetime, so a policy with the boundary's name and another description was not
/// created by this setup.
fn permissions_boundary_description(resource_prefix: &str) -> String {
    format!("Permissions boundary for the roles that deployment {resource_prefix} manages")
}

/// How long a step waits before reading the install's signing settings again after a throttle,
/// timeout or service outage.
const SIGNING_READ_RETRY_DELAY: Duration = Duration::from_secs(30);

/// How many reads in a row may go unanswered before the step fails, about an hour at
/// [`SIGNING_READ_RETRY_DELAY`]. A deployment that can never reach the parameter store then
/// shows an error instead of waiting for ever.
const SIGNING_READ_MAX_FAILURES: u32 = 120;

/// Refuse to render management permissions from a deployment config without signing settings
/// when the install has them at `/signed/<prefix>/fingerprint`: the config comes from the control
/// plane, the parameter only from setup.
///
/// Only a protected install's management may read the parameter (setup grants the read in
/// `<prefix>-management-limits`, which management can't change), so on an unprotected install
/// the read is denied and that answers the question too.
///
/// Returns `false` when AWS could not answer for a transient reason (throttling, a timeout or an
/// outage): the caller waits and asks again rather than failing the deployment, since the answer
/// decides nothing until it is known. After [`SIGNING_READ_MAX_FAILURES`] unanswered reads in a
/// row, or on any other failure, it is an error.
async fn refuse_a_config_without_the_installs_signing(
    ctx: &ResourceControllerContext<'_>,
    unanswered_reads: &mut u32,
) -> Result<bool> {
    if ctx.deployment_config.stack_settings.signing.is_some() {
        return Ok(true);
    }
    let settings_location = alien_signing::settings::names::aws_settings(ctx.resource_prefix);
    let client = ctx
        .service_provider
        .get_aws_ssm_client(ctx.get_aws_config()?)
        .await?;
    match client
        .get_parameter(GetParameterRequest {
            name: settings_location.clone(),
            with_decryption: None,
        })
        .await
    {
        Ok(_) => Err(AlienError::new(
            ErrorData::SigningSettingsMissingFromConfig {
                resource_id: ctx.desired_config.id().to_string(),
                settings_location,
            },
        )),
        Err(error)
            if is_remote_not_found(&error)
                || matches!(
                    error.error,
                    Some(alien_client_core::ErrorData::RemoteAccessDenied { .. })
                ) =>
        {
            *unanswered_reads = 0;
            Ok(true)
        }
        Err(error)
            if matches!(
                error.error,
                Some(
                    alien_client_core::ErrorData::RateLimitExceeded { .. }
                        | alien_client_core::ErrorData::Timeout { .. }
                        | alien_client_core::ErrorData::RemoteServiceUnavailable { .. }
                        | alien_client_core::ErrorData::HttpRequestFailed { .. }
                )
            ) =>
        {
            *unanswered_reads += 1;
            if *unanswered_reads >= SIGNING_READ_MAX_FAILURES {
                return Err(error.context(ErrorData::CloudPlatformError {
                    message: format!(
                        "Could not read '{settings_location}' to tell whether the install is protected, {unanswered_reads} times in a row"
                    ),
                    resource_id: Some(ctx.desired_config.id().to_string()),
                }));
            }
            warn!(
                settings_location = %settings_location,
                error = %error,
                "Could not read the install's signing settings; trying again"
            );
            Ok(false)
        }
        Err(error) => Err(error.context(ErrorData::CloudPlatformError {
            message: format!(
                "Failed to read '{settings_location}' to tell whether the install is protected"
            ),
            resource_id: Some(ctx.desired_config.id().to_string()),
        })),
    }
}

/// Whether the policy at `arn` carries `description`, or `None` when it does not exist.
async fn created_by_setup(
    client: &dyn IamApi,
    arn: &str,
    description: &str,
) -> Result<Option<bool>> {
    match client.get_policy(arn).await {
        Ok(response) => Ok(Some(
            response.get_policy_result.policy.description.as_deref() == Some(description),
        )),
        Err(error) if is_remote_not_found(&error) => Ok(None),
        Err(error) => Err(error
            .context(ErrorData::CloudPlatformError {
                message: format!("Failed to read permissions boundary '{arn}'"),
                resource_id: Some("remote-stack-management".to_string()),
            })
            .into()),
    }
}

fn is_remote_not_found(error: &alien_error::AlienError<alien_client_core::ErrorData>) -> bool {
    matches!(
        error.error,
        Some(alien_client_core::ErrorData::RemoteResourceNotFound { .. })
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use alien_aws_clients::{
        iam::{
            CreatePolicyResponse, CreatePolicyResult, CreateRoleResponse, CreateRoleResult,
            ListAttachedRolePoliciesResponse, ListAttachedRolePoliciesResult, MockIamApi, Policy,
            Role,
        },
        ssm::{GetParameterResponse, MockSsmApi, Parameter},
    };
    use alien_core::{
        RemoteStackManagement, ResourceLifecycle, ResourceStatus, Sandbox, SandboxCode,
        SandboxEgress, SandboxLifecyclePolicy,
    };

    use super::*;
    use crate::core::controller_test::SingleControllerExecutor;
    use crate::core::{MockPlatformServiceProvider, StackResourceStateExt};

    /// The management role never gets an extension's set: a grant of one, at stack scope or on a
    /// resource, is refused rather than resolved from the stack.
    #[tokio::test]
    async fn a_management_grant_of_an_extensions_set_is_refused() {
        let (extension, _) = crate::service_account::extension_with_a_stack_wide_set();
        for management in [
            alien_core::permissions::PermissionProfile::new()
                .global(["acme/dns-zone/records-write"]),
            alien_core::permissions::PermissionProfile::new()
                .resource("files", ["acme/dns-zone/records-write"]),
        ] {
            let executor = SingleControllerExecutor::builder()
                .resource(RemoteStackManagement::new("management".to_string()).build())
                .controller(AwsRemoteStackManagementController::default())
                .platform(Platform::Aws)
                .with_stack_resource(
                    alien_core::Storage::new("files".to_string()).build(),
                    ResourceLifecycle::Live,
                )
                .management_permissions(alien_core::ManagementPermissions::Extend(management))
                .extension(extension.clone())
                .build()
                .await
                .unwrap();
            let error = executor
                .with_context(|ctx| {
                    AwsRemoteStackManagementController::default().management_policy_statements(
                        ctx,
                        "test-management",
                        "arn:aws:iam::123456789012:policy/test-boundary",
                    )
                })
                .unwrap_err();
            assert_eq!(error.code, "RESOURCE_CONFIG_INVALID");
            assert!(
                error
                    .message
                    .contains("granted only to the extension's own identity"),
                "{error:?}"
            );
        }
    }

    fn ssm_answering(
        name: String,
        answer: fn(&str) -> alien_client_core::Result<GetParameterResponse>,
    ) -> Arc<MockSsmApi> {
        let mut ssm = MockSsmApi::new();
        ssm.expect_get_parameter()
            .times(1)
            .returning(move |request| {
                assert_eq!(request.name, name, "reads only this install's settings");
                answer(&request.name)
            });
        Arc::new(ssm)
    }

    /// A control plane that drops `signing` from the deployment config of a protected install
    /// would have management render its permissions as unprotected. The settings setup wrote
    /// at `/signed/<prefix>/fingerprint` stop it before any policy is written.
    #[tokio::test]
    async fn a_config_without_signing_is_refused_where_setup_wrote_the_settings() {
        let prefix = "acme-prod";
        let mut iam = MockIamApi::new();
        iam.expect_create_role().returning(|request| {
            Ok(CreateRoleResponse {
                create_role_result: CreateRoleResult {
                    role: Role {
                        path: "/".to_string(),
                        role_name: request.role_name.clone(),
                        role_id: "AROAEXAMPLE".to_string(),
                        arn: format!("arn:aws:iam::123456789012:role/{}", request.role_name),
                        create_date: "2026-09-24T00:00:00Z".to_string(),
                        assume_role_policy_document: None,
                        description: None,
                        max_session_duration: None,
                        permissions_boundary: None,
                        tags: None,
                        role_last_used: None,
                    },
                },
            })
        });
        // No create_policy, put_role_policy or attach expectation: writing any policy panics.
        let iam = Arc::new(iam);
        let ssm = ssm_answering(format!("/signed/{prefix}/fingerprint"), |name| {
            Ok(GetParameterResponse {
                parameter: Some(Parameter {
                    name: Some(name.to_string()),
                    value: Some(format!(
                        r#"{{"fingerprint":"SHA256:{}","prefix":"acme-prod","channel":"production"}}"#,
                        "ab".repeat(32)
                    )),
                    parameter_type: Some("String".to_string()),
                    version: Some(1),
                    arn: None,
                    last_modified_date: None,
                    data_type: None,
                }),
            })
        });
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(iam.clone()));
        provider
            .expect_get_aws_ssm_client()
            .returning(move |_| Ok(ssm.clone()));
        let mut executor = SingleControllerExecutor::builder()
            .resource(RemoteStackManagement::new("management".to_string()).build())
            .resource_lifecycle(ResourceLifecycle::Frozen)
            .controller(AwsRemoteStackManagementController::default())
            .platform(Platform::Aws)
            .resource_prefix(prefix)
            .service_provider(Arc::new(provider))
            .build()
            .await
            .expect("executor builds");

        let error = executor
            .run_until_terminal()
            .await
            .expect_err("a protected install's management refuses a config without signing");

        assert_eq!(
            error.code, "SIGNING_SETTINGS_MISSING_FROM_CONFIG",
            "{error:?}"
        );
        assert!(
            error.message.contains("/signed/acme-prod/fingerprint"),
            "{}",
            error.message
        );
    }

    /// A throttled or unreachable parameter store must not push the deployment into a failed state
    /// (the executor gives up on a step after ten errors): the step waits and asks again, and the
    /// settings it finally reads still decide.
    #[tokio::test]
    async fn a_throttled_signing_read_waits_and_is_asked_again() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let prefix = "acme-prod";
        let mut iam = MockIamApi::new();
        iam.expect_create_role().returning(|request| {
            Ok(CreateRoleResponse {
                create_role_result: CreateRoleResult {
                    role: Role {
                        path: "/".to_string(),
                        role_name: request.role_name.clone(),
                        role_id: "AROAEXAMPLE".to_string(),
                        arn: format!("arn:aws:iam::123456789012:role/{}", request.role_name),
                        create_date: "2026-09-24T00:00:00Z".to_string(),
                        assume_role_policy_document: None,
                        description: None,
                        max_session_duration: None,
                        permissions_boundary: None,
                        tags: None,
                        role_last_used: None,
                    },
                },
            })
        });
        let iam = Arc::new(iam);
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        let mut ssm = MockSsmApi::new();
        ssm.expect_get_parameter().returning(move |request| {
            let read = counted.fetch_add(1, Ordering::SeqCst) + 1;
            match read {
                1..=12 => Err(alien_error::AlienError::new(
                    alien_client_core::ErrorData::RateLimitExceeded {
                        message: "ThrottlingException".to_string(),
                    },
                )),
                _ => Ok(GetParameterResponse {
                    parameter: Some(Parameter {
                        name: Some(request.name.clone()),
                        value: Some(format!(
                            r#"{{"fingerprint":"SHA256:{}","prefix":"acme-prod","channel":"production"}}"#,
                            "ab".repeat(32)
                        )),
                        parameter_type: Some("String".to_string()),
                        version: Some(1),
                        arn: None,
                        last_modified_date: None,
                        data_type: None,
                    }),
                }),
            }
        });
        let ssm = Arc::new(ssm);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(iam.clone()));
        provider
            .expect_get_aws_ssm_client()
            .returning(move |_| Ok(ssm.clone()));
        let mut executor = SingleControllerExecutor::builder()
            .resource(RemoteStackManagement::new("management".to_string()).build())
            .resource_lifecycle(ResourceLifecycle::Frozen)
            .controller(AwsRemoteStackManagementController::default())
            .platform(Platform::Aws)
            .resource_prefix(prefix)
            .service_provider(Arc::new(provider))
            .build()
            .await
            .expect("executor builds");

        let error = executor
            .run_until_terminal()
            .await
            .expect_err("the settings read after the throttling still refuse the config");

        assert_eq!(
            error.code, "SIGNING_SETTINGS_MISSING_FROM_CONFIG",
            "{error:?}"
        );
        assert_eq!(
            reads.load(Ordering::SeqCst),
            13,
            "twelve throttled reads, then the answer"
        );
        let delays = executor.suggested_delays();
        assert_eq!(
            delays
                .iter()
                .filter(|delay| **delay == SIGNING_READ_RETRY_DELAY)
                .count(),
            12,
            "each throttled read waits {SIGNING_READ_RETRY_DELAY:?}: {delays:?}"
        );
    }

    /// A parameter store that never answers must end in an error, not a deployment that stays
    /// "Updating" for ever.
    #[tokio::test]
    async fn a_signing_read_that_never_gets_an_answer_ends_in_an_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut iam = MockIamApi::new();
        iam.expect_create_role().returning(|request| {
            Ok(CreateRoleResponse {
                create_role_result: CreateRoleResult {
                    role: Role {
                        path: "/".to_string(),
                        role_name: request.role_name.clone(),
                        role_id: "AROAEXAMPLE".to_string(),
                        arn: format!("arn:aws:iam::123456789012:role/{}", request.role_name),
                        create_date: "2026-09-24T00:00:00Z".to_string(),
                        assume_role_policy_document: None,
                        description: None,
                        max_session_duration: None,
                        permissions_boundary: None,
                        tags: None,
                        role_last_used: None,
                    },
                },
            })
        });
        let iam = Arc::new(iam);
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        let mut ssm = MockSsmApi::new();
        ssm.expect_get_parameter().returning(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            Err(alien_error::AlienError::new(
                alien_client_core::ErrorData::RemoteServiceUnavailable {
                    message: "no route to ssm".to_string(),
                },
            ))
        });
        let ssm = Arc::new(ssm);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(iam.clone()));
        provider
            .expect_get_aws_ssm_client()
            .returning(move |_| Ok(ssm.clone()));
        let mut executor = SingleControllerExecutor::builder()
            .resource(RemoteStackManagement::new("management".to_string()).build())
            .resource_lifecycle(ResourceLifecycle::Frozen)
            .controller(AwsRemoteStackManagementController::default())
            .platform(Platform::Aws)
            .resource_prefix("acme-prod")
            .service_provider(Arc::new(provider))
            .build()
            .await
            .expect("executor builds");

        let mut steps = 0;
        let mut waits = 0;
        let error = loop {
            steps += 1;
            assert!(steps < 300, "the step never failed");
            match executor.step().await {
                Ok(step) if step.suggested_delay == Some(SIGNING_READ_RETRY_DELAY) => waits += 1,
                Ok(_) => {}
                Err(error) => break error,
            }
        };

        assert_eq!(error.code, "CLOUD_PLATFORM_ERROR", "{error:?}");
        assert_eq!(
            reads.load(Ordering::SeqCst),
            SIGNING_READ_MAX_FAILURES as usize,
            "the cap, no more"
        );
        assert_eq!(waits, SIGNING_READ_MAX_FAILURES as usize - 1);
    }

    /// Other sets grant role writes on `role/<prefix>-*`; direct setup's management role must deny
    /// them on itself, by the name it is created under, and on every role carrying setup's sandbox
    /// tags, Live or Frozen, and keep PassRole.
    #[tokio::test]
    async fn direct_setup_keeps_a_sandboxs_setup_roles_out_of_managements_reach() {
        let prefix = "ssssssssssssssssssssssssssssssssssssssss";
        let documents = Arc::new(Mutex::new(Vec::<String>::new()));
        let created_roles = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut iam = MockIamApi::new();
        let created = created_roles.clone();
        iam.expect_create_role().returning(move |request| {
            created.lock().unwrap().push(request.role_name.clone());
            Ok(CreateRoleResponse {
                create_role_result: CreateRoleResult {
                    role: Role {
                        path: "/".to_string(),
                        role_name: request.role_name.clone(),
                        role_id: "AROAEXAMPLE".to_string(),
                        arn: format!("arn:aws:iam::123456789012:role/{}", request.role_name),
                        create_date: "2026-09-24T00:00:00Z".to_string(),
                        assume_role_policy_document: None,
                        description: None,
                        max_session_duration: None,
                        permissions_boundary: None,
                        tags: None,
                        role_last_used: None,
                    },
                },
            })
        });
        iam.expect_delete_role_policy().returning(|_, _| Ok(()));
        iam.expect_list_attached_role_policies().returning(|_| {
            Ok(ListAttachedRolePoliciesResponse {
                list_attached_role_policies_result: ListAttachedRolePoliciesResult {
                    attached_policies: None,
                    is_truncated: Some(false),
                    marker: None,
                },
            })
        });
        let captured = documents.clone();
        iam.expect_create_policy()
            .returning(move |name, document, _, _| {
                captured.lock().unwrap().push(document.to_string());
                Ok(CreatePolicyResponse {
                    create_policy_result: CreatePolicyResult {
                        policy: Policy {
                            policy_name: Some(name.to_string()),
                            policy_id: None,
                            arn: format!("arn:aws:iam::123456789012:policy/{name}"),
                            path: None,
                            description: None,
                            default_version_id: None,
                            attachment_count: None,
                            is_attachable: None,
                            create_date: None,
                            update_date: None,
                        },
                    },
                })
            });
        // No numbered policy beyond the ones this setup writes.
        iam.expect_get_policy().returning(|arn| {
            Err(alien_error::AlienError::new(
                alien_client_core::ErrorData::RemoteResourceNotFound {
                    resource_type: "policy".to_string(),
                    resource_name: arn.to_string(),
                },
            ))
        });
        iam.expect_attach_role_policy().returning(|_, arn| {
            assert!(
                !arn.ends_with("-deployment-management-boundary"),
                "the boundary is never an identity grant"
            );
            Ok(())
        });
        let iam = Arc::new(iam);
        // An unprotected install's management may not read `/signed/`.
        let ssm = ssm_answering(format!("/signed/{prefix}/fingerprint"), |name| {
            Err(AlienError::new(
                alien_client_core::ErrorData::RemoteAccessDenied {
                    resource_type: "SSM Resource".to_string(),
                    resource_name: name.to_string(),
                    message: "permission denied".to_string(),
                },
            ))
        });
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(iam.clone()));
        provider
            .expect_get_aws_ssm_client()
            .returning(move |_| Ok(ssm.clone()));

        let sandbox = |id: &str| {
            Sandbox::new(id.to_string())
                .code(SandboxCode::Image {
                    image: "s3://acme-artifacts/sandbox-bundle/f00dcafe/bundle.zip".to_string(),
                    bundled_from: None,
                })
                .egress(SandboxEgress::Allow)
                .lifecycle(SandboxLifecyclePolicy {
                    max_lifetime_seconds: None,
                    idle_pause_seconds: None,
                    ..Default::default()
                })
                .build()
        };
        let mut builder = SingleControllerExecutor::builder()
            .resource(RemoteStackManagement::new("management".to_string()).build())
            .resource_lifecycle(ResourceLifecycle::Frozen)
            .controller(AwsRemoteStackManagementController::default())
            .platform(Platform::Aws)
            .resource_prefix(prefix)
            .service_provider(Arc::new(provider))
            .with_stack_resource(sandbox("agents"), ResourceLifecycle::Live)
            .with_stack_resource(sandbox("frozen-box"), ResourceLifecycle::Frozen)
            .with_stack_resource(
                crate::core::controller_test::test_function_1(),
                ResourceLifecycle::Live,
            );
        builder = builder
            .with_gated_stack_resource(
                alien_core::Ai::new("gateway".into()).build(),
                ResourceLifecycle::Frozen,
                alien_core::StackInputDefinition::deployer_boolean(
                    "aiEnabled",
                    "Enable AI",
                    "Create the AI gateway",
                    Some(true),
                ),
            )
            .management_permissions(alien_core::permissions::ManagementPermissions::extend(
                alien_core::PermissionProfile::new().global([
                    alien_core::PermissionSetReference::from("ai/provision"),
                    // A custom set in `extend` keeps its own Deny.
                    serde_json::from_value::<alien_core::PermissionSet>(serde_json::json!({
                        "id": "custom/deny-parameters",
                        "description": "Keeps management away from these parameters",
                        "platforms": {"aws": [{
                            "effect": "Deny",
                            "grant": {"actions": ["ssm:GetParameter", "ssm:GetParameters"]},
                            "binding": {"stack": {"resources": [
                                "arn:aws:ssm:*:*:parameter/private/*"
                            ]}}
                        }]}
                    }))
                    .unwrap()
                    .into(),
                ]),
            ));
        builder = builder.permission_profile(
            "key-user",
            alien_core::PermissionProfile::new()
                .resource("first", ["key/remote-cryptography"])
                .resource("second", ["key/remote-cryptography"]),
        );
        for id in ["first", "second"] {
            builder = builder.with_stack_resource(
                alien_core::Key::new(id.into()).build(),
                ResourceLifecycle::Frozen,
            );
        }
        let mut executor = builder.build().await.expect("executor builds");
        for (id, uuid) in [
            ("first", "00000000-0000-0000-0000-000000000001"),
            ("second", "00000000-0000-0000-0000-000000000002"),
        ] {
            let arn = format!("arn:aws:kms:us-east-1:123456789012:key/{uuid}");
            let mut saved = executor.stack_state().resources[id].clone();
            saved.status = ResourceStatus::Running;
            let controller: crate::key::AwsKeyController =
                serde_json::from_value(serde_json::json!({
                    "state": "ready", "keyArn": arn, "region": "us-east-1", "available": true
                }))
                .unwrap();
            saved
                .set_internal_controller(Some(Box::new(controller)))
                .unwrap();
            saved.outputs = Some(ResourceOutputs::new(alien_core::KeyOutputs {
                available: Some(true),
                fingerprint: alien_core::KeyFingerprint::Aws {
                    key_arn: arn.clone(),
                },
                wrapping_key_id: arn,
                disk_encryption_set_id: None,
            }));
            executor.insert_saved_resource(id, saved);
        }

        executor.run_until_terminal().await.expect("setup runs");
        assert_eq!(executor.status(), ResourceStatus::Running);
        let controller = executor
            .internal_state::<AwsRemoteStackManagementController>()
            .unwrap();
        let installed = controller.permissions_boundary_document.as_ref().unwrap();
        assert!(controller.permissions_boundary_arn.is_some());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&documents.lock().unwrap()[0]).unwrap(),
            *installed
        );
        executor
            .with_context(|ctx| {
                crate::core::validate_installed_aws_permissions_boundary(
                    ctx.desired_stack,
                    ctx.state,
                    &ctx.client_config,
                    ctx.deployment_config,
                )
            })
            .expect("installed boundary permits runtime handoff");

        let statements: Vec<serde_json::Value> = documents
            .lock()
            .unwrap()
            .iter()
            .flat_map(|document| {
                serde_json::from_str::<serde_json::Value>(document).expect("JSON policy")
                    ["Statement"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .collect();
        let created_roles = created_roles.lock().unwrap().clone();
        assert_eq!(created_roles.len(), 1, "{created_roles:?}");
        let own_role = serde_json::json!([format!(
            "arn:aws:iam::123456789012:role/{}",
            created_roles[0]
        )]);
        let (own_role_denies, denies): (Vec<&serde_json::Value>, Vec<&serde_json::Value>) =
            statements
                .iter()
                .filter(|statement| {
                    statement["Effect"] == "Deny"
                        && statement["Action"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|action| action == "iam:PutRolePolicy")
                })
                .partition(|statement| statement["Resource"] == own_role);
        assert_eq!(
            own_role_denies.len(),
            1,
            "the management role may not rewrite itself: {statements:#?}"
        );
        assert_eq!(denies.len(), 1, "{statements:#?}");
        assert_eq!(denies[0]["Resource"], serde_json::json!(["*"]));
        assert_eq!(
            denies[0]["Condition"],
            serde_json::json!({
                "StringEquals": {
                    "aws:ResourceTag/managed-by": "setup",
                    "aws:ResourceTag/resource-type": "sandbox"
                }
            })
        );
        assert!(
            !denies[0].to_string().contains("iam:PassRole"),
            "the build role must stay passable"
        );
        assert!(
            statements.iter().any(|statement| {
                statement["Effect"] == "Deny"
                    && statement["Action"]
                        == serde_json::json!(["ssm:GetParameter", "ssm:GetParameters"])
                    && statement["Resource"]
                        == serde_json::json!(["arn:aws:ssm:*:*:parameter/private/*"])
            }),
            "{statements:#?}"
        );
    }

    async fn network_scope(
        settings: alien_core::NetworkSettings,
        lifecycle: ResourceLifecycle,
        created: Option<crate::network::AwsNetworkController>,
    ) -> Option<AwsNetworkScope> {
        network_scope_at(settings, lifecycle, created, ResourceStatus::Running).await
    }

    async fn network_scope_at(
        settings: alien_core::NetworkSettings,
        lifecycle: ResourceLifecycle,
        created: Option<crate::network::AwsNetworkController>,
        status: ResourceStatus,
    ) -> Option<AwsNetworkScope> {
        let mut executor = SingleControllerExecutor::builder()
            .resource(RemoteStackManagement::new("management".to_string()).build())
            .resource_lifecycle(ResourceLifecycle::Frozen)
            .controller(AwsRemoteStackManagementController::default())
            .platform(Platform::Aws)
            .with_stack_resource(
                alien_core::Network::new("default-network".to_string())
                    .settings(settings)
                    .build(),
                lifecycle,
            )
            .build()
            .await
            .expect("executor builds");
        if let Some(created) = created {
            let mut saved = executor.stack_state().resources["default-network"].clone();
            saved.status = status;
            saved
                .set_internal_controller(Some(Box::new(created)))
                .unwrap();
            executor.insert_saved_resource("default-network", saved);
        }
        executor.with_context(aws_network_scope)
    }

    /// The installer named the VPC and its subnets: they are the stack's network before
    /// anything exists, and a blank entry stays blank, matching no subnet.
    #[tokio::test]
    async fn a_named_vpc_scopes_management_to_its_ids() {
        let scope = network_scope(
            alien_core::NetworkSettings::ByoVpcAws {
                vpc_id: "vpc-0aaaaaaaaaaaaaaa1".to_string(),
                public_subnet_ids: vec!["subnet-0aaaaaaaaaaaaaaa1".to_string()],
                private_subnet_ids: vec!["subnet-0aaaaaaaaaaaaaaa2".to_string()],
                security_group_ids: vec![String::new()],
            },
            ResourceLifecycle::Frozen,
            None,
        )
        .await;
        assert_eq!(
            scope,
            Some(AwsNetworkScope::Vpc {
                vpc_id: "vpc-0aaaaaaaaaaaaaaa1".to_string(),
                subnet_ids: vec![
                    "subnet-0aaaaaaaaaaaaaaa1".to_string(),
                    "subnet-0aaaaaaaaaaaaaaa2".to_string()
                ],
            })
        );
    }

    /// A network setup created, or management created on an earlier release, is named by its
    /// IDs.
    #[tokio::test]
    async fn a_created_network_scopes_management_to_its_ids() {
        for lifecycle in [ResourceLifecycle::Frozen, ResourceLifecycle::Live] {
            let scope = network_scope(
                alien_core::NetworkSettings::Create {
                    cidr: None,
                    availability_zones: 2,
                },
                lifecycle,
                Some(crate::network::AwsNetworkController::mock_ready("vpc-1", 2)),
            )
            .await;
            assert_eq!(
                scope,
                Some(AwsNetworkScope::Vpc {
                    vpc_id: "vpc-1".to_string(),
                    subnet_ids: vec![
                        "subnet-pub-vpc-1-0".to_string(),
                        "subnet-pub-vpc-1-1".to_string(),
                        "subnet-priv-vpc-1-0".to_string(),
                        "subnet-priv-vpc-1-1".to_string(),
                    ],
                })
            );
        }
    }

    /// The network controller tags what it creates with the stack's tags, so a network that
    /// does not exist yet is the one carrying them.
    #[tokio::test]
    async fn a_network_still_to_be_created_scopes_management_by_its_tags() {
        let scope = network_scope(
            alien_core::NetworkSettings::Create {
                cidr: None,
                availability_zones: 2,
            },
            ResourceLifecycle::Live,
            None,
        )
        .await;
        assert_eq!(scope, Some(AwsNetworkScope::StackTagged));
    }

    /// A network still being created has a VPC before its subnets, and sandbox gateway
    /// subnets last. Management must not be pinned to that partial list: until the network is
    /// Running, a network Alien creates is named by the stack's tags and the default VPC is
    /// left open, as before it was discovered.
    #[tokio::test]
    async fn a_network_still_being_created_is_not_pinned_to_its_partial_ids() {
        let mut partial = crate::network::AwsNetworkController::mock_ready("vpc-1", 2);
        partial.public_subnet_ids.clear();
        partial.private_subnet_ids.clear();
        for status in [
            ResourceStatus::Provisioning,
            ResourceStatus::ProvisionFailed,
        ] {
            let scope = network_scope_at(
                alien_core::NetworkSettings::Create {
                    cidr: None,
                    availability_zones: 2,
                },
                ResourceLifecycle::Frozen,
                Some(partial.clone()),
                status,
            )
            .await;
            assert_eq!(scope, Some(AwsNetworkScope::StackTagged), "{status:?}");
            let scope = network_scope_at(
                alien_core::NetworkSettings::UseDefault,
                ResourceLifecycle::Live,
                Some(partial.clone()),
                status,
            )
            .await;
            assert_eq!(scope, None, "{status:?}");
        }
    }

    /// A network that finished creating keeps naming its subnets while it is updated, after a
    /// failed update and after a failed refresh: a setup run in those states must not fall back
    /// to tags or, for the default VPC, to the account-wide reach.
    #[tokio::test]
    async fn a_created_network_stays_pinned_while_it_is_updated() {
        for status in [
            ResourceStatus::Updating,
            ResourceStatus::UpdateFailed,
            ResourceStatus::RefreshFailed,
        ] {
            for settings in [
                alien_core::NetworkSettings::Create {
                    cidr: None,
                    availability_zones: 2,
                },
                alien_core::NetworkSettings::UseDefault,
            ] {
                let scope = network_scope_at(
                    settings.clone(),
                    ResourceLifecycle::Frozen,
                    Some(crate::network::AwsNetworkController::mock_ready("vpc-1", 2)),
                    status,
                )
                .await;
                assert!(
                    matches!(
                        scope,
                        Some(AwsNetworkScope::Vpc { ref vpc_id, ref subnet_ids })
                            if vpc_id == "vpc-1" && subnet_ids.len() == 4
                    ),
                    "{status:?} {settings:?}: {scope:?}"
                );
            }
        }
    }

    /// A named VPC whose subnet lists are blank renders a subnet condition that matches no
    /// subnet, as CloudFormation and Terraform do, never one that matches every subnet.
    #[tokio::test]
    async fn a_named_vpc_without_subnets_allows_no_subnet() {
        let executor = SingleControllerExecutor::builder()
            .resource(RemoteStackManagement::new("management".to_string()).build())
            .resource_lifecycle(ResourceLifecycle::Frozen)
            .controller(AwsRemoteStackManagementController::default())
            .platform(Platform::Aws)
            .with_stack_resource(
                alien_core::Network::new("default-network".to_string())
                    .settings(alien_core::NetworkSettings::ByoVpcAws {
                        vpc_id: "vpc-0aaaaaaaaaaaaaaa1".to_string(),
                        public_subnet_ids: vec![],
                        private_subnet_ids: vec![],
                        security_group_ids: vec![String::new()],
                    })
                    .build(),
                ResourceLifecycle::Frozen,
            )
            .management_permissions(alien_core::permissions::ManagementPermissions::extend(
                alien_core::PermissionProfile::new().global([
                    alien_core::PermissionSetReference::from("compute-cluster/management"),
                    alien_core::PermissionSetReference::from("container/provision"),
                ]),
            ))
            .build()
            .await
            .expect("executor builds");
        let text = executor
            .with_context(|ctx| {
                AwsRemoteStackManagementController::default()
                    .planned_management_policy_documents(ctx, "stack-management")
            })
            .expect("policies render")
            .join("\n");
        for expected in [
            r#""elasticloadbalancing:Subnet":[""]"#,
            r#""autoscaling:VPCZoneIdentifiers":[""]"#,
        ] {
            assert!(text.contains(expected), "{expected} missing from {text}");
        }
        for open in [
            r#""elasticloadbalancing:Subnet":["*"]"#,
            r#""autoscaling:VPCZoneIdentifiers":["*"]"#,
        ] {
            assert!(!text.contains(open), "{open} in {text}");
        }
    }

    /// A network that gains or changes subnets (an edited subnet list, an internet sandbox
    /// adding gateway subnets) changes the revision, so the next direct setup run rewrites the
    /// management policy for it.
    #[tokio::test]
    async fn a_changed_network_changes_the_management_revision() {
        async fn revision(private_subnet_ids: Vec<&str>) -> String {
            SingleControllerExecutor::builder()
                .resource(RemoteStackManagement::new("management".to_string()).build())
                .resource_lifecycle(ResourceLifecycle::Frozen)
                .controller(AwsRemoteStackManagementController::default())
                .platform(Platform::Aws)
                .with_stack_resource(
                    alien_core::Network::new("default-network".to_string())
                        .settings(alien_core::NetworkSettings::ByoVpcAws {
                            vpc_id: "vpc-0aaaaaaaaaaaaaaa1".to_string(),
                            public_subnet_ids: vec![],
                            private_subnet_ids: private_subnet_ids
                                .into_iter()
                                .map(str::to_string)
                                .collect(),
                            security_group_ids: vec![String::new()],
                        })
                        .build(),
                    ResourceLifecycle::Frozen,
                )
                .management_permissions(alien_core::permissions::ManagementPermissions::extend(
                    alien_core::PermissionProfile::new().global([
                        alien_core::PermissionSetReference::from("compute-cluster/management"),
                    ]),
                ))
                .build()
                .await
                .expect("executor builds")
                .with_context(super::super::management_permissions_revision)
                .expect("revision")
                .expect("the stack has a management profile")
        }
        let one = revision(vec!["subnet-0aaaaaaaaaaaaaaa1"]).await;
        assert_eq!(one, revision(vec!["subnet-0aaaaaaaaaaaaaaa1"]).await);
        let two = revision(vec!["subnet-0aaaaaaaaaaaaaaa1", "subnet-0aaaaaaaaaaaaaaa2"]).await;
        assert_ne!(one, two);
    }

    /// What direct setup installs on the management role names the stack's VPC and subnets.
    #[tokio::test]
    async fn direct_setup_installs_the_network_conditions() {
        let executor = SingleControllerExecutor::builder()
            .resource(RemoteStackManagement::new("management".to_string()).build())
            .resource_lifecycle(ResourceLifecycle::Frozen)
            .controller(AwsRemoteStackManagementController::default())
            .platform(Platform::Aws)
            .with_stack_resource(
                alien_core::Network::new("default-network".to_string())
                    .settings(alien_core::NetworkSettings::ByoVpcAws {
                        vpc_id: "vpc-0aaaaaaaaaaaaaaa1".to_string(),
                        public_subnet_ids: vec!["subnet-0aaaaaaaaaaaaaaa1".to_string()],
                        private_subnet_ids: vec![],
                        security_group_ids: vec![String::new()],
                    })
                    .build(),
                ResourceLifecycle::Frozen,
            )
            .management_permissions(alien_core::permissions::ManagementPermissions::extend(
                alien_core::PermissionProfile::new().global([
                    alien_core::PermissionSetReference::from("compute-cluster/management"),
                    alien_core::PermissionSetReference::from("container/provision"),
                ]),
            ))
            .build()
            .await
            .expect("executor builds");
        let documents = executor
            .with_context(|ctx| {
                AwsRemoteStackManagementController::default()
                    .planned_management_policy_documents(ctx, "stack-management")
            })
            .expect("policies render");
        let text = documents.join("\n");
        for expected in [
            r#""ec2:Vpc":"arn:aws:ec2:us-east-1:123456789012:vpc/vpc-0aaaaaaaaaaaaaaa1""#,
            r#""ec2:VpcID":"vpc-0aaaaaaaaaaaaaaa1""#,
            r#""elasticloadbalancing:Subnet":["subnet-0aaaaaaaaaaaaaaa1"]"#,
            r#""autoscaling:VPCZoneIdentifiers":["subnet-0aaaaaaaaaaaaaaa1"]"#,
        ] {
            assert!(text.contains(expected), "{expected} missing from {text}");
        }
    }

    /// The account's default VPC carries no stack tags; before it is discovered, management
    /// keeps the account-wide reach.
    #[tokio::test]
    async fn an_undiscovered_default_vpc_leaves_the_network_open() {
        let scope = network_scope(
            alien_core::NetworkSettings::UseDefault,
            ResourceLifecycle::Live,
            None,
        )
        .await;
        assert_eq!(scope, None);
        let scope = network_scope(
            alien_core::NetworkSettings::UseDefault,
            ResourceLifecycle::Live,
            Some(crate::network::AwsNetworkController::mock_ready(
                "vpc-default",
                1,
            )),
        )
        .await;
        assert!(
            matches!(scope, Some(AwsNetworkScope::Vpc { ref vpc_id, .. }) if vpc_id == "vpc-default"),
            "{scope:?}"
        );
    }
}

#[cfg(test)]
#[path = "aws_boundary_tests.rs"]
mod boundary_tests;

#[cfg(test)]
#[path = "aws_policy_quota_tests.rs"]
mod policy_quota_tests;
