use alien_error::{AlienError, Context, IntoAlienError};
use alien_macros::controller;
use alien_permissions::aws_resource_policies::aws_prefixed_resource_name;
use std::time::Duration;
use tracing::{debug, info};

use crate::core::ResourceControllerContext;
use crate::core::ResourcePermissionsHelper;
use crate::error::{ErrorData, Result};
use alien_aws_clients::ssm::{
    DescribeParametersRequest, DescribeParametersResponse, ParameterMetadata, ParameterStringFilter,
};
use alien_core::{
    AwsParameterStoreVaultHeartbeatData, HeartbeatBackend, ObservedHealth, Platform,
    ProviderLifecycleState, ResourceHeartbeat, ResourceHeartbeatData, ResourceOutputs,
    ResourceStatus, Vault, VaultHeartbeatData, VaultHeartbeatStatus, VaultOutputs,
};
use chrono::{DateTime, Utc};

/// AWS Vault controller.
///
/// AWS SSM Parameter Store implicitly exists in every AWS account and region.
/// This controller simply sets up the vault reference without creating any infrastructure.
/// The vault represents a namespace prefix for SecureString parameters in SSM.
#[controller]
pub struct AwsVaultController {
    /// Revision of the vault grants successfully applied by setup.
    #[serde(default)]
    pub(crate) permissions_revision: Option<String>,
    /// AWS account ID for generating the Secrets Manager reference
    pub(crate) account_id: Option<String>,
    /// The AWS region for this vault
    pub(crate) region: Option<String>,
    /// The vault prefix (resource id)
    pub(crate) vault_prefix: Option<String>,
    /// Role the machine agent reads host daemons' secrets with, recorded when setup created it.
    #[serde(default)]
    pub(crate) daemon_secrets_role_arn: Option<String>,
}

impl AwsVaultController {
    /// See [`alien_core::DAEMON_SECRETS_PROFILE`].
    pub fn daemon_secrets_role_arn(&self) -> Option<&str> {
        self.daemon_secrets_role_arn.as_deref()
    }
}

#[controller]
impl AwsVaultController {
    // ─────────────── CREATE FLOW ──────────────────────────────
    #[flow_entry(Create)]
    #[handler(
        state = CreateStart,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn create_start(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<HandlerAction> {
        let aws_cfg = ctx.get_aws_config()?;
        let config = ctx.desired_resource_config::<Vault>()?;

        info!(
            vault_id = %config.id,
            region = %aws_cfg.region,
            "Setting up AWS SSM Parameter Store vault reference"
        );

        let account_id = aws_cfg.account_id.to_string();
        let vault_prefix = aws_prefixed_resource_name(ctx.resource_prefix, &config.id);
        // Recorded before the grants, which can wait on a role that isn't ready yet: the
        // permissions boundary names this vault by its recorded prefix while it waits.
        self.vault_prefix = Some(vault_prefix.clone());

        // Record the name before any AWS write. The permissions boundary names this vault's
        // parameters from the recorded prefix, and every step that builds it, including the
        // retry of a failed permissions step, reads it from the saved state.
        self.vault_prefix = Some(vault_prefix);
        self.account_id = Some(account_id);
        self.region = Some(aws_cfg.region.clone());

        Ok(HandlerAction::Continue {
            state: ApplyingResourcePermissions,
            suggested_delay: None,
        })
    }

    #[handler(
        state = ApplyingResourcePermissions,
        on_failure = CreateFailed,
        status = ResourceStatus::Provisioning,
    )]
    async fn applying_resource_permissions(
        &mut self,
        ctx: &ResourceControllerContext<'_>,
    ) -> Result<HandlerAction> {
        let config = ctx.desired_resource_config::<Vault>()?;
        let vault_prefix = self.vault_prefix.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Vault prefix missing while applying permissions".to_string(),
                resource_id: Some(config.id.clone()),
            })
        })?;

        ResourcePermissionsHelper::apply_aws_resource_scoped_permissions(
            ctx,
            &config.id,
            &vault_prefix,
            "vault",
        )
        .await?;
        ResourcePermissionsHelper::remove_stale_aws_resource_scoped_permissions(
            ctx, &config.id, "vault",
        )
        .await?;
        if ResourcePermissionsHelper::resource_is_setup_owned(ctx, &config.id)? {
            self.permissions_revision = Some(super::permissions_revision(ctx)?);
        }

        info!(
            vault_id = %config.id,
            vault_prefix = %vault_prefix,
            "AWS SSM Parameter Store vault is ready (implicitly exists)"
        );

        Ok(HandlerAction::Continue {
            state: Ready,
            suggested_delay: None,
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
        let config = ctx.desired_resource_config::<Vault>()?;

        let vault_prefix = self.vault_prefix.as_deref().ok_or_else(|| {
            AlienError::new(ErrorData::ResourceConfigInvalid {
                message: "Vault prefix missing during permission update".to_string(),
                resource_id: Some(config.id.clone()),
            })
        })?;

        // The namespace needs no update, but a new consumer or changed grant
        // still needs its setup-owned policy, and a dropped grant needs its
        // policy removed. The helpers enforce setup authority; IAM policy
        // upserts and deletes that tolerate NotFound make the whole permission
        // phase safe to resume. The revision is recorded only after both.
        ResourcePermissionsHelper::apply_aws_resource_scoped_permissions(
            ctx,
            &config.id,
            vault_prefix,
            "vault",
        )
        .await?;
        ResourcePermissionsHelper::remove_stale_aws_resource_scoped_permissions(
            ctx, &config.id, "vault",
        )
        .await?;

        if ResourcePermissionsHelper::resource_is_setup_owned(ctx, &config.id)? {
            self.permissions_revision = Some(super::permissions_revision(ctx)?);
        }
        info!(vault_id = %config.id, "AWS vault permissions reconciled");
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
        let config = ctx.desired_resource_config::<Vault>()?;

        info!(
            vault_id = %config.id,
            "Deleting AWS SSM Parameter Store vault reference (no infrastructure to delete)"
        );

        // Clear stored values
        self.account_id = None;
        self.region = None;
        self.vault_prefix = None;

        Ok(HandlerAction::Continue {
            state: Deleted,
            suggested_delay: None,
        })
    }

    // ─────────────── READY STATE ──────────────────────────────
    #[handler(
        state = Ready,
        on_failure = RefreshFailed,
        status = ResourceStatus::Running,
    )]
    async fn ready(&mut self, ctx: &ResourceControllerContext<'_>) -> Result<HandlerAction> {
        let aws_cfg = ctx.get_aws_config()?;
        let config = ctx.desired_resource_config::<Vault>()?;

        // Heartbeat check: verify stored account/region haven't drifted
        if let (Some(stored_account_id), Some(stored_region)) = (&self.account_id, &self.region) {
            // Check for configuration drift
            if stored_account_id != &aws_cfg.account_id.to_string() {
                return Err(AlienError::new(ErrorData::ResourceDrift {
                    resource_id: config.id.clone(),
                    message: format!(
                        "AWS account ID changed from {} to {}",
                        stored_account_id, aws_cfg.account_id
                    ),
                }));
            }

            if stored_region != &aws_cfg.region {
                return Err(AlienError::new(ErrorData::ResourceDrift {
                    resource_id: config.id.clone(),
                    message: format!(
                        "AWS region changed from {} to {}",
                        stored_region, aws_cfg.region
                    ),
                }));
            }

            debug!(account_id=%stored_account_id, region=%stored_region, "AWS SSM Parameter Store vault heartbeat check passed");
        }

        if let Some(vault_prefix) = &self.vault_prefix {
            let client = ctx.service_provider.get_aws_ssm_client(aws_cfg).await?;
            let response = client
                .describe_parameters(DescribeParametersRequest {
                    parameter_filters: Some(vec![ParameterStringFilter {
                        key: "Name".to_string(),
                        option: Some("BeginsWith".to_string()),
                        values: Some(vec![vault_prefix.clone()]),
                    }]),
                    max_results: Some(50),
                    next_token: None,
                })
                .await
                .context(ErrorData::CloudPlatformError {
                    message: format!(
                        "Failed to describe SSM Parameter Store metadata for prefix '{}'",
                        vault_prefix
                    ),
                    resource_id: Some(config.id.clone()),
                })?;

            emit_aws_parameter_store_vault_heartbeat(
                ctx,
                &config.id,
                &aws_cfg.account_id.to_string(),
                &aws_cfg.region,
                vault_prefix,
                response,
            );
        }

        Ok(HandlerAction::Continue {
            state: Ready,
            suggested_delay: Some(Duration::from_secs(30)),
        })
    }

    // ─────────────── TERMINAL STATES ──────────────────────────
    terminal_state!(
        state = CreateFailed,
        status = ResourceStatus::ProvisionFailed
    );
    terminal_state!(state = UpdateFailed, status = ResourceStatus::UpdateFailed);
    terminal_state!(state = DeleteFailed, status = ResourceStatus::DeleteFailed);
    terminal_state!(
        state = RefreshFailed,
        status = ResourceStatus::RefreshFailed
    );
    terminal_state!(state = Deleted, status = ResourceStatus::Deleted);

    fn needs_update(&self, ctx: &ResourceControllerContext<'_>) -> Result<bool> {
        if ctx.initial_setup_authority != alien_core::InitialSetupAuthority::DirectSetup
            || !ResourcePermissionsHelper::resource_is_setup_owned(ctx, ctx.desired_config.id())?
        {
            return Ok(false);
        }
        Ok(
            self.permissions_revision.as_deref()
                != Some(super::permissions_revision(ctx)?.as_str()),
        )
    }

    fn build_outputs(&self) -> Option<ResourceOutputs> {
        if let (Some(account_id), Some(region)) = (&self.account_id, &self.region) {
            let vault_id = format!("{}:{}", account_id, region);
            Some(ResourceOutputs::new(VaultOutputs { vault_id }))
        } else {
            None
        }
    }

    fn get_binding_params(&self) -> Result<Option<serde_json::Value>> {
        use alien_core::bindings::VaultBinding;

        if let Some(vault_prefix) = &self.vault_prefix {
            let binding = VaultBinding::parameter_store(vault_prefix.clone());

            Ok(Some(
                serde_json::to_value(binding).into_alien_error().context(
                    ErrorData::ResourceStateSerializationFailed {
                        resource_id: "binding".to_string(),
                        message: "Failed to serialize binding parameters".to_string(),
                    },
                )?,
            ))
        } else {
            Ok(None)
        }
    }
}

fn emit_aws_parameter_store_vault_heartbeat(
    ctx: &ResourceControllerContext<'_>,
    resource_id: &str,
    account_id: &str,
    region: &str,
    prefix: &str,
    response: DescribeParametersResponse,
) {
    let parameters = response.parameters.unwrap_or_default();
    let has_more_parameters = response.next_token.is_some();
    let sampled_parameter_count = parameters.len() as u32;
    let latest_modified_at = latest_modified_at(&parameters);

    ctx.emit_heartbeat(ResourceHeartbeat {
        deployment_id: None,
        resource_id: resource_id.to_string(),
        resource_type: Vault::RESOURCE_TYPE,
        controller_platform: Platform::Aws,
        backend: HeartbeatBackend::Aws,
        observed_at: Utc::now(),
        data: ResourceHeartbeatData::Vault(VaultHeartbeatData::AwsParameterStore(
            AwsParameterStoreVaultHeartbeatData {
                status: VaultHeartbeatStatus {
                    health: ObservedHealth::Healthy,
                    lifecycle: ProviderLifecycleState::Running,
                    message: Some(format!(
                        "SSM Parameter Store metadata sample for prefix '{}' is reachable",
                        prefix
                    )),
                    stale: false,
                    partial: has_more_parameters,
                    collection_issues: vec![],
                },
                account_id: account_id.to_string(),
                region: region.to_string(),
                prefix: prefix.to_string(),
                parameter_metadata_sampled: true,
                sampled_parameter_count: Some(sampled_parameter_count),
                sampled_secure_string_count: Some(count_parameter_type(
                    &parameters,
                    "SecureString",
                )),
                sampled_string_count: Some(count_parameter_type(&parameters, "String")),
                sampled_string_list_count: Some(count_parameter_type(&parameters, "StringList")),
                sampled_advanced_tier_count: Some(count_parameter_tier(&parameters, "Advanced")),
                sampled_kms_key_metadata_present_count: Some(
                    parameters
                        .iter()
                        .filter(|parameter| parameter.key_id.is_some())
                        .count() as u32,
                ),
                latest_modified_at,
                has_more_parameters: Some(has_more_parameters),
            },
        )),
        raw: vec![],
    });
}

fn count_parameter_type(parameters: &[ParameterMetadata], parameter_type: &str) -> u32 {
    parameters
        .iter()
        .filter(|parameter| parameter.parameter_type.as_deref() == Some(parameter_type))
        .count() as u32
}

fn count_parameter_tier(parameters: &[ParameterMetadata], tier: &str) -> u32 {
    parameters
        .iter()
        .filter(|parameter| parameter.tier.as_deref() == Some(tier))
        .count() as u32
}

fn latest_modified_at(parameters: &[ParameterMetadata]) -> Option<DateTime<Utc>> {
    parameters
        .iter()
        .filter_map(|parameter| {
            parameter
                .last_modified_date
                .and_then(aws_epoch_seconds_to_utc)
        })
        .max()
}

fn aws_epoch_seconds_to_utc(seconds: f64) -> Option<DateTime<Utc>> {
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }

    let secs = seconds.trunc() as i64;
    let nanos = (seconds.fract() * 1_000_000_000.0).round() as u32;
    DateTime::<Utc>::from_timestamp(secs, nanos.min(999_999_999))
}

#[cfg(test)]
mod permission_update_tests {
    use super::*;
    use crate::core::{
        MockPlatformServiceProvider, ResourceController, StackExecutor, StackResourceStateExt,
    };
    use crate::service_account::AwsServiceAccountController;
    use alien_aws_clients::{
        iam::{ListRolePoliciesResponse, ListRolePoliciesResult, MockIamApi, PolicyNames},
        AwsClientConfigExt as _,
    };
    use alien_client_core::ErrorData as CloudError;
    use alien_core::permissions::{
        ManagementPermissions, PermissionProfile, PermissionSetReference,
    };
    use alien_core::{
        AwsClientConfig, ClientConfig, DeploymentConfig, EnvironmentVariablesSnapshot,
        ExternalBindings, InitialSetupAuthority, Resource, ResourceLifecycle, ResourceRef,
        ServiceAccount, Stack, StackResourceState, StackSettings, StackState,
    };
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    const CONSUMER_ROLE: &str = "test-consumer-sa";
    const FORMER_ROLE: &str = "test-former-sa";
    const READ_POLICY: &str = "deployment-secrets-vault-data-read";
    /// The read grant's name on roles set up before the policy rename.
    const LEGACY_READ_POLICY: &str = "alien-secrets-vault-data-read";

    /// Which IAM response the fake loses or refuses.
    #[derive(Clone, Copy, PartialEq)]
    enum Fault {
        None,
        /// The first PutRolePolicy commits, then the response is lost.
        LoseFirstPut,
        /// The first DeleteRolePolicy commits, then the response is lost.
        LoseFirstDelete,
        /// Setup credentials cannot delete inline policies.
        DenyDelete,
    }

    /// In-memory IAM inline policies (role -> name -> document) plus a call log.
    #[derive(Default)]
    struct Iam {
        roles: BTreeMap<String, BTreeMap<String, String>>,
        calls: Vec<String>,
    }

    impl Iam {
        fn policies(&self, role: &str) -> Vec<String> {
            self.roles
                .get(role)
                .map(|policies| policies.keys().cloned().collect())
                .unwrap_or_default()
        }

        fn count(&self, prefix: &str) -> usize {
            self.calls.iter().filter(|c| c.starts_with(prefix)).count()
        }
    }

    fn assert_read_policy(document: &str, vault_prefix: &str) {
        let policy: serde_json::Value = serde_json::from_str(document).unwrap();
        assert!(policy["Statement"]
            .as_array()
            .unwrap()
            .iter()
            .any(|statement| {
                statement["Action"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|action| action == "ssm:GetParameter")
                    && statement["Resource"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|resource| {
                            resource
                                .as_str()
                                .unwrap()
                                .ends_with(&format!(":parameter/{vault_prefix}-*"))
                        })
            }));
    }

    fn fake_iam(iam: Arc<Mutex<Iam>>, fault: Fault, vault_prefix: &str) -> MockIamApi {
        let mut mock = MockIamApi::new();
        let put = iam.clone();
        let vault_prefix = vault_prefix.to_string();
        mock.expect_put_role_policy()
            .returning(move |role, name, document| {
                assert_eq!(role, CONSUMER_ROLE);
                assert!(name == READ_POLICY || name == LEGACY_READ_POLICY, "{name}");
                assert_read_policy(document, &vault_prefix);
                let mut iam = put.lock().unwrap();
                iam.calls.push(format!("put {role} {name}"));
                iam.roles
                    .entry(role.to_string())
                    .or_default()
                    .insert(name.to_string(), document.to_string());
                if fault == Fault::LoseFirstPut && iam.count("put ") == 1 {
                    return Err(AlienError::new(CloudError::HttpRequestFailed {
                        message: "Connection closed after the policy write".to_string(),
                    }));
                }
                Ok(())
            });
        let list = iam.clone();
        mock.expect_list_role_policies().returning(move |role| {
            let mut iam = list.lock().unwrap();
            iam.calls.push(format!("list {role}"));
            Ok(ListRolePoliciesResponse {
                list_role_policies_result: ListRolePoliciesResult {
                    policy_names: Some(PolicyNames {
                        member: iam.policies(role),
                    }),
                    is_truncated: Some(false),
                    marker: None,
                },
            })
        });
        mock.expect_delete_role_policy()
            .returning(move |role, name| {
                let mut iam = iam.lock().unwrap();
                iam.calls.push(format!("delete {role} {name}"));
                if fault == Fault::DenyDelete {
                    return Err(AlienError::new(CloudError::RemoteAccessDenied {
                        resource_type: "IAM role policy".to_string(),
                        resource_name: name.to_string(),
                    }));
                }
                let removed = iam
                    .roles
                    .get_mut(role)
                    .and_then(|policies| policies.remove(name));
                if removed.is_none() {
                    return Err(AlienError::new(CloudError::RemoteResourceNotFound {
                        resource_type: "IAM role policy".to_string(),
                        resource_name: name.to_string(),
                    }));
                }
                if fault == Fault::LoseFirstDelete && iam.count("delete ") == 1 {
                    return Err(AlienError::new(CloudError::HttpRequestFailed {
                        message: "Connection closed after the policy delete".to_string(),
                    }));
                }
                Ok(())
            });
        mock
    }

    /// Trust generated for a service account with no workload principals.
    const DEFAULT_TRUST_POLICY: &str = r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Principal":{"Service":"lambda.amazonaws.com"},"Action":"sts:AssumeRole"}]}"#;

    fn ready_service_account(state: &mut StackState, account: ServiceAccount, role: &str) {
        let mut controller = AwsServiceAccountController::mock_ready(role);
        // Model a role whose trust is already applied. A missing trust
        // checkpoint would instead schedule legacy trust repair.
        controller.assume_role_policy = Some(DEFAULT_TRUST_POLICY.to_string());
        let id = account.id.clone();
        let mut account_state = StackResourceState::new_pending(
            ServiceAccount::RESOURCE_TYPE.to_string(),
            Resource::new(account),
            Some(ResourceLifecycle::Frozen),
            vec![],
        );
        account_state.status = ResourceStatus::Running;
        account_state.outputs = controller.get_outputs();
        account_state
            .set_internal_controller(Some(Box::new(controller)))
            .unwrap();
        state.resources.insert(id, account_state);
    }

    // `consumer` reads the vault. `former` is a profile with no vault grant,
    // e.g. one whose grant a release removed. Roles start with `existing`.
    fn fixture(
        lifecycle: ResourceLifecycle,
        authority: InitialSetupAuthority,
        fault: Fault,
        existing: &[(&str, &str)],
    ) -> (StackExecutor, StackState, Arc<Mutex<Iam>>) {
        fixture_with_removed_profile()
            .lifecycle(lifecycle)
            .authority(authority)
            .fault(fault)
            .existing(existing)
            .remove_consumer(false)
            .call()
    }

    #[bon::builder]
    fn fixture_with_removed_profile(
        lifecycle: ResourceLifecycle,
        authority: InitialSetupAuthority,
        fault: Fault,
        existing: &[(&str, &str)],
        remove_consumer: bool,
        /// Grant the consumer every vault through its `"*"` entry instead of naming this one.
        #[builder(default)]
        wildcard_grant: bool,
        #[builder(default = "test-secrets")] vault_prefix: &str,
        /// The name the `"*"` grant uses for the read set; it may be an alias.
        #[builder(default = "vault/data-read")]
        wildcard_set: &str,
        /// The vault has not been created: setup is about to run its first step.
        #[builder(default)]
        fresh_vault: bool,
    ) -> (StackExecutor, StackState, Arc<Mutex<Iam>>) {
        let iam = Arc::new(Mutex::new(Iam::default()));
        for (role, name) in existing {
            iam.lock()
                .unwrap()
                .roles
                .entry(role.to_string())
                .or_default()
                .insert(name.to_string(), "{}".to_string());
        }
        let mock = Arc::new(fake_iam(iam.clone(), fault, vault_prefix));
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(mock.clone()));
        let vault = Vault::new("secrets".to_string()).build();
        let consumer_profile = if wildcard_grant {
            PermissionProfile::new().global([wildcard_set])
        } else {
            PermissionProfile::new().resource("secrets", ["vault/data-read"])
        };
        // As the stack processor builds it, the `"*"` sets become the role's stack-level policy.
        let consumer = if wildcard_grant {
            ServiceAccount::from_permission_profile(
                "consumer-sa".to_string(),
                &consumer_profile,
                |name| alien_permissions::get_permission_set(name).cloned(),
            )
            .unwrap()
        } else {
            ServiceAccount::new("consumer-sa".to_string()).build()
        };
        let former = ServiceAccount::new("former-sa".to_string()).build();
        let mut stack = Stack::new("test".to_string())
            .add_with_dependencies(
                vault.clone(),
                lifecycle,
                vec![ResourceRef::new(
                    ServiceAccount::RESOURCE_TYPE,
                    "consumer-sa",
                )],
            )
            .add(consumer.clone(), ResourceLifecycle::Frozen)
            .add(former.clone(), ResourceLifecycle::Frozen)
            .permission("consumer", consumer_profile)
            .permission("former", PermissionProfile::new())
            .build();
        if remove_consumer {
            stack.permissions.profiles.remove("consumer");
        }
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(ExternalBindings::default())
            .allow_frozen_changes(true)
            .build();
        let executor =
            StackExecutor::builder(&stack, ClientConfig::Aws(Box::new(AwsClientConfig::mock())))
                .deployment_config(&config)
                .service_provider(Arc::new(provider))
                .initial_setup_authority(authority)
                .step_running_resources(false)
                .build()
                .unwrap();
        let mut state = StackState::with_resource_prefix(Platform::Aws, "test".to_string());
        let controller = AwsVaultController {
            state: AwsVaultState::Ready,
            account_id: Some("123456789012".to_string()),
            region: Some("us-east-1".to_string()),
            vault_prefix: Some(vault_prefix.to_string()),
            ..Default::default()
        };
        let mut vault_state = StackResourceState::new_pending(
            Vault::RESOURCE_TYPE.to_string(),
            Resource::new(vault),
            Some(lifecycle),
            vec![ResourceRef::new(
                ServiceAccount::RESOURCE_TYPE,
                "consumer-sa",
            )],
        );
        if !fresh_vault {
            vault_state.dependencies = vec![];
            vault_state.status = ResourceStatus::Running;
            vault_state.outputs = controller.get_outputs();
            vault_state
                .set_internal_controller(Some(Box::new(controller)))
                .unwrap();
        }
        state.resources.insert("secrets".to_string(), vault_state);
        // The newly created role is ready, but the existing vault has not yet
        // recorded its new dependency or installed its read policy.
        ready_service_account(&mut state, consumer, CONSUMER_ROLE);
        ready_service_account(&mut state, former, FORMER_ROLE);
        (executor, state, iam)
    }

    fn set_revision(state: &mut StackState, revision: &str) {
        let resource = state.resources.get_mut("secrets").unwrap();
        let mut controller = resource
            .get_internal_controller_typed::<AwsVaultController>()
            .unwrap();
        controller.permissions_revision = Some(revision.to_string());
        resource
            .set_internal_controller(Some(Box::new(controller)))
            .unwrap();
    }

    fn revision(state: &StackState) -> Option<String> {
        state.resources["secrets"]
            .get_internal_controller_typed::<AwsVaultController>()
            .unwrap()
            .permissions_revision
    }

    fn reload(state: &StackState) -> StackState {
        serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap()
    }

    /// Exercises the existing-vault update through the real executor and IAM
    /// client. The cloud runner owns the isolated role and parameter fixtures
    /// and verifies GetParameter using freshly assumed consumer credentials.
    #[tokio::test]
    #[ignore = "requires isolated AWS role fixtures from the live test runner"]
    async fn live_permission_only_update_reconciles_existing_vault() {
        let prefix = std::env::var("ALIEN_TEST_VAULT_PREFIX").unwrap();
        assert!(prefix.starts_with("e2e-"), "use a task-owned test prefix");
        let account_id = std::env::var("AWS_TARGET_ACCOUNT_ID").unwrap();
        let region = std::env::var("AWS_TARGET_REGION").unwrap();
        let role_name = format!("{prefix}-consumer-sa");
        let role_arn = format!("arn:aws:iam::{account_id}:role/{role_name}");
        let vault = Vault::new("secrets".to_string()).build();
        let account = ServiceAccount::new("consumer-sa".to_string()).build();
        let dependencies = vec![ResourceRef::new(
            ServiceAccount::RESOURCE_TYPE,
            "consumer-sa",
        )];
        let stack = Stack::new("permission-update".to_string())
            .add_with_dependencies(
                vault.clone(),
                ResourceLifecycle::Frozen,
                dependencies.clone(),
            )
            .add(account.clone(), ResourceLifecycle::Frozen)
            .permission(
                "consumer",
                PermissionProfile::new().resource("secrets", ["vault/data-read"]),
            )
            .build();
        let config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(ExternalBindings::default())
            .allow_frozen_changes(true)
            .build();
        let aws = AwsClientConfig {
            account_id: account_id.clone(),
            region: region.clone(),
            credentials: alien_core::AwsCredentials::AccessKeys {
                access_key_id: std::env::var("AWS_TARGET_ACCESS_KEY_ID").unwrap(),
                secret_access_key: std::env::var("AWS_TARGET_SECRET_ACCESS_KEY").unwrap(),
                session_token: std::env::var("AWS_TARGET_SESSION_TOKEN").ok(),
            },
            service_overrides: None,
        };
        let executor = StackExecutor::builder(&stack, ClientConfig::Aws(Box::new(aws)))
            .deployment_config(&config)
            .initial_setup_authority(InitialSetupAuthority::DirectSetup)
            .step_running_resources(false)
            .build()
            .unwrap();
        let mut state = StackState::with_resource_prefix(Platform::Aws, prefix.clone());
        let controller = AwsVaultController {
            state: AwsVaultState::Ready,
            account_id: Some(account_id),
            region: Some(region),
            vault_prefix: Some(format!("{prefix}-secrets")),
            ..Default::default()
        };
        let mut resource = StackResourceState::new_pending(
            Vault::RESOURCE_TYPE.to_string(),
            Resource::new(vault),
            Some(ResourceLifecycle::Frozen),
            dependencies,
        );
        resource.status = ResourceStatus::Running;
        resource.outputs = controller.get_outputs();
        resource
            .set_internal_controller(Some(Box::new(controller)))
            .unwrap();
        state.resources.insert("secrets".to_string(), resource);
        let controller: AwsServiceAccountController = serde_json::from_value(serde_json::json!({
            "state": "ready", "roleName": role_name, "roleArn": role_arn,
            "stackPermissionsApplied": true, "internalStayCount": null,
            // The runner owns this role's trust; record it as applied so the
            // update exercises only the vault grant.
            "assumeRolePolicy": DEFAULT_TRUST_POLICY,
        }))
        .unwrap();
        let mut resource = StackResourceState::new_pending(
            ServiceAccount::RESOURCE_TYPE.to_string(),
            Resource::new(account),
            Some(ResourceLifecycle::Frozen),
            vec![],
        );
        resource.status = ResourceStatus::Running;
        resource.outputs = controller.get_outputs();
        resource
            .set_internal_controller(Some(Box::new(controller)))
            .unwrap();
        state.resources.insert("consumer-sa".to_string(), resource);
        assert!(executor
            .plan(&state)
            .unwrap()
            .updates
            .contains_key("secrets"));
        let state = executor.step(state).await.unwrap().next_state;
        assert_eq!(state.resources["secrets"].status, ResourceStatus::Running);
        assert!(!executor
            .plan(&state)
            .unwrap()
            .updates
            .contains_key("secrets"));
    }

    /// A new vault whose grants wait on a role that isn't ready yet: the management controller
    /// rebuilds the permissions boundary on that wait, and the boundary names the vault by the
    /// prefix it recorded.
    #[tokio::test]
    async fn a_vault_waiting_on_its_consumer_role_records_its_prefix() {
        let (executor, mut state, _iam) = fixture(
            ResourceLifecycle::Frozen,
            InitialSetupAuthority::DirectSetup,
            Fault::None,
            &[],
        );
        state.resources.insert(
            "secrets".to_string(),
            StackResourceState::new_pending(
                Vault::RESOURCE_TYPE.to_string(),
                Resource::new(Vault::new("secrets".to_string()).build()),
                Some(ResourceLifecycle::Frozen),
                vec![],
            ),
        );
        // The consumer's role has not recorded its name yet, as when it is still being created.
        let account = state.resources.get_mut("consumer-sa").unwrap();
        let mut role = account
            .get_internal_controller_typed::<AwsServiceAccountController>()
            .unwrap();
        role.role_name = None;
        account
            .set_internal_controller(Some(Box::new(role)))
            .unwrap();
        let state = executor.step(state).await.unwrap().next_state;
        let vault = &state.resources["secrets"];
        assert_ne!(
            vault.status,
            ResourceStatus::Running,
            "the vault should still wait"
        );
        assert!(vault.error.is_none(), "{:?}", vault.error);
        let controller = vault
            .get_internal_controller_typed::<AwsVaultController>()
            .unwrap();
        assert_eq!(controller.vault_prefix.as_deref(), Some("test-secrets"));
    }

    #[tokio::test]
    async fn setup_update_grants_existing_vault_access_to_consumer() {
        let (executor, state, iam) = fixture(
            ResourceLifecycle::Frozen,
            InitialSetupAuthority::DirectSetup,
            Fault::None,
            &[],
        );
        assert!(executor
            .plan(&state)
            .unwrap()
            .updates
            .contains_key("secrets"));
        let state = executor.step(state).await.unwrap().next_state;
        assert_eq!(state.resources["secrets"].status, ResourceStatus::Running);
        let iam = iam.lock().unwrap();
        assert_eq!(iam.count("put "), 1);
        assert_eq!(iam.policies(CONSUMER_ROLE), vec![READ_POLICY]);
        assert_eq!(iam.count("delete "), 0);
        // Repeating setup does not schedule another update after convergence.
        assert!(!executor
            .plan(&state)
            .unwrap()
            .updates
            .contains_key("secrets"));
    }

    #[tokio::test]
    async fn permission_only_update_reconciles_and_then_converges() {
        let (executor, mut state, iam) = fixture(
            ResourceLifecycle::Frozen,
            InitialSetupAuthority::DirectSetup,
            Fault::None,
            &[],
        );
        state.resources.get_mut("secrets").unwrap().dependencies = vec![ResourceRef::new(
            ServiceAccount::RESOURCE_TYPE,
            "consumer-sa",
        )];
        set_revision(&mut state, "previous-grants");
        assert!(executor
            .plan(&state)
            .unwrap()
            .updates
            .contains_key("secrets"));
        let state = executor.step(state).await.unwrap().next_state;
        assert_eq!(state.resources["secrets"].status, ResourceStatus::Running);
        assert_eq!(iam.lock().unwrap().count("put "), 1);
        assert!(!executor
            .plan(&state)
            .unwrap()
            .updates
            .contains_key("secrets"));
    }

    #[tokio::test]
    async fn removed_grants_delete_only_this_vaults_stale_policies() {
        let (executor, mut state, iam) = fixture(
            ResourceLifecycle::Frozen,
            InitialSetupAuthority::DirectSetup,
            Fault::None,
            &[
                // `former` lost its read grant.
                (FORMER_ROLE, READ_POLICY),
                // `consumer` lost write but keeps read.
                (CONSUMER_ROLE, READ_POLICY),
                (CONSUMER_ROLE, "alien-secrets-vault-data-write"),
                // Not owned by this vault: another vault, an unregistered set
                // name, and a policy that only shares the prefix.
                (FORMER_ROLE, "alien-other-vault-data-read"),
                (FORMER_ROLE, "alien-secrets-custom"),
                (FORMER_ROLE, "alien-secrets-vault-data-read-extra"),
            ],
        );
        set_revision(&mut state, "previous-grants");
        assert!(executor
            .plan(&state)
            .unwrap()
            .updates
            .contains_key("secrets"));
        let state = executor.step(state).await.unwrap().next_state;
        assert_eq!(state.resources["secrets"].status, ResourceStatus::Running);
        {
            let iam = iam.lock().unwrap();
            assert_eq!(
                iam.policies(FORMER_ROLE),
                vec![
                    "alien-other-vault-data-read",
                    "alien-secrets-custom",
                    "alien-secrets-vault-data-read-extra",
                ]
            );
            assert_eq!(iam.policies(CONSUMER_ROLE), vec![READ_POLICY]);
            assert_eq!(iam.count("delete "), 2);
        }
        assert_ne!(revision(&state).as_deref(), Some("previous-grants"));
        // The recorded revision is the converged one: nothing is rescheduled.
        assert!(!executor
            .plan(&state)
            .unwrap()
            .updates
            .contains_key("secrets"));
    }

    /// Roles set up before the policy rename hold their grants as `alien-*`. A role keeps the
    /// name it holds (rewriting it under the new name would hold the grant twice against the
    /// inline quota), and a grant a release removed is revoked under its previous name too.
    #[tokio::test]
    async fn grants_held_under_their_previous_names_are_kept_or_revoked_there() {
        let (executor, mut state, iam) = fixture(
            ResourceLifecycle::Frozen,
            InitialSetupAuthority::DirectSetup,
            Fault::None,
            &[
                (FORMER_ROLE, LEGACY_READ_POLICY),
                (CONSUMER_ROLE, LEGACY_READ_POLICY),
            ],
        );
        set_revision(&mut state, "previous-grants");
        let state = executor.step(state).await.unwrap().next_state;
        assert_eq!(state.resources["secrets"].status, ResourceStatus::Running);
        let iam = iam.lock().unwrap();
        assert_eq!(iam.policies(CONSUMER_ROLE), vec![LEGACY_READ_POLICY]);
        assert!(iam.policies(FORMER_ROLE).is_empty());
        assert!(
            iam.calls
                .iter()
                .any(|call| call == &format!("put {CONSUMER_ROLE} {LEGACY_READ_POLICY}")),
            "calls: {:?}",
            iam.calls
        );
        assert!(!iam.calls.iter().any(|call| call.contains(READ_POLICY)));
    }

    /// A `"*"` grant is already written on the role as its stack-level policy. Writing it again
    /// per vault only adds to the role's 10,240-character inline policy quota.
    #[tokio::test]
    async fn wildcard_grant_is_left_to_the_stack_level_policy() {
        let (executor, state, iam) = fixture_with_removed_profile()
            .lifecycle(ResourceLifecycle::Frozen)
            .authority(InitialSetupAuthority::DirectSetup)
            .fault(Fault::None)
            .existing(&[])
            .remove_consumer(false)
            .wildcard_grant(true)
            .call();
        assert!(executor
            .plan(&state)
            .unwrap()
            .updates
            .contains_key("secrets"));
        let state = executor.step(state).await.unwrap().next_state;
        assert_eq!(state.resources["secrets"].status, ResourceStatus::Running);
        let iam = iam.lock().unwrap();
        assert_eq!(iam.count("put "), 0, "calls: {:?}", iam.calls);
        assert!(iam.policies(CONSUMER_ROLE).is_empty());
        assert_eq!(iam.count("delete "), 0);
        assert!(!executor
            .plan(&state)
            .unwrap()
            .updates
            .contains_key("secrets"));
    }

    /// A set named by its alias resolves to the same set the stack-level policy holds.
    #[tokio::test]
    async fn aliased_wildcard_grant_is_left_to_the_stack_level_policy() {
        let (executor, state, iam) = fixture_with_removed_profile()
            .lifecycle(ResourceLifecycle::Frozen)
            .authority(InitialSetupAuthority::DirectSetup)
            .fault(Fault::None)
            .existing(&[])
            .remove_consumer(false)
            .wildcard_grant(true)
            .wildcard_set("vault/data_read")
            .call();
        let state = executor.step(state).await.unwrap().next_state;
        assert_eq!(state.resources["secrets"].status, ResourceStatus::Running);
        let iam = iam.lock().unwrap();
        assert_eq!(iam.count("put "), 0, "calls: {:?}", iam.calls);
        assert!(iam.policies(CONSUMER_ROLE).is_empty());
    }

    /// The stack-level policy reaches only names under the stack prefix, so a vault outside it
    /// still needs its own policy for the same `"*"` grant.
    #[tokio::test]
    async fn wildcard_grant_outside_the_stack_prefix_keeps_its_resource_policy() {
        let (executor, state, iam) = fixture_with_removed_profile()
            .lifecycle(ResourceLifecycle::Frozen)
            .authority(InitialSetupAuthority::DirectSetup)
            .fault(Fault::None)
            .existing(&[])
            .remove_consumer(false)
            .wildcard_grant(true)
            .vault_prefix("customer-secrets")
            .call();
        let state = executor.step(state).await.unwrap().next_state;
        assert_eq!(state.resources["secrets"].status, ResourceStatus::Running);
        let iam = iam.lock().unwrap();
        assert_eq!(iam.count("put "), 1, "calls: {:?}", iam.calls);
        assert_eq!(iam.policies(CONSUMER_ROLE), vec![READ_POLICY]);
    }

    #[tokio::test]
    async fn removed_profile_revokes_vault_grant_on_retained_service_account() {
        let (executor, mut state, iam) = fixture_with_removed_profile()
            .lifecycle(ResourceLifecycle::Frozen)
            .authority(InitialSetupAuthority::DirectSetup)
            .fault(Fault::None)
            .existing(&[
                (CONSUMER_ROLE, READ_POLICY),
                (CONSUMER_ROLE, "alien-other-vault-data-read"),
            ])
            .remove_consumer(true)
            .call();
        set_revision(&mut state, "previous-grants");
        let state = executor.step(state).await.unwrap().next_state;
        assert_eq!(state.resources["secrets"].status, ResourceStatus::Running);
        let iam = iam.lock().unwrap();
        assert_eq!(
            iam.policies(CONSUMER_ROLE),
            vec!["alien-other-vault-data-read"]
        );
        assert_eq!(iam.count("delete "), 1);
        assert!(!executor
            .plan(&state)
            .unwrap()
            .updates
            .contains_key("secrets"));
    }

    #[tokio::test]
    async fn denied_delete_keeps_the_previous_revision_so_setup_retries() {
        let (executor, mut state, iam) = fixture(
            ResourceLifecycle::Frozen,
            InitialSetupAuthority::DirectSetup,
            Fault::DenyDelete,
            &[(FORMER_ROLE, READ_POLICY)],
        );
        set_revision(&mut state, "previous-grants");
        let state = executor.step(state).await.unwrap().next_state;
        assert_ne!(state.resources["secrets"].status, ResourceStatus::Running);
        let error = state.resources["secrets"]
            .error
            .as_ref()
            .unwrap()
            .to_string();
        assert!(error.contains("iam:DeleteRolePolicy"), "{error}");
        assert_eq!(revision(&state).as_deref(), Some("previous-grants"));
        assert_eq!(iam.lock().unwrap().policies(FORMER_ROLE), vec![READ_POLICY]);
    }

    #[tokio::test]
    async fn lost_delete_response_resumes_and_records_the_revision_once_removed() {
        let (executor, mut state, iam) = fixture(
            ResourceLifecycle::Frozen,
            InitialSetupAuthority::DirectSetup,
            Fault::LoseFirstDelete,
            &[(FORMER_ROLE, READ_POLICY)],
        );
        set_revision(&mut state, "previous-grants");
        let state = executor.step(state).await.unwrap().next_state;
        assert_ne!(state.resources["secrets"].status, ResourceStatus::Running);
        assert!(state.resources["secrets"].error.is_some());
        assert_eq!(revision(&state).as_deref(), Some("previous-grants"));
        // Reload the durable checkpoint and drive the executor's actual retry.
        let state = executor.step(reload(&state)).await.unwrap().next_state;
        assert_eq!(state.resources["secrets"].status, ResourceStatus::Running);
        let iam = iam.lock().unwrap();
        assert!(iam.policies(FORMER_ROLE).is_empty());
        assert_eq!(
            iam.count("delete "),
            1,
            "retry sees the committed delete and does not repeat it"
        );
        assert_ne!(revision(&state).as_deref(), Some("previous-grants"));
        assert!(!executor
            .plan(&state)
            .unwrap()
            .updates
            .contains_key("secrets"));
    }

    #[tokio::test]
    async fn previous_checkpoint_without_revision_reconciles_once() {
        let (executor, mut state, iam) = fixture(
            ResourceLifecycle::Frozen,
            InitialSetupAuthority::DirectSetup,
            Fault::None,
            &[],
        );
        assert!(state
            .resources
            .get_mut("secrets")
            .unwrap()
            .internal_state
            .as_mut()
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("permissionsRevision")
            .is_some());
        let state = executor.step(reload(&state)).await.unwrap().next_state;
        assert_eq!(state.resources["secrets"].status, ResourceStatus::Running);
        assert_eq!(iam.lock().unwrap().count("put "), 1);
        assert!(!executor
            .plan(&state)
            .unwrap()
            .updates
            .contains_key("secrets"));
    }

    #[tokio::test]
    async fn imported_vault_update_refuses_permission_writes() {
        let (executor, state, iam) = fixture(
            ResourceLifecycle::Frozen,
            InitialSetupAuthority::ImportedHandoff,
            Fault::None,
            &[(FORMER_ROLE, READ_POLICY)],
        );
        let state = executor.step(state).await.unwrap().next_state;
        assert_ne!(state.resources["secrets"].status, ResourceStatus::Running);
        assert!(state.resources["secrets"]
            .error
            .as_ref()
            .unwrap()
            .to_string()
            .contains("rerun setup"));
        assert!(iam.lock().unwrap().calls.is_empty());
    }

    #[tokio::test]
    async fn live_vault_update_leaves_setup_owned_iam_untouched() {
        let (executor, state, iam) = fixture(
            ResourceLifecycle::Live,
            InitialSetupAuthority::ImportedHandoff,
            Fault::None,
            &[(FORMER_ROLE, READ_POLICY)],
        );
        let state = executor.step(state).await.unwrap().next_state;
        assert_eq!(state.resources["secrets"].status, ResourceStatus::Running);
        assert!(iam.lock().unwrap().calls.is_empty());
    }

    /// Setup's other resources read the vault's recorded name when they build the
    /// permissions boundary. A first step that fails while writing IAM must already
    /// have recorded it, or the next resource to build the boundary fails for good.
    #[tokio::test]
    async fn a_first_step_that_fails_in_iam_has_already_recorded_the_vault_name() {
        let (executor, state, _iam) = fixture_with_removed_profile()
            .lifecycle(ResourceLifecycle::Frozen)
            .authority(InitialSetupAuthority::DirectSetup)
            .fault(Fault::LoseFirstPut)
            .existing(&[])
            .remove_consumer(false)
            .fresh_vault(true)
            .call();
        // Step until the IAM write fails, as it does when the response is lost.
        let mut state = state;
        for _ in 0..3 {
            state = reload(&executor.step(state).await.unwrap().next_state);
            if state.resources["secrets"].error.is_some() {
                break;
            }
        }
        let vault = &state.resources["secrets"];
        assert_ne!(vault.status, ResourceStatus::Running);
        assert!(vault.error.is_some(), "the IAM write should have failed");

        let stack = Stack::new("test".to_string())
            .add(
                Vault::new("secrets".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .permission(
                "consumer",
                // The grant setup gives a container profile on the secrets vault: an inline
                // set whose resource is named from the vault's recorded prefix.
                PermissionProfile::new().resource(
                    "secrets",
                    [PermissionSetReference::from_inline(
                        serde_json::from_value(serde_json::json!({
                            "id": "vault/machine-workload-secrets-read",
                            "description": "Reads the secret values handed to this profile",
                            "platforms": {"aws": [{
                                "grant": {"actions": ["ssm:GetParameter"]},
                                "binding": {"resource": {"resources": [
                                    "arn:aws:ssm:${awsRegion}:${awsAccountId}:parameter/${resourceName}-hz.consumer.*"
                                ]}}
                            }]}
                        }))
                        .unwrap(),
                    )],
                ),
            )
            .build();
        let context = alien_permissions::PermissionContext::new()
            .with_stack_prefix("test")
            .with_aws_account_id("123456789012")
            .with_aws_region("us-east-1")
            .with_managing_account_id("210987654321")
            .with_managing_role_arn("arn:aws:iam::210987654321:role/manager");
        let boundary = crate::core::aws_permissions_boundary_for_stack(&stack, &state, &context)
            .expect("the boundary resolves while the vault's first step is retried");
        assert!(
            boundary.to_string().contains(":parameter/test-*"),
            "{boundary}"
        );
    }

    /// Direct setup of a stack with a management identity, a storage, a queue and a vault
    /// whose profile reads the vault through an inline grant, against real AWS. The vault
    /// and its consumer are created in the same run, so the vault's first permissions write
    /// can race the new role. Run with a neutral `ALIEN_TEST_SETUP_PREFIX` (starting `e2e-`)
    /// and AWS credentials in the environment; the test deletes what it creates.
    #[tokio::test]
    #[ignore = "requires AWS credentials for a disposable test account"]
    async fn live_direct_setup_with_a_vault_reaches_running_and_keeps_its_boundary() {
        use alien_aws_clients::AwsClientConfigExt as _;
        use alien_core::{
            AwsManagementConfig, ManagementConfig, Queue, RemoteStackManagement, Storage,
        };

        let prefix = std::env::var("ALIEN_TEST_SETUP_PREFIX").unwrap();
        assert!(prefix.starts_with("e2e-"), "use a task-owned test prefix");
        let aws = AwsClientConfig::from_std_env().await.unwrap();
        let managing_role = format!("arn:aws:iam::{}:root", aws.account_id);
        let mut config = DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(ExternalBindings::default())
            .allow_frozen_changes(true)
            .build();
        config.management_config = Some(ManagementConfig::Aws(AwsManagementConfig {
            managing_role_arn: managing_role,
        }));

        let release = |extra_storage: bool| {
            let consumer = ServiceAccount::new("consumer-sa".to_string()).build();
            let mut stack = Stack::new("live-vault".to_string())
                .add(
                    RemoteStackManagement::new("management".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                .add(consumer, ResourceLifecycle::Frozen)
                .add(
                    Storage::new("data".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                .add(
                    Queue::new("jobs".to_string()).build(),
                    ResourceLifecycle::Frozen,
                )
                // The vault does not wait for the role it grants: its first permissions
                // write can run before the role exists.
                .add(
                    Vault::new("secrets".to_string()).build(),
                    ResourceLifecycle::Frozen,
                );
            if extra_storage {
                stack = stack.add(
                    Storage::new("more".to_string()).build(),
                    ResourceLifecycle::Frozen,
                );
            }
            stack
                .management(ManagementPermissions::Extend(
                    PermissionProfile::new().global([
                        "storage/management",
                        "queue/management",
                        "vault/management",
                    ]),
                ))
                .permission(
                    "consumer",
                    PermissionProfile::new().resource(
                        "secrets",
                        [PermissionSetReference::from_inline(
                            serde_json::from_value(serde_json::json!({
                                "id": "vault/machine-workload-secrets-read",
                                "description": "Reads the secret values handed to this profile",
                                "platforms": {"aws": [{
                                    "grant": {"actions": ["ssm:GetParameter"]},
                                    "binding": {"resource": {"resources": [
                                        "arn:aws:ssm:${awsRegion}:${awsAccountId}:parameter/${resourceName}-hz.consumer.*"
                                    ]}}
                                }]}
                            }))
                            .unwrap(),
                        )],
                    ),
                )
                .build()
        };
        let executor = |stack: &Stack| {
            StackExecutor::builder(stack, ClientConfig::Aws(Box::new(aws.clone())))
                .deployment_config(&config)
                .initial_setup_authority(InitialSetupAuthority::DirectSetup)
                .step_running_resources(false)
                .build()
                .unwrap()
        };
        async fn drive(
            executor: &StackExecutor,
            stack: &Stack,
            context: &alien_permissions::PermissionContext,
            mut state: StackState,
            latest: &std::sync::Mutex<StackState>,
            until: impl Fn(&StackState) -> bool,
        ) -> StackState {
            for round in 0..80 {
                *latest.lock().unwrap() = state.clone();
                let step = executor.step(state).await.unwrap();
                state = reload(&step.next_state);
                *latest.lock().unwrap() = state.clone();
                let summary: Vec<_> = state
                    .resources
                    .iter()
                    .map(|(id, r)| {
                        format!(
                            "{id}={:?}{}",
                            r.status,
                            r.error
                                .as_ref()
                                .map(|e| format!(" ({})", e.message))
                                .unwrap_or_default()
                        )
                    })
                    .collect();
                eprintln!("round {round}: {}", summary.join(", "));
                // The management resource builds this boundary whenever it installs or
                // updates it, in whichever round that happens to be.
                if stack.resources.contains_key("management")
                    && state.resources.contains_key("secrets")
                    && !state.resources["management"]
                        .status
                        .eq(&ResourceStatus::Deleting)
                    && state.resources["secrets"].status != ResourceStatus::Deleted
                {
                    crate::core::aws_permissions_boundary_for_stack(stack, &state, context)
                        .unwrap_or_else(|e| {
                            panic!(
                                "round {round}: the boundary cannot be built: {e}\nvault: {:?}",
                                state.resources["secrets"]
                                    .error
                                    .as_ref()
                                    .map(|e| e.message.clone())
                            )
                        });
                }
                assert!(
                    !state.resources.values().any(|r| r.error.is_some()
                        && !matches!(
                            r.status,
                            ResourceStatus::Provisioning
                                | ResourceStatus::Updating
                                | ResourceStatus::Deleting
                        )),
                    "a resource failed"
                );
                if until(&state) {
                    return state;
                }
                tokio::time::sleep(std::time::Duration::from_millis(
                    step.suggested_delay_ms.unwrap_or(1000).min(5000),
                ))
                .await;
            }
            panic!("did not converge");
        }

        let context = alien_permissions::PermissionContext::new()
            .with_stack_prefix(prefix.as_str())
            .with_aws_account_id(aws.account_id.as_str())
            .with_aws_region(aws.region.as_str())
            .with_managing_account_id(aws.account_id.as_str())
            .with_managing_role_arn(format!("arn:aws:iam::{}:root", aws.account_id));
        let latest = std::sync::Mutex::new(StackState::with_resource_prefix(
            Platform::Aws,
            prefix.clone(),
        ));
        // Run the checks; whatever happens, delete what was created so far, then re-raise.
        let outcome = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async {
        let first = release(false);
        let state = StackState::with_resource_prefix(Platform::Aws, prefix.clone());
        let ids = ["management", "consumer-sa", "data", "jobs", "secrets"];
        let state = drive(&executor(&first), &first, &context, state, &latest, |s| {
            ids.iter().all(|id| {
                s.resources
                    .get(*id)
                    .is_some_and(|r| r.status == ResourceStatus::Running)
            })
        })
        .await;
        let boundary = |state: &StackState| {
            state.resources["management"]
                .get_internal_controller_typed::<crate::remote_stack_management::AwsRemoteStackManagementController>()
                .unwrap()
                .permissions_boundary_document
                .unwrap()
        };
        let before = boundary(&state);
        if let Ok(dir) = std::env::var("ALIEN_TEST_EVIDENCE_DIR") {
            std::fs::write(
                format!("{dir}/boundary-first-release.json"),
                serde_json::to_string_pretty(&before).unwrap(),
            )
            .unwrap();
        }
        let vault = state.resources["secrets"]
            .get_internal_controller_typed::<AwsVaultController>()
            .unwrap();
        assert_eq!(
            vault.vault_prefix.as_deref(),
            Some(format!("{prefix}-secrets").as_str())
        );

        // A second release adds a storage; every resource stays and the boundary still holds.
        let second = release(true);
        let ids2 = [
            "management",
            "consumer-sa",
            "data",
            "jobs",
            "secrets",
            "more",
        ];
        let state = drive(&executor(&second), &second, &context, state, &latest, |s| {
            ids2.iter().all(|id| {
                s.resources
                    .get(*id)
                    .is_some_and(|r| r.status == ResourceStatus::Running)
            })
        })
        .await;
        let after = boundary(&state);
        if let Ok(dir) = std::env::var("ALIEN_TEST_EVIDENCE_DIR") {
            std::fs::write(
                format!("{dir}/boundary-second-release.json"),
                serde_json::to_string_pretty(&after).unwrap(),
            )
            .unwrap();
        }
        assert_eq!(before, after, "the second release changes the boundary");

        }))
        .await;

        // Delete everything this test created, on success and on failure.
        let state = latest.lock().unwrap().clone();
        let empty = Stack::new("live-vault".to_string()).build();
        let _ = drive(&executor(&empty), &empty, &context, state, &latest, |s| {
            s.resources
                .values()
                .all(|r| r.status == ResourceStatus::Deleted)
        })
        .await;
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn lost_response_resumes_the_saved_update_and_upserts_the_same_policy() {
        let (executor, state, iam) = fixture(
            ResourceLifecycle::Frozen,
            InitialSetupAuthority::DirectSetup,
            Fault::LoseFirstPut,
            &[],
        );
        let state = executor.step(state).await.unwrap().next_state;
        assert_ne!(state.resources["secrets"].status, ResourceStatus::Running);
        assert!(state.resources["secrets"].error.is_some());
        // Reload the durable checkpoint and drive the executor's actual retry.
        let state = executor.step(reload(&state)).await.unwrap().next_state;
        assert_eq!(state.resources["secrets"].status, ResourceStatus::Running);
        let iam = iam.lock().unwrap();
        assert_eq!(iam.count("put "), 2);
        assert_eq!(iam.policies(CONSUMER_ROLE), vec![READ_POLICY]);
    }
}

#[cfg(test)]
mod binding_tests {
    use super::*;
    use crate::core::{
        controller_test::SingleControllerExecutor, MockPlatformServiceProvider, ResourceController,
    };
    use alien_core::{Platform, ResourceStatus};
    use std::sync::Arc;

    #[tokio::test]
    async fn the_binding_is_what_the_enforcers_derive() {
        let mut executor = SingleControllerExecutor::builder()
            .resource(Vault::new("secrets".to_string()).build())
            .controller(AwsVaultController::default())
            .platform(Platform::Aws)
            .service_provider(Arc::new(MockPlatformServiceProvider::new()))
            .build()
            .await
            .unwrap();
        executor.run_until_terminal().await.unwrap();
        assert_eq!(executor.status(), ResourceStatus::Running);

        let engine = executor
            .internal_state::<AwsVaultController>()
            .unwrap()
            .get_binding_params()
            .unwrap()
            .expect("a running vault has a binding");
        crate::core::binding_equivalence::assert_enforcers_derive(
            Platform::Aws,
            "vault",
            "secrets",
            engine,
        );
    }
}

#[cfg(test)]
mod gateway_grant_tests {
    use super::*;
    use crate::core::{controller_test::SingleControllerExecutor, MockPlatformServiceProvider};
    use alien_aws_clients::iam::MockIamApi;
    use alien_core::{InitialSetupAuthority, Platform, ResourceLifecycle};
    use std::sync::{Arc, Mutex};

    const BOUNDARY: &str = "arn:aws:iam::123456789012:policy/test-deployment-management-boundary";
    /// The role name the test executor records for the gateway's service account.
    const GATEWAY_ROLE: &str = "sandbox-egress-gateway-sa";

    /// The secrets vault is setup-owned, so a direct setup writes the gateway's config-read grant
    /// with setup credentials. It writes it to the gateway's role as setup left that role:
    /// tagged `managed-by=setup` and unbounded. It neither refuses that role as not its own nor
    /// attaches the deployment boundary to it.
    ///
    /// When the vault step runs before the service-account update on an install an earlier
    /// direct setup wrote (the gateway role tagged `managed-by=runtime` under the deployment
    /// boundary), the vault step brings the role to the setup shape first: retag, then remove
    /// the boundary, then write the grant.
    #[tokio::test]
    async fn direct_setup_grants_the_gateway_config_read_on_its_unbounded_setup_role() {
        for migrated in [true, false] {
            direct_setup_grants_the_gateway_config_read(migrated).await;
        }
    }

    async fn direct_setup_grants_the_gateway_config_read(migrated: bool) {
        let written = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let mut iam = MockIamApi::new();
        // Every other role is a bounded, runtime-tagged one, which needs no boundary call either.
        iam.expect_get_role().returning(move |name| {
            let gateway = name == GATEWAY_ROLE;
            let tags: Vec<(String, String)> = if gateway && migrated {
                alien_core::setup_resource_tags(
                    "test",
                    "sandbox-egress-gateway-sa",
                    "service-account",
                )
                .into_iter()
                .collect()
            } else {
                alien_core::standard_resource_tags(
                    "test",
                    name.strip_prefix("test-").unwrap_or(name),
                )
                .into_iter()
                .collect()
            };
            let tags: Vec<_> = tags
                .into_iter()
                .map(|(key, value)| serde_json::json!({"Key": key, "Value": value}))
                .collect();
            let mut role = serde_json::json!({
                "Path": "/", "RoleName": name, "RoleId": "id",
                "Arn": format!("arn:aws:iam::123456789012:role/{name}"), "CreateDate": "2026-01-01",
                "Tags": {"member": tags}
            });
            if !gateway || !migrated {
                role["PermissionsBoundary"] = serde_json::json!({
                    "PermissionsBoundaryType": "Policy",
                    "PermissionsBoundaryArn": BOUNDARY,
                });
            }
            Ok(
                serde_json::from_value(serde_json::json!({"GetRoleResult": {"Role": role}}))
                    .unwrap(),
            )
        });
        iam.expect_put_role_permissions_boundary().never();
        let recorded = written.clone();
        iam.expect_tag_role()
            .times(usize::from(!migrated))
            .returning(move |role, tags| {
                assert_eq!(role, GATEWAY_ROLE);
                assert!(tags
                    .iter()
                    .any(|tag| tag.key == "managed-by" && tag.value == "setup"));
                recorded
                    .lock()
                    .unwrap()
                    .push((role.to_string(), "tag:managed-by=setup".to_string()));
                Ok(())
            });
        let recorded = written.clone();
        iam.expect_delete_role_permissions_boundary()
            .times(usize::from(!migrated))
            .returning(move |role| {
                assert_eq!(role, GATEWAY_ROLE);
                recorded
                    .lock()
                    .unwrap()
                    .push((role.to_string(), "delete-boundary".to_string()));
                Ok(())
            });
        iam.expect_list_role_policies().returning(|_| {
            Ok(
                serde_json::from_value(serde_json::json!({"ListRolePoliciesResult": {
                    "PolicyNames": {"member": []}, "IsTruncated": false
                }}))
                .unwrap(),
            )
        });
        // The management role's own vault grants are read back before they are written.
        iam.expect_get_role_policy().returning(|role, name| {
            Err(alien_error::AlienError::new(
                alien_client_core::ErrorData::RemoteResourceNotFound {
                    resource_type: "IAM role policy".to_string(),
                    resource_name: format!("{role}/{name}"),
                },
            ))
        });
        let recorded = written.clone();
        iam.expect_put_role_policy()
            .returning(move |role, name, document| {
                assert!(
                    role != GATEWAY_ROLE || document.contains("sandbox-egress-gateway-config"),
                    "{name}: {document}"
                );
                recorded
                    .lock()
                    .unwrap()
                    .push((role.to_string(), name.to_string()));
                Ok(())
            });
        let iam = Arc::new(iam);
        let mut provider = MockPlatformServiceProvider::new();
        provider
            .expect_get_aws_iam_client()
            .returning(move |_| Ok(iam.clone()));
        let mut management =
            crate::remote_stack_management::AwsRemoteStackManagementController::mock_ready(
                "test-management",
            );
        management.permissions_boundary_arn = Some(BOUNDARY.to_string());
        let mut executor = SingleControllerExecutor::builder()
            .resource(Vault::new("secrets".to_string()).build())
            .resource_lifecycle(ResourceLifecycle::Frozen)
            .initial_setup_authority(InitialSetupAuthority::DirectSetup)
            .controller(AwsVaultController {
                state: AwsVaultState::ApplyingResourcePermissions,
                account_id: Some("123456789012".to_string()),
                region: Some("us-east-1".to_string()),
                vault_prefix: Some("test-secrets".to_string()),
                ..Default::default()
            })
            .platform(Platform::Aws)
            .with_dependency(
                alien_core::RemoteStackManagement::new("management".to_string()).build(),
                management,
            )
            .with_stack_resource(
                alien_core::Sandbox::new("agents".into())
                    .code(alien_core::SandboxCode::Image {
                        image: "s3://test/bundle.zip".into(),
                        bundled_from: None,
                    })
                    .egress(alien_core::SandboxEgress::Internet)
                    .lifecycle(alien_core::SandboxLifecyclePolicy {
                        max_lifetime_seconds: None,
                        idle_pause_seconds: None,
                        ..Default::default()
                    })
                    .build(),
                ResourceLifecycle::Live,
            )
            .with_stack_resource_state(
                "sandbox-egress-gateway-sa",
                serde_json::to_value(
                    crate::service_account::AwsServiceAccountController::mock_ready(GATEWAY_ROLE),
                )
                .unwrap(),
            )
            .service_provider(Arc::new(provider))
            .build()
            .await
            .unwrap();
        executor.step().await.unwrap();
        let written = written.lock().unwrap();
        let gateway: Vec<_> = written
            .iter()
            .filter(|(role, _)| role == GATEWAY_ROLE)
            .map(|(_, call)| call.as_str())
            .collect();
        let grant = gateway
            .iter()
            .position(|call| !call.starts_with("tag:") && *call != "delete-boundary")
            .unwrap_or_else(|| panic!("no grant on the gateway role: {written:?}"));
        if migrated {
            assert_eq!(grant, 0, "{written:?}");
        } else {
            assert_eq!(
                &gateway[..grant],
                ["tag:managed-by=setup", "delete-boundary"],
                "{written:?}"
            );
        }
    }
}
