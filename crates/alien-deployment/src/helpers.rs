use crate::{ErrorData, Result};
use alien_aws_clients::{StsApi, StsClient};
use alien_bindings::{BindingsProvider, BindingsProviderApi, SecretPresence};
use alien_core::{
    deployer_secret_environment, deployer_secret_location, deployer_secret_slots,
    AwsEnvironmentInfo, AzureEnvironmentInfo, AzureResourceGroupOutputs, ClientConfig, ComputeKind,
    DeployerSecretEnv, DeployerSecretLocationContext, DeployerSecretReport, DeployerSecretStatus,
    DeploymentConfig, DeploymentState, DeploymentStatus, EnvironmentInfo, EnvironmentVariable,
    EnvironmentVariableType, EnvironmentVariablesSnapshot, GcpEnvironmentInfo,
    LocalEnvironmentInfo, OtlpConfig, Platform, ResourceLifecycle, ResourceStatus, RuntimeMetadata,
    SecretDelivery, Stack, StackResourceState, StackState, TestEnvironmentInfo, Vault,
    VaultBinding, Worker, ENV_ALIEN_COMMANDS_TOKEN, ENV_ALIEN_DEPLOYER_SECRETS,
    ENV_ALIEN_RUNTIME_SECRETS, ENV_ALIEN_SECRETS, SECRETS_VAULT_ID,
};
use alien_error::{AlienError, Context, IntoAlienError as _};
use alien_gcp_clients::{ResourceManagerApi, ResourceManagerClient};
use alien_infra::StackResourceStateExt;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tracing::{debug, info, warn};

const OTEL_RESOURCE_ATTRIBUTES: &str = "OTEL_RESOURCE_ATTRIBUTES";
const OTEL_EXPORTER_OTLP_LOGS_ENDPOINT: &str = "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT";
const OTEL_EXPORTER_OTLP_METRICS_ENDPOINT: &str = "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT";
const OTEL_SERVICE_NAME: &str = "OTEL_SERVICE_NAME";
// These vault secret key strings keep the historical `__alien_runtime_otlp_*`
// spelling on purpose. They are looked up by name in already-deployed stacks'
// vaults; renaming them to match the `alien-worker-runtime` crate rename would
// orphan the existing secrets on every live deployment. We deliberately take the
// no-migration option and keep the wire keys stable.
const RUNTIME_OTLP_LOGS_AUTH_HEADER_SECRET: &str = "__alien_runtime_otlp_logs_auth_header";
const RUNTIME_OTLP_METRICS_AUTH_HEADER_SECRET: &str = "__alien_runtime_otlp_metrics_auth_header";
const SECRETS_SYNC_SCHEMA_VERSION: &[u8] = b"\0vault-sync:vault-backed-consumers:v4-keyed\0";

/// The signed statement and signer list chain of the release being
/// deployed, for controllers that forward them to enforcers.
pub(crate) fn release_statements(
    release: Option<&alien_core::ReleaseInfo>,
) -> Option<alien_core::ReleaseStatements> {
    let release = release?;
    Some(alien_core::ReleaseStatements {
        release: release.signed.clone()?,
        signer_lists: release.signer_lists.clone(),
    })
}

/// The statements of the release an installed deployment runs, for the steps that look after
/// it (health checks, deletion). A deletion step has no target release, and an install that
/// was never updated has only a target one.
pub(crate) fn installed_release_statements(
    current: &DeploymentState,
) -> Option<alien_core::ReleaseStatements> {
    release_statements(
        current
            .current_release
            .as_ref()
            .or(current.target_release.as_ref()),
    )
}

/// The stack the executor reconciles once the deployment is prepared: the prepared stack from
/// runtime metadata, with the deployment's environment variables and monitoring injected.
pub(crate) fn injected_target_stack(
    runtime_metadata: &RuntimeMetadata,
    config: &DeploymentConfig,
    platform: Platform,
) -> Result<Stack> {
    let mut target_stack = runtime_metadata.prepared_stack.clone().ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: "Prepared stack not found in runtime metadata".to_string(),
        })
    })?;

    // Inject all environment variables — plain AND secrets.
    //
    // Worker wrappers that consume vault pointers receive the secrets vault as
    // a dependency from SecretsVaultMutation. Native-projected workloads do
    // not need workload vault access.
    inject_environment_variables(
        &mut target_stack,
        config,
        platform,
        &runtime_metadata.deployer_secrets,
    )?;

    if let Some(monitoring) = &config.monitoring {
        inject_monitoring_environment_variables(&mut target_stack, monitoring, platform)?;
    }
    Ok(target_stack)
}

/// The controllers a deployment's update, deletion and teardown executors use: Alien's, the
/// extensions' of the stack the deployment applies (the target release's, or an unfinished
/// update's while a newer target waits for it), and the current release's for any type that
/// stack no longer defines, so a resource whose type an update removes, together with its
/// extension, keeps its controller until it is deleted. The applied stack's extensions come
/// from `service_provider`, and the current release's from the provider loaded for it.
pub(crate) fn resource_registry(
    state: &alien_core::DeploymentState,
    service_provider: &std::sync::Arc<dyn alien_infra::PlatformServiceProvider>,
) -> Result<std::sync::Arc<alien_infra::ResourceRegistry>> {
    let empty = Stack::new(String::new()).build();
    let current = state
        .current_release
        .as_ref()
        .map_or(&empty, |release| &release.stack);
    let target = state.applied_stack().unwrap_or(current);
    let target_extensions =
        alien_infra::LoadedExtensions::from_provider(target, service_provider.as_ref()).context(
            ErrorData::StackExecutionFailed {
                message: "Failed to load the target release's extensions".to_string(),
            },
        )?;
    let current_extensions = alien_infra::LoadedExtensions::from_provider(
        current,
        current_release_provider(state, service_provider)?.as_ref(),
    )
    .context(ErrorData::StackExecutionFailed {
        message: "Failed to load the current release's extensions".to_string(),
    })?;
    Ok(std::sync::Arc::new(
        alien_infra::ResourceRegistry::with_built_ins_and_releases(
            (target, &target_extensions),
            (current, &current_extensions),
        ),
    ))
}

/// A failed resource a retry did not resume, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnresumedFailure {
    pub(crate) resource_id: String,
    pub(crate) setup_owned: bool,
    /// The stack no longer declares it (otherwise its config or dependencies changed).
    pub(crate) removed: bool,
}

impl UnresumedFailure {
    fn describe(&self) -> String {
        let need = if self.removed {
            "it is no longer in the stack; deploy an update to delete it"
        } else if self.setup_owned {
            "its configuration changed since it failed and it is setup-owned; rerun setup"
        } else {
            "its configuration changed since it failed; deploy an update"
        };
        format!("'{}' ({need})", self.resource_id)
    }
}

/// The error for failures a retry cannot resume, or `None` when there are none.
pub(crate) fn retry_cannot_resume(unresumed: &[UnresumedFailure]) -> Option<AlienError<ErrorData>> {
    if unresumed.is_empty() {
        return None;
    }
    Some(AlienError::new(ErrorData::RetryCannotResume {
        resources: unresumed
            .iter()
            .map(UnresumedFailure::describe)
            .collect::<Vec<_>>()
            .join(", "),
    }))
}

/// What a retry resumed and what it left for the planner, an update or setup.
#[derive(Debug, Default)]
pub(crate) struct RetryOutcome {
    pub(crate) retried: Vec<String>,
    pub(crate) unresumed: Vec<UnresumedFailure>,
}

/// Resumes the saved checkpoint of each failed resource that `eligible` accepts and that
/// `target_stack` still declares with the config and dependencies it failed with, exactly as
/// it stopped.
///
/// A resource whose config changed is not resumed, so the executor plans its update or
/// replaces it: resuming a failed create with a new config would finish it with a mix of both.
/// One the stack no longer declares is not resumed either, and the executor deletes it. Failed
/// deletes always resume, because the planner does not restart a delete that has failed. A
/// failed refresh resumes only when unchanged: resuming applies the config it recorded, and
/// the planner does not apply a newer one over that update.
///
/// "Unchanged" is [`alien_infra::retry_config_unchanged`], the comparison the update executor
/// also uses: deployer-secret metadata is ignored. A resumed flow runs on the metadata recorded
/// when it started, and a follow-up update applies the new value once it is Running.
pub(crate) fn resume_unchanged_failed_resources(
    stack_state: &mut StackState,
    target_stack: &Stack,
    eligible: impl Fn(&StackResourceState) -> bool,
) -> Result<RetryOutcome> {
    let mut outcome = RetryOutcome::default();
    for (resource_id, resource_state) in &mut stack_state.resources {
        let failed = matches!(
            resource_state.status,
            ResourceStatus::ProvisionFailed
                | ResourceStatus::UpdateFailed
                | ResourceStatus::DeleteFailed
                | ResourceStatus::RefreshFailed
        );
        if !failed || !eligible(resource_state) {
            continue;
        }
        let declared = target_stack.resources.get(resource_id);
        let unchanged = declared.is_some_and(|entry| {
            alien_infra::retry_config_unchanged(&resource_state.config, &entry.config)
                && entry.combined_dependencies() == resource_state.dependencies
        });
        let always_resumes = resource_state.status == ResourceStatus::DeleteFailed;
        if !unchanged && !always_resumes {
            outcome.unresumed.push(UnresumedFailure {
                resource_id: resource_id.clone(),
                setup_owned: resource_state.lifecycle == Some(ResourceLifecycle::Frozen),
                removed: declared.is_none(),
            });
            continue;
        }
        if resource_state
            .retry_failed()
            .context(ErrorData::StackExecutionFailed {
                message: format!("Failed to retry failed resource '{resource_id}'"),
            })?
        {
            outcome.retried.push(resource_id.clone());
        }
    }
    Ok(outcome)
}

/// Prepares the failed resources of `stack_state` for a retry of provisioning or of a running
/// deployment, against the stack prepared in `runtime_metadata`.
///
/// Every failure whose config is unchanged resumes its saved checkpoint, setup-owned or not,
/// as do failed deletes. The others are returned in `unresumed` for the caller
/// to hand to the planner or report.
pub(crate) fn retry_failed_runtime_resources(
    stack_state: &mut StackState,
    runtime_metadata: Option<&RuntimeMetadata>,
    config: &DeploymentConfig,
) -> Result<RetryOutcome> {
    let has_failures = stack_state.resources.values().any(|resource| {
        matches!(
            resource.status,
            ResourceStatus::ProvisionFailed
                | ResourceStatus::UpdateFailed
                | ResourceStatus::DeleteFailed
                | ResourceStatus::RefreshFailed
        )
    });
    if !has_failures {
        return Ok(RetryOutcome::default());
    }
    let runtime_metadata = runtime_metadata.ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: "Runtime metadata with prepared stack required to retry failed resources"
                .to_string(),
        })
    })?;
    let target_stack = injected_target_stack(runtime_metadata, config, stack_state.platform)?;
    // A replace whose delete was denied waits for this explicit retry.
    alien_infra::allow_denied_replaces_to_retry(stack_state);
    resume_unchanged_failed_resources(stack_state, &target_stack, |_| true)
}

/// Collect environment information from cloud platforms
pub async fn collect_environment_info(
    platform: Platform,
    client_config: &ClientConfig,
) -> Result<EnvironmentInfo> {
    info!(
        "Collecting environment information for platform {:?}",
        platform
    );

    match platform {
        Platform::Aws => collect_aws_env_info(client_config).await,
        Platform::Gcp => collect_gcp_env_info(client_config).await,
        Platform::Azure => collect_azure_env_info(client_config).await,
        Platform::Local => collect_local_env_info(client_config).await,
        Platform::Test => collect_test_env_info().await,
        _ => Err(AlienError::new(ErrorData::MissingConfiguration {
            message: format!(
                "Environment collection not supported for platform {:?}",
                platform
            ),
        })),
    }
}

async fn collect_aws_env_info(client_config: &ClientConfig) -> Result<EnvironmentInfo> {
    let aws_config = client_config.aws_config().ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: "AWS client config required for environment collection".to_string(),
        })
    })?;

    // `aws_config.account_id` is already resolved at credential-load time
    // (`infer_account_id`): from AWS_ACCOUNT_ID env, AWS_ROLE_ARN, web identity,
    // or — only as last resort — STS GetCallerIdentity. Trust it.
    if !aws_config.account_id.is_empty() {
        return Ok(EnvironmentInfo::Aws(AwsEnvironmentInfo {
            account_id: aws_config.account_id.clone(),
            region: aws_config.region.clone(),
        }));
    }

    let sts_client = StsClient::new(reqwest::Client::new(), aws_config.clone());
    let identity = sts_client.get_caller_identity().await.context(
        ErrorData::EnvironmentInfoCollectionFailed {
            platform: "AWS".to_string(),
            reason: "STS GetCallerIdentity failed".to_string(),
        },
    )?;

    Ok(EnvironmentInfo::Aws(AwsEnvironmentInfo {
        account_id: identity
            .get_caller_identity_result
            .account
            .unwrap_or_default(),
        region: aws_config.region.clone(),
    }))
}

async fn collect_gcp_env_info(client_config: &ClientConfig) -> Result<EnvironmentInfo> {
    let gcp_config = client_config.gcp_config().ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: "GCP client config required for environment collection".to_string(),
        })
    })?;

    let rm_client = ResourceManagerClient::new(reqwest::Client::new(), gcp_config.clone());
    let project = rm_client
        .get_project_metadata(gcp_config.project_id.clone())
        .await
        .context(ErrorData::EnvironmentInfoCollectionFailed {
            platform: "GCP".to_string(),
            reason: "ResourceManager projects.get failed".to_string(),
        })?;

    Ok(EnvironmentInfo::Gcp(GcpEnvironmentInfo {
        project_number: project.project_number.unwrap_or_default(),
        project_id: gcp_config.project_id.clone(),
        region: gcp_config.region.clone(),
    }))
}

async fn collect_azure_env_info(client_config: &ClientConfig) -> Result<EnvironmentInfo> {
    let azure_config = client_config.azure_config().ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: "Azure client config required for environment collection".to_string(),
        })
    })?;

    // Azure environment info is available directly from the client config
    // No need to make API calls - subscription_id and tenant_id are already configured
    Ok(EnvironmentInfo::Azure(AzureEnvironmentInfo {
        tenant_id: azure_config.tenant_id.clone(),
        subscription_id: azure_config.subscription_id.clone(),
        location: azure_config
            .region
            .clone()
            .unwrap_or_else(|| "eastus".to_string()),
    }))
}

async fn collect_local_env_info(_client_config: &ClientConfig) -> Result<EnvironmentInfo> {
    // Collect local system information
    let hostname = hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .unwrap_or_else(|| "unknown".to_string());

    let os = std::env::consts::OS.to_string();
    let arch = std::env::consts::ARCH.to_string();

    Ok(EnvironmentInfo::Local(LocalEnvironmentInfo {
        hostname,
        os,
        arch,
    }))
}

async fn collect_test_env_info() -> Result<EnvironmentInfo> {
    // Return mock environment info for test platform
    Ok(EnvironmentInfo::Test(TestEnvironmentInfo {
        test_id: format!("test-{}", uuid::Uuid::new_v4().simple()),
    }))
}

/// Configuration for ALIEN_SECRETS environment variable
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AlienSecretsConfig {
    /// Secret keys to load from vault
    keys: Vec<String>,
    /// Hash of all env var values - triggers redeployment when changed
    hash: String,
    /// Env vars read from vault-native deployer secrets at startup
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deployer_secrets: Vec<DeployerSecretEnv>,
}

/// Inject environment variables into stack functions and containers.
///
/// For all compute resources (Workers, Containers, and Daemons):
/// - Plain variables: Injected directly into resource.environment
/// - Secret variables: Delivery depends on the platform and resource kind —
///   see `alien_core::SecretDelivery`. Where no native projection exists,
///   the keys are listed in ALIEN_SECRETS and alien-worker-runtime loads the
///   actual values from the "secrets" vault at startup.
///
/// Variables without `target_resources` are for the stack's own workloads. They are not
/// injected into containers Alien adds itself (the sandbox egress gateway), so changing
/// one does not restart them. A variable that names such a container still reaches it.
///
/// `SecretsVaultMutation` links the secrets vault only to Worker wrappers that
/// can consume vault pointers. Native-projected workloads use the deployment
/// environment snapshot directly and receive no workload vault grant.
///
/// Vault-native deployer secrets (see `alien_core::deployer_secret_environment`)
/// are named, never valued: vault-pointer Workers list them in ALIEN_SECRETS,
/// natively projected workloads in ALIEN_DEPLOYER_SECRETS for their hosting
/// controller. `deployer_reports` are the deployment's last slot reports, so
/// every phase derives the same resource config.
pub fn inject_environment_variables(
    stack: &mut Stack,
    config: &DeploymentConfig,
    platform: Platform,
    deployer_reports: &[DeployerSecretReport],
) -> Result<BTreeMap<String, Vec<DeployerSecretEnv>>> {
    info!("Injecting environment variables into compute resources");

    let snapshot = &config.environment_variables;
    let deployer_environment = deployer_secret_environment(
        &stack.inputs,
        &config.input_values,
        config.stored_secret_input_ids.as_deref(),
        &config.environment_variables.variables,
        platform,
        deployer_reports,
    );
    let mut injected_deployer_secrets = BTreeMap::new();
    for (resource_name, resource_entry) in &mut stack.resources {
        let resource_type = resource_entry.config.resource_type();

        if resource_type == alien_core::Worker::RESOURCE_TYPE
            || resource_type == alien_core::Container::RESOURCE_TYPE
            || resource_type == alien_core::Daemon::RESOURCE_TYPE
        {
            let deployer_secrets: Vec<DeployerSecretEnv> = deployer_environment
                .iter()
                .filter(|(_, targets)| {
                    alien_core::environment_variable_applies(targets, resource_name)
                })
                .map(|(variable, _)| variable.clone())
                .collect();
            inject_into_compute_resource(
                resource_name,
                resource_entry,
                snapshot,
                platform,
                &deployer_secrets,
            )?;
            injected_deployer_secrets.insert(resource_name.clone(), deployer_secrets);
        }
    }

    Ok(injected_deployer_secrets)
}

/// The resources to hold while required deployer secrets are missing: every compute
/// resource whose injected environment names one, and everything that depends on one,
/// directly or through others.
///
/// `injected` is what [`inject_environment_variables`] wrote into each resource, so the
/// resources held are exactly the ones that would read the missing value. `stack` supplies
/// the dependency edges the executor orders by.
pub fn resources_held_for_missing_secrets(
    stack: &Stack,
    injected: &BTreeMap<String, Vec<DeployerSecretEnv>>,
    blocking: &[&DeployerSecretReport],
) -> BTreeSet<String> {
    let blocking_names: BTreeSet<&str> = blocking
        .iter()
        .map(|report| report.location.name.as_str())
        .collect();
    let mut held: BTreeSet<String> = injected
        .iter()
        .filter(|(_, entries)| {
            entries
                .iter()
                .any(|entry| entry.required && blocking_names.contains(entry.secret_name.as_str()))
        })
        .map(|(id, _)| id.clone())
        .collect();
    loop {
        let before = held.len();
        for (id, entry) in &stack.resources {
            if !held.contains(id)
                && entry
                    .combined_dependencies()
                    .iter()
                    .any(|dependency| held.contains(dependency.id()))
            {
                held.insert(id.clone());
            }
        }
        if held.len() == before {
            return held;
        }
    }
}

/// Configuration for runtime-owned secrets.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AlienRuntimeSecretsConfig {
    /// Vault key that contains `OTEL_EXPORTER_OTLP_HEADERS`.
    otlp_logs_auth_header: Option<String>,
    /// Vault key that contains `OTEL_EXPORTER_OTLP_METRICS_HEADERS`.
    otlp_metrics_auth_header: Option<String>,
    /// Hash of runtime secret values.
    hash: String,
}

/// Whether containers and daemons get OTLP env vars on this platform.
///
/// On managed cloud platforms, containers and daemons run inside the hosted
/// container runtime, which already ships their telemetry — only workers need
/// the vars there. Self-hosted platforms have no such runtime, so every
/// compute resource gets them. Exhaustive so a new platform must pick a side.
fn otlp_injection_covers_containers_and_daemons(platform: Platform) -> bool {
    match platform {
        Platform::Aws | Platform::Gcp | Platform::Azure => false,
        Platform::Kubernetes | Platform::Machines | Platform::Local | Platform::Test => true,
    }
}

/// Inject OTLP monitoring environment variables into compute resources.
///
/// Workers are injected on every platform; containers and daemons only where
/// `otlp_injection_covers_containers_and_daemons` says so.
///
/// When `DeploymentConfig.monitoring` is set, this injects:
/// - `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` — the OTLP logs endpoint URL
/// - `OTEL_SERVICE_NAME`                — defaults to the resource name so
///   each resource within the stack appears as a distinct `service.name` in
///   logs (drives the dashboard's "Resource" column). Skipped if the user
///   has already set `OTEL_SERVICE_NAME` via plain or secret env vars.
/// - `OTEL_RESOURCE_ATTRIBUTES`       — deployment-level resource attributes
///   such as `alien.deployment_id`, merged with any user-provided value.
/// - `ALIEN_RUNTIME_SECRETS`          — workers only; points
///   alien-worker-runtime at runtime-owned vault secrets. These are not forwarded to
///   the child application process.
///
/// Runtime-less Containers and Daemons do not store auth headers in their
/// resource config. Their platform controller reads the values directly from
/// `DeploymentConfig.monitoring` at provisioning time: Local passes them to
/// the process, while Kubernetes projects them from a per-workload Secret.
pub fn inject_monitoring_environment_variables(
    stack: &mut Stack,
    monitoring: &OtlpConfig,
    platform: Platform,
) -> Result<()> {
    let covers_containers_and_daemons = otlp_injection_covers_containers_and_daemons(platform);
    info!(
        "Injecting OTLP monitoring env vars into {} runtimes",
        if covers_containers_and_daemons {
            "worker, container, and daemon"
        } else {
            "worker"
        }
    );

    for (resource_name, resource_entry) in &mut stack.resources {
        let resource_type = resource_entry.config.resource_type();
        let is_worker = resource_type == alien_core::Worker::RESOURCE_TYPE;

        let environment = if resource_type == alien_core::Worker::RESOURCE_TYPE {
            Some(
                &mut resource_entry
                    .config
                    .downcast_mut::<alien_core::Worker>()
                    .ok_or_else(|| {
                        AlienError::new(ErrorData::InternalError {
                            message: format!(
                                "Failed to downcast resource '{}' to Worker",
                                resource_name
                            ),
                        })
                    })?
                    .environment,
            )
        } else if covers_containers_and_daemons
            && resource_type == alien_core::Daemon::RESOURCE_TYPE
        {
            Some(
                &mut resource_entry
                    .config
                    .downcast_mut::<alien_core::Daemon>()
                    .ok_or_else(|| {
                        AlienError::new(ErrorData::InternalError {
                            message: format!(
                                "Failed to downcast resource '{}' to Daemon",
                                resource_name
                            ),
                        })
                    })?
                    .environment,
            )
        } else if covers_containers_and_daemons
            && resource_type == alien_core::Container::RESOURCE_TYPE
        {
            Some(
                &mut resource_entry
                    .config
                    .downcast_mut::<alien_core::Container>()
                    .ok_or_else(|| {
                        AlienError::new(ErrorData::InternalError {
                            message: format!(
                                "Failed to downcast resource '{}' to Container",
                                resource_name
                            ),
                        })
                    })?
                    .environment,
            )
        } else {
            None
        };

        if let Some(env) = environment {
            env.insert(
                OTEL_EXPORTER_OTLP_LOGS_ENDPOINT.to_string(),
                monitoring.logs_endpoint.clone(),
            );
            if !monitoring.resource_attributes.is_empty() {
                let merged =
                    merge_otel_resource_attributes(env.get(OTEL_RESOURCE_ATTRIBUTES), monitoring);
                env.insert(OTEL_RESOURCE_ATTRIBUTES.to_string(), merged);
            }
            // The resource name (e.g. "agent" / "events") is the most useful
            // value for `service.name`: it identifies *which slot in the
            // stack* a log came from, which is the dimension users see in
            // the dashboard's "Resource" column. Without this, alien-worker-runtime
            // falls back to the literal string "alien-worker-runtime" and the
            // column carries no per-row signal.
            //
            // We only set the env var if the user hasn't already pinned
            // OTEL_SERVICE_NAME themselves (e.g. via the platform's user
            // env vars), so explicit overrides keep winning.
            env.entry(OTEL_SERVICE_NAME.to_string())
                .or_insert_with(|| resource_name.clone());
            if let Some(metrics_endpoint) = &monitoring.metrics_endpoint {
                env.insert(
                    OTEL_EXPORTER_OTLP_METRICS_ENDPOINT.to_string(),
                    metrics_endpoint.clone(),
                );
            }
            if is_worker {
                let runtime_secrets = AlienRuntimeSecretsConfig {
                    otlp_logs_auth_header: Some(RUNTIME_OTLP_LOGS_AUTH_HEADER_SECRET.to_string()),
                    otlp_metrics_auth_header: monitoring
                        .metrics_endpoint
                        .as_ref()
                        .map(|_| RUNTIME_OTLP_METRICS_AUTH_HEADER_SECRET.to_string()),
                    hash: runtime_monitoring_secrets_hash(monitoring)?,
                };
                let runtime_secrets_json = serde_json::to_string(&runtime_secrets)
                    .into_alien_error()
                    .context(ErrorData::InternalError {
                        message: "Failed to serialize ALIEN_RUNTIME_SECRETS config".to_string(),
                    })?;
                env.insert(ENV_ALIEN_RUNTIME_SECRETS.to_string(), runtime_secrets_json);
            }

            debug!(
                "Injected runtime OTLP monitoring vars into '{}'",
                resource_name
            );
        }
    }

    Ok(())
}

fn merge_otel_resource_attributes(existing: Option<&String>, monitoring: &OtlpConfig) -> String {
    let mut attributes = parse_otel_resource_attributes(existing.map(String::as_str));
    for (key, value) in &monitoring.resource_attributes {
        attributes.insert(key.clone(), value.clone());
    }

    attributes
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn parse_otel_resource_attributes(existing: Option<&str>) -> BTreeMap<String, String> {
    let mut attributes = BTreeMap::new();

    if let Some(existing) = existing {
        for entry in existing.split(',') {
            if let Some((key, value)) = entry.split_once('=') {
                let key = key.trim();
                if !key.is_empty() {
                    attributes.insert(key.to_string(), value.trim().to_string());
                }
            }
        }
    }

    attributes
}

/// Inject environment variables into a compute resource (Worker, Container, or Daemon).
///
/// - Plain variables: inserted directly into resource.environment.
/// - Secret variables: collapsed into ALIEN_SECRETS so alien-worker-runtime
///   can fetch them from the vault at startup, unless the platform projects
///   them natively (see `alien_core::SecretDelivery`).
fn inject_into_compute_resource(
    resource_name: &str,
    resource_entry: &mut alien_core::ResourceEntry,
    snapshot: &EnvironmentVariablesSnapshot,
    platform: Platform,
    deployer_secrets: &[DeployerSecretEnv],
) -> Result<()> {
    if let Some(worker) = resource_entry.config.downcast_mut::<alien_core::Worker>() {
        inject_into_environment(
            resource_name,
            ComputeKind::Worker,
            &mut worker.environment,
            snapshot,
            platform,
            deployer_secrets,
        )
    } else if let Some(container) = resource_entry
        .config
        .downcast_mut::<alien_core::Container>()
    {
        inject_into_environment(
            resource_name,
            ComputeKind::Container,
            &mut container.environment,
            snapshot,
            platform,
            deployer_secrets,
        )
    } else if let Some(daemon) = resource_entry.config.downcast_mut::<alien_core::Daemon>() {
        inject_into_environment(
            resource_name,
            ComputeKind::Daemon,
            &mut daemon.environment,
            snapshot,
            platform,
            deployer_secrets,
        )
    } else {
        Err(AlienError::new(ErrorData::InternalError {
            message: format!(
                "Failed to downcast resource '{}' to a compute resource",
                resource_name
            ),
        }))
    }
}

fn inject_into_environment(
    resource_name: &str,
    kind: ComputeKind,
    environment: &mut HashMap<String, String>,
    snapshot: &EnvironmentVariablesSnapshot,
    platform: Platform,
    deployer_secrets: &[DeployerSecretEnv],
) -> Result<()> {
    // Filter variables that apply to this resource. A vault-native deployer
    // secret owns its env var name: a value the snapshot still carries for it
    // (stored before the slot was filled) no longer applies.
    let applicable_vars: Vec<&EnvironmentVariable> = snapshot
        .variables
        .iter()
        .filter(|v| alien_core::environment_variable_applies(&v.target_resources, resource_name))
        .filter(|v| !deployer_secrets.iter().any(|secret| secret.name == v.name))
        .collect();

    // Inject plain variables directly
    for var in applicable_vars
        .iter()
        .filter(|v| v.var_type == EnvironmentVariableType::Plain)
    {
        environment.insert(var.name.clone(), var.value.clone());
        debug!(
            "Injected plain variable '{}' into {}",
            var.name, resource_name
        );
    }

    // Collect secret keys this resource needs
    let secret_keys: Vec<String> = applicable_vars
        .iter()
        .filter(|v| v.var_type == EnvironmentVariableType::Secret)
        // The command token authenticates the hosting runtime itself. It is injected at the
        // platform's final launch boundary and must never become an application-readable vault
        // secret or appear in the application's ALIEN_SECRETS load list.
        .filter(|v| v.name != ENV_ALIEN_COMMANDS_TOKEN)
        .map(|v| v.name.clone())
        .collect();

    if SecretDelivery::resolve(platform, kind).is_native_projection() {
        // The hosting layer resolves vault-native deployer secrets before
        // process start from this list of names.
        if !deployer_secrets.is_empty() {
            let deployer_secrets_json = serde_json::to_string(deployer_secrets)
                .into_alien_error()
                .context(ErrorData::InternalError {
                    message: "Failed to serialize ALIEN_DEPLOYER_SECRETS".to_string(),
                })?;
            environment.insert(
                ENV_ALIEN_DEPLOYER_SECRETS.to_string(),
                deployer_secrets_json,
            );
        }
        // The hosting layer projects these secrets natively before process
        // start (Kubernetes secretKeyRef, local supervisor plain env, or native
        // cloud container secret injection); injecting ALIEN_SECRETS here would leak a
        // dangling vault-load pointer into a runtime-less workload.
        if !secret_keys.is_empty() {
            debug!(
                "Skipping ALIEN_SECRETS for {} '{}': {} secret keys are projected by the platform",
                kind.as_str(),
                resource_name,
                secret_keys.len()
            );
        }
        return Ok(());
    }

    // If resource needs secrets, add ALIEN_SECRETS env var
    // alien-worker-runtime will load these from the vault at startup
    if !secret_keys.is_empty() || !deployer_secrets.is_empty() {
        let alien_secrets = AlienSecretsConfig {
            keys: secret_keys.clone(),
            // Over this resource's own variables, so a change meant for another resource
            // does not redeploy it.
            hash: environment_snapshot_hash(
                &applicable_vars
                    .iter()
                    .map(|v| (*v).clone())
                    .collect::<Vec<_>>(),
            )?,
            deployer_secrets: deployer_secrets.to_vec(),
        };
        let alien_secrets_json = serde_json::to_string(&alien_secrets)
            .into_alien_error()
            .context(ErrorData::InternalError {
                message: "Failed to serialize ALIEN_SECRETS config".to_string(),
            })?;

        environment.insert(ENV_ALIEN_SECRETS.to_string(), alien_secrets_json);

        debug!(
            "Added ALIEN_SECRETS to {} '{}' with {} secret keys",
            kind.as_str(),
            resource_name,
            secret_keys.len()
        );
    }

    Ok(())
}

/// Sync secret-type environment variables to the vault
///
/// This function syncs all secret-type variables from the snapshot to the customer's vault.
/// It uses the runtime_metadata to track the last synced hash, avoiding redundant syncs.
///
/// Returns true if sync was performed, false if skipped (already synced).
pub async fn sync_secrets_to_vault(
    stack: &Stack,
    stack_state: &StackState,
    client_config: &ClientConfig,
    config: &DeploymentConfig,
    runtime_metadata: &mut alien_core::RuntimeMetadata,
) -> Result<bool> {
    // Secret synchronization precedes the executor, so enforce the same setup
    // compatibility check before its first possible cloud write as well.
    if runtime_metadata.initial_setup_authority != alien_core::InitialSetupAuthority::DirectSetup {
        alien_infra::validate_installed_aws_permissions_boundary(
            stack,
            stack_state,
            client_config,
            config,
        )
        .context(ErrorData::StackExecutionFailed {
            message: "Installed setup does not cover the deployment's runtime permissions"
                .to_string(),
        })?;
    }
    runtime_metadata.vault_credentials_revoked = false;

    refuse_shared_vault_conflict(stack, client_config.platform(), config)?;
    let desired_secrets = desired_vault_secrets(stack, client_config.platform(), config);
    let sync_hash = secrets_sync_hash(&stack_state.resource_prefix, &desired_secrets)?;
    let desired_secret_names = desired_secrets.keys().cloned().collect::<Vec<_>>();

    if client_config.platform() == Platform::Machines {
        debug!("Machines platform syncs workload secrets through the runtime controller");
        runtime_metadata.last_synced_env_vars_hash = Some(sync_hash);
        runtime_metadata.last_synced_secret_names.clear();
        return Ok(false);
    }

    // A deployment without a secrets vault never stored the legacy command token. Avoid turning
    // its first empty reconcile into a vault dependency solely for that one-time cleanup.
    if !has_secrets_vault(stack_state)
        && desired_secrets.is_empty()
        && runtime_metadata.last_synced_secret_names.is_empty()
    {
        debug!("No secrets vault or deployment-owned secrets to reconcile");
        runtime_metadata.last_synced_env_vars_hash = Some(sync_hash);
        return Ok(false);
    }

    // The hash avoids redundant value writes, while the exact owned-key
    // inventory is what makes deletion safe. Old metadata without the
    // inventory deliberately performs one full reconcile to establish it.
    if let Some(last_synced_hash) = &runtime_metadata.last_synced_env_vars_hash {
        if last_synced_hash == &sync_hash
            && runtime_metadata.last_synced_secret_names == desired_secret_names
        {
            debug!("Secrets already synced for hash {}, skipping", sync_hash);
            return Ok(false);
        }
    }

    let removed_secret_names =
        vault_secret_names_to_remove(&runtime_metadata.last_synced_secret_names, &desired_secrets);

    if desired_secrets.is_empty() && removed_secret_names.is_empty() {
        debug!("No deployment-owned secrets to reconcile in vault");
        runtime_metadata.last_synced_env_vars_hash = Some(sync_hash);
        runtime_metadata.last_synced_secret_names = desired_secret_names;
        return Ok(false);
    }

    info!(
        "Reconciling {} desired and {} removed deployment-owned vault secrets (hash: {})",
        desired_secrets.len(),
        removed_secret_names.len(),
        sync_hash,
    );

    // Create provider using deployment credentials
    let provider = BindingsProvider::from_stack_state(stack_state, client_config.clone()).context(
        ErrorData::InternalError {
            message: "Failed to create bindings provider for secret sync".to_string(),
        },
    )?;

    // Load the secrets vault
    let vault = provider
        .load_vault("secrets")
        .await
        .context(ErrorData::SecretSyncFailed {
            vault_name: "secrets".to_string(),
            reason: "Failed to load secrets vault".to_string(),
        })?;

    // Set desired values first so renames never create a window with neither
    // the old nor new key available. Values are already decrypted.
    for (name, value) in &desired_secrets {
        vault
            .set_secret(name, value)
            .await
            .context(ErrorData::SecretSyncFailed {
                vault_name: "secrets".to_string(),
                reason: format!("Failed to set secret '{name}'"),
            })?;
        debug!("Synced deployment-owned secret '{name}' to vault");
    }

    // Delete names recorded by a previous successful sync. The command token is the sole
    // exception: it is a reserved, control-plane-owned key that pre-v2 sync wrote without an
    // ownership inventory. The sync-schema hash forces one idempotent cleanup after upgrade.
    // Never list or infer any other ownership from the shared vault.
    //
    // A delete the cloud denies is let go rather than failing the update: setup
    // revokes the management role's vault access once no workload reads the
    // vault, and the customer may run it before this update. The value stays
    // in the customer's account, read by nothing.
    for name in &removed_secret_names {
        match vault.delete_secret(name).await {
            Ok(()) => debug!("Deleted removed deployment-owned secret '{name}' from vault"),
            Err(error) if is_access_denied(&error) => warn!(
                secret = %name,
                error = %error,
                "Management role can no longer delete a removed secret; leaving it in place"
            ),
            Err(error) => {
                return Err(error).context(ErrorData::SecretSyncFailed {
                    vault_name: "secrets".to_string(),
                    reason: format!("Failed to delete removed secret '{name}'"),
                })
            }
        }
    }

    // Record ownership only after every mutation succeeds. A partial failure
    // leaves the prior inventory in place so the next reconcile retries.
    runtime_metadata.last_synced_env_vars_hash = Some(sync_hash);
    runtime_metadata.last_synced_secret_names = desired_secret_names;

    info!("Successfully reconciled deployment-owned vault secrets");
    Ok(true)
}

/// Checks every vault-native deployer secret slot of the deployment against the
/// `deployer-secrets` vault, using metadata-only calls: no value is read, so this is
/// safe to run from a control plane that must never see the customer's secret.
///
/// Returns one report per slot with where the deployer writes it. A deployment
/// without the dedicated vault reports setup guidance without failing health checks.
/// Stored input values keep their existing delivery.
pub async fn check_deployer_secrets(
    stack: &Stack,
    stack_state: &StackState,
    client_config: &ClientConfig,
    config: &DeploymentConfig,
    platform: Platform,
) -> Result<Vec<DeployerSecretReport>> {
    let slots = deployer_secret_slots(
        &stack.inputs,
        &config.input_values,
        config.stored_secret_input_ids.as_deref(),
        &config.environment_variables.variables,
        platform,
    )
    .into_iter()
    .filter(|slot| !slot.has_stored_value)
    .collect::<Vec<_>>();
    if slots.is_empty() {
        return Ok(Vec::new());
    }

    let Some(vault) = stack_state
        .resources
        .get(alien_core::DEPLOYER_SECRETS_VAULT_ID)
    else {
        // An existing deployment may still have its original setup. Report the
        // new destination without loading a binding or probing the old values.
        let prefix = format!(
            "{}-{}",
            stack_state.resource_prefix,
            alien_core::DEPLOYER_SECRETS_VAULT_ID
        );
        let binding = match platform {
            Platform::Aws => Some(VaultBinding::parameter_store(&prefix)),
            Platform::Gcp => Some(VaultBinding::secret_manager(&prefix)),
            _ => None,
        };
        let mut context = deployer_secret_location_context(stack_state, client_config, config);
        return slots.into_iter().map(|slot| {
            context.secret_label = Some(slot.input.label.clone());
            let location = if let Some(binding) = &binding {
                deployer_secret_location(binding, &slot.vault_key, &context).context(ErrorData::InternalError {
                    message: format!("Failed to name deployer secret '{}' before setup", slot.input.id),
                })?
            } else {
                // Azure's globally unique vault name is chosen by setup. Never
                // fabricate a destination or a write command before it exists.
                alien_core::DeployerSecretLocation {
                    store: match platform {
                        Platform::Azure => alien_core::DeployerSecretStore::AzureKeyVault,
                        Platform::Kubernetes => alien_core::DeployerSecretStore::KubernetesSecret,
                        _ => alien_core::DeployerSecretStore::LocalVault,
                    },
                    name: slot.vault_key.clone(),
                    vault_name: None,
                    console_url: None,
                    cli_command: String::new(),
                    commands: None,
                    delete_command: None,
                }
            };
            Ok(DeployerSecretReport {
                input_id: slot.input.id.clone(),
                label: slot.input.label.clone(),
                required: slot.input.required,
                status: DeployerSecretStatus::Missing,
                message: Some(if matches!(platform, Platform::Aws | Platform::Gcp) {
                    "Setup required: write the key at the new deployer-secrets location using the command shown, then rerun setup to install its permissions. Existing workloads keep running until you update the deployment."
                } else {
                    "Setup required: rerun setup to create the deployer-secrets vault, then write the key using the command shown after setup. Existing workloads keep running until you update the deployment."
                }.to_string()),
                version: None,
                location,
            })
        }).collect();
    };
    let binding = vault.remote_binding_params.clone().ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: format!(
                "Stack input '{}' is a deployer secret, which lives in the deployment's \
                     'deployer-secrets' vault, but that vault has no binding yet",
                slots[0].input.id
            ),
        })
    })?;
    let binding: VaultBinding =
        serde_json::from_value(binding)
            .into_alien_error()
            .context(ErrorData::InternalError {
                message: "Failed to parse the 'deployer-secrets' vault binding".to_string(),
            })?;
    // Pods on a Kubernetes target read deployer secrets from Kubernetes Secrets, so that is
    // where the check looks, whatever the stored binding says: a deployment set up before
    // this rule has the vault bound to its cloud's store, which no pod reads.
    let (binding, stack_state) =
        match kubernetes_deployer_secrets_binding(platform, &binding, stack_state, client_config) {
            Some(kubernetes_binding) => {
                let mut state = stack_state.clone();
                if let Some(vault) = state
                    .resources
                    .get_mut(alien_core::DEPLOYER_SECRETS_VAULT_ID)
                {
                    vault.remote_binding_params = Some(
                        serde_json::to_value(&kubernetes_binding)
                            .into_alien_error()
                            .context(ErrorData::InternalError {
                                message:
                                    "Failed to serialize the Kubernetes deployer-secrets binding"
                                        .to_string(),
                            })?,
                    );
                }
                (kubernetes_binding, std::borrow::Cow::Owned(state))
            }
            None => (binding, std::borrow::Cow::Borrowed(stack_state)),
        };
    let stack_state: &StackState = &stack_state;
    let mut context = deployer_secret_location_context(stack_state, client_config, config);

    let provider = BindingsProvider::from_stack_state(stack_state, client_config.clone()).context(
        ErrorData::InternalError {
            message: "Failed to create bindings provider for deployer secret checks".to_string(),
        },
    )?;
    let vault = provider
        .load_vault(alien_core::DEPLOYER_SECRETS_VAULT_ID)
        .await
        .context(ErrorData::SecretSyncFailed {
            vault_name: alien_core::DEPLOYER_SECRETS_VAULT_ID.to_string(),
            reason: "Failed to load secrets vault".to_string(),
        })?;

    let mut reports = Vec::with_capacity(slots.len());
    for slot in slots {
        context.secret_label = Some(slot.input.label.clone());
        let location = deployer_secret_location(&binding, &slot.vault_key, &context).context(
            ErrorData::InternalError {
                message: format!(
                    "Failed to name where deployer secret '{}' is written",
                    slot.input.id
                ),
            },
        )?;
        let presence =
            vault
                .secret_presence(&slot.vault_key)
                .await
                .context(ErrorData::SecretSyncFailed {
                    vault_name: alien_core::DEPLOYER_SECRETS_VAULT_ID.to_string(),
                    reason: format!("Failed to check deployer secret '{}'", location.name),
                })?;
        let (status, message, version) = match presence {
            SecretPresence::Present { version } => (DeployerSecretStatus::Present, None, version),
            SecretPresence::Missing => (DeployerSecretStatus::Missing, None, None),
            SecretPresence::Invalid { reason } => {
                (DeployerSecretStatus::Invalid, Some(reason), None)
            }
        };
        reports.push(DeployerSecretReport {
            input_id: slot.input.id.clone(),
            label: slot.input.label.clone(),
            required: slot.input.required,
            status,
            message,
            version,
            location,
        });
    }
    Ok(reports)
}

/// The Kubernetes Secret binding the `deployer-secrets` vault has on a Kubernetes target, when
/// the stored binding is something else: the release namespace and the `<prefix>-deployer-secrets`
/// prefix the Kubernetes vault controller registers for a new setup.
fn kubernetes_deployer_secrets_binding(
    platform: Platform,
    stored: &VaultBinding,
    stack_state: &StackState,
    client_config: &ClientConfig,
) -> Option<VaultBinding> {
    if platform != Platform::Kubernetes || matches!(stored, VaultBinding::KubernetesSecret(_)) {
        return None;
    }
    let namespace = match client_config.kubernetes_config()? {
        alien_core::KubernetesClientConfig::InCluster { namespace, .. }
        | alien_core::KubernetesClientConfig::Kubeconfig { namespace, .. }
        | alien_core::KubernetesClientConfig::Manual { namespace, .. } => namespace.clone()?,
    };
    let prefix = format!(
        "{}-{}",
        stack_state.resource_prefix,
        alien_core::DEPLOYER_SECRETS_VAULT_ID
    )
    .chars()
    .filter(|c| c.is_alphanumeric() || *c == '-')
    .collect::<String>()
    .to_lowercase();
    Some(VaultBinding::kubernetes_secret(namespace, prefix))
}

/// How often the customer's secret store is asked again while the deployment waits for
/// secrets. The engine steps far more often while other resources install, and the
/// stores rate-limit their metadata calls.
pub const DEPLOYER_SECRET_RECHECK_SECONDS: i64 = 30;

/// [`check_deployer_secrets`], but while the deployment is already waiting for secrets
/// the last answer stands for [`DEPLOYER_SECRET_RECHECK_SECONDS`]. Any other status
/// (including a new release's first step) always asks, so new slots are never missed.
pub async fn refresh_deployer_secrets(
    status: DeploymentStatus,
    runtime_metadata: &mut RuntimeMetadata,
    stack: &Stack,
    stack_state: &StackState,
    client_config: &ClientConfig,
    config: &DeploymentConfig,
    platform: Platform,
) -> Result<()> {
    let now = chrono::Utc::now();
    let fresh = status == DeploymentStatus::WaitingForSecrets
        && !runtime_metadata.deployer_secrets.is_empty()
        && runtime_metadata
            .deployer_secrets_checked_at
            .is_some_and(|at| {
                let age = now - at;
                age >= chrono::Duration::zero()
                    && age < chrono::Duration::seconds(DEPLOYER_SECRET_RECHECK_SECONDS)
            });
    if fresh {
        return Ok(());
    }
    runtime_metadata.deployer_secrets =
        check_deployer_secrets(stack, stack_state, client_config, config, platform).await?;
    runtime_metadata.deployer_secrets_checked_at = Some(now);
    Ok(())
}

/// The required deployer secrets that keep workloads from starting: filled by
/// neither the customer's secret store nor a value stored before slots were
/// vault-native.
pub fn deployer_secrets_blocking_start<'a>(
    stack: &Stack,
    config: &DeploymentConfig,
    platform: Platform,
    reports: &'a [DeployerSecretReport],
) -> Vec<&'a DeployerSecretReport> {
    let slots = deployer_secret_slots(
        &stack.inputs,
        &config.input_values,
        config.stored_secret_input_ids.as_deref(),
        &config.environment_variables.variables,
        platform,
    );
    reports
        .iter()
        .filter(|report| report.blocks_start())
        .filter(|report| {
            slots
                .iter()
                .any(|slot| slot.input.id == report.input_id && !slot.has_stored_value)
        })
        .collect()
}

fn deployer_secret_location_context(
    stack_state: &StackState,
    client_config: &ClientConfig,
    config: &DeploymentConfig,
) -> DeployerSecretLocationContext {
    let mut context = DeployerSecretLocationContext {
        deployment_name: config.deployment_name.clone(),
        ..Default::default()
    };
    let cloud = match client_config {
        ClientConfig::KubernetesCloud { cloud, .. } => cloud.as_ref(),
        other => other,
    };
    match cloud {
        ClientConfig::Aws(aws) => {
            context.aws_region = Some(aws.region.clone());
            context.aws_account_id = Some(aws.account_id.clone());
        }
        ClientConfig::Gcp(gcp) => context.gcp_project_id = Some(gcp.project_id.clone()),
        ClientConfig::Azure(azure) => {
            context.azure_subscription_id = Some(azure.subscription_id.clone());
            context.azure_resource_group = stack_state
                .resources
                .values()
                .filter_map(|resource| resource.outputs.as_ref())
                .find_map(|outputs| outputs.downcast_ref::<AzureResourceGroupOutputs>())
                .map(|outputs| outputs.name.clone());
        }
        _ => {}
    }
    context
}

/// Revoke command and telemetry credentials before runtime cleanup.
///
/// User-supplied secrets may decrypt retained application data. Deployment deletion
/// must preserve them and their name inventory; owning a synced value is not consent
/// to erase it. Workload identities and grants are removed by resource cleanup.
pub async fn revoke_deployment_vault_credentials(
    stack: &Stack,
    stack_state: &StackState,
    client_config: &ClientConfig,
    config: &DeploymentConfig,
    runtime_metadata: &mut alien_core::RuntimeMetadata,
) -> Result<bool> {
    if client_config.platform() == Platform::Machines {
        return Ok(false);
    }

    // Preserve the recovery inventory even when the binding is unavailable. A missing
    // binding alone does not prove that an imported vault or its contents never existed.
    let mut retained_names = runtime_metadata
        .last_synced_secret_names
        .iter()
        .cloned()
        .chain(desired_vault_secrets(stack, client_config.platform(), config).into_keys())
        .filter(|name| !runtime_credential_names().contains(&name.as_str()))
        .collect::<Vec<_>>();
    retained_names.sort();
    retained_names.dedup();
    if !secrets_vault_is_addressable(stack_state) {
        if stack_state
            .resources
            .get(SECRETS_VAULT_ID)
            .is_some_and(|vault| {
                vault.status != ResourceStatus::Deleted
                    && (vault.status != ResourceStatus::Pending
                        || vault.internal_state.is_some()
                        || vault.outputs.is_some())
            })
        {
            return Err(AlienError::new(ErrorData::SecretSyncFailed {
                vault_name: SECRETS_VAULT_ID.to_string(),
                reason: "Cannot revoke deployment credentials: the recorded vault has no binding; restore its binding before retrying deletion".to_string(),
            }));
        }
        // Nothing is addressable yet, so do not claim any credential was revoked.
        return Ok(false);
    }

    let provider = BindingsProvider::from_stack_state(stack_state, client_config.clone()).context(
        ErrorData::InternalError {
            message: "Failed to create bindings provider for secret deletion".to_string(),
        },
    )?;
    let vault = provider
        .load_vault("secrets")
        .await
        .context(ErrorData::SecretSyncFailed {
            vault_name: "secrets".to_string(),
            reason: "Failed to load secrets vault for deployment deletion".to_string(),
        })?;

    for name in runtime_credential_names() {
        vault
            .delete_secret(name)
            .await
            .context(ErrorData::SecretSyncFailed {
                vault_name: "secrets".to_string(),
                reason: format!("Failed to revoke deployment credential '{name}'"),
            })?;
    }

    runtime_metadata.last_synced_env_vars_hash = None;
    runtime_metadata.last_synced_secret_names = retained_names;
    info!("Revoked deployment command and telemetry vault credentials");
    Ok(true)
}

fn runtime_credential_names() -> [&'static str; 3] {
    [
        ENV_ALIEN_COMMANDS_TOKEN,
        RUNTIME_OTLP_LOGS_AUTH_HEADER_SECRET,
        RUNTIME_OTLP_METRICS_AUTH_HEADER_SECRET,
    ]
}

/// Whether an error, or any error it wraps, is the cloud refusing access.
fn is_access_denied<T>(error: &AlienError<T>) -> bool
where
    T: alien_error::AlienErrorData + Clone + std::fmt::Debug + serde::Serialize,
{
    let denied =
        |code: &str, status: Option<u16>| code == "REMOTE_ACCESS_DENIED" || status == Some(403);
    if denied(&error.code, error.http_status_code) {
        return true;
    }
    let mut source = error.source.as_deref();
    while let Some(error) = source {
        if denied(&error.code, error.http_status_code) {
            return true;
        }
        source = error.source.as_deref();
    }
    false
}

fn has_secrets_vault(stack_state: &StackState) -> bool {
    stack_state
        .resources
        .get("secrets")
        .is_some_and(|resource| resource.resource_type == Vault::RESOURCE_TYPE.as_ref())
}

/// Whether the `secrets` vault exists and has the binding the bindings provider loads it by.
fn secrets_vault_is_addressable(stack_state: &StackState) -> bool {
    has_secrets_vault(stack_state)
        && stack_state
            .resources
            .get("secrets")
            .is_some_and(|resource| resource.remote_binding_params.is_some())
}

/// Refuses a secret that has different values for two Workers that read the same vault: it
/// holds one value per name, so one Worker would start with the other's.
fn refuse_shared_vault_conflict(
    stack: &Stack,
    platform: Platform,
    config: &DeploymentConfig,
) -> Result<()> {
    let mut values: BTreeMap<&str, (&str, &str)> = BTreeMap::new();
    for worker in alien_core::vault_backed_workers(stack, platform) {
        // The last variable of a name wins, as in a workload's environment.
        let own: BTreeMap<&str, &str> = config
            .environment_variables
            .variables
            .iter()
            .filter(|var| var.var_type == EnvironmentVariableType::Secret)
            .filter(|var| var.name != ENV_ALIEN_COMMANDS_TOKEN)
            .filter(|var| alien_core::environment_variable_applies(&var.target_resources, worker))
            .map(|var| (var.name.as_str(), var.value.as_str()))
            .collect();
        for (name, value) in own {
            let (other, other_value) = *values.entry(name).or_insert((worker, value));
            if other_value != value {
                return Err(AlienError::new(ErrorData::InvalidEnvironmentVariables {
                    message: format!(
                        "Secret '{name}' has different values for Workers '{other}' and '{worker}', which read secrets from one shared vault. Use two variable names"
                    ),
                }));
            }
        }
    }
    Ok(())
}

fn desired_vault_secrets(
    stack: &Stack,
    platform: Platform,
    config: &DeploymentConfig,
) -> BTreeMap<String, String> {
    let workers = stack
        .resources
        .iter()
        .filter(|(_, entry)| entry.config.resource_type() == Worker::RESOURCE_TYPE)
        .map(|(resource_id, _)| resource_id.as_str())
        .collect::<Vec<_>>();
    let vault_backed_workers =
        if SecretDelivery::resolve(platform, ComputeKind::Worker).is_native_projection() {
            Vec::new()
        } else {
            workers.clone()
        };

    let mut desired = config
        .environment_variables
        .variables
        .iter()
        .filter(|var| var.var_type == EnvironmentVariableType::Secret)
        .filter(|var| var.name != ENV_ALIEN_COMMANDS_TOKEN)
        .filter(|var| {
            vault_backed_workers.iter().any(|resource_id| {
                alien_core::environment_variable_applies(&var.target_resources, resource_id)
            })
        })
        .map(|var| (var.name.clone(), var.value.clone()))
        .collect::<BTreeMap<_, _>>();

    if let Some(monitoring) = config
        .monitoring
        .as_ref()
        .filter(|_| platform != Platform::Machines && !workers.is_empty())
    {
        desired.insert(
            RUNTIME_OTLP_LOGS_AUTH_HEADER_SECRET.to_string(),
            monitoring.logs_auth_header.clone(),
        );
        if monitoring.metrics_endpoint.is_some() {
            desired.insert(
                RUNTIME_OTLP_METRICS_AUTH_HEADER_SECRET.to_string(),
                monitoring
                    .metrics_auth_header
                    .clone()
                    .unwrap_or_else(|| monitoring.logs_auth_header.clone()),
            );
        }
    }

    desired
}

fn vault_secret_names_to_remove(
    previously_owned: &[String],
    desired: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut removed = previously_owned
        .iter()
        .filter(|name| !desired.contains_key(*name))
        .cloned()
        .collect::<Vec<_>>();
    if !removed.iter().any(|name| name == ENV_ALIEN_COMMANDS_TOKEN) {
        removed.push(ENV_ALIEN_COMMANDS_TOKEN.to_string());
    }
    removed
}

/// Fingerprint of the runtime-owned monitoring secrets, so a changed header rolls the worker.
/// Keyed, so a copy of the worker settings cannot be used to test guesses at the headers.
fn runtime_monitoring_secrets_hash(monitoring: &OtlpConfig) -> Result<String> {
    let key = process_digest_key()?;
    let mut derive = HmacSha256::new_from_slice(&key).expect("HMAC accepts any key length");
    derive.update(b"alien-runtime-secrets\0");
    let derived = derive.finalize().into_bytes();

    let mut mac = HmacSha256::new_from_slice(&derived).expect("HMAC accepts any key length");
    mac.update(monitoring.logs_auth_header.as_bytes());
    if monitoring.metrics_endpoint.is_some() {
        mac.update(b"\0metrics\0");
        mac.update(
            monitoring
                .metrics_auth_header
                .as_ref()
                .unwrap_or(&monitoring.logs_auth_header)
                .as_bytes(),
        );
    }
    Ok(format!("{:x}", mac.finalize().into_bytes()))
}

fn process_digest_key() -> Result<[u8; 32]> {
    #[cfg(test)]
    let key = alien_core::secrets_digest_key::get().or(Some([7; 32]));
    #[cfg(not(test))]
    let key = alien_core::secrets_digest_key::get();
    key.ok_or_else(|| {
        AlienError::new(ErrorData::InternalError {
            message: "No secrets digest key is set; the embedding process must call \
                      set_secrets_digest_key"
                .to_string(),
        })
    })
}

/// Sets the key that digests of secret values are computed with.
///
/// Runtime metadata may be stored by a separate control plane, so the digest of
/// the secrets last written to the vault is keyed: a plain digest would let
/// whoever stores it test guesses for a weak secret. Every process that steps
/// the same deployments must use the same key, from storage the control plane
/// can't read. Without a key, syncing secrets fails. Setting the key that is
/// already set is allowed; a different key is an error.
pub fn set_secrets_digest_key(key: [u8; 32]) -> Result<()> {
    match alien_core::secrets_digest_key::set_if_unset(key) {
        true => Ok(()),
        false if alien_core::secrets_digest_key::get() == Some(key) => Ok(()),
        false => Err(AlienError::new(ErrorData::InternalError {
            message: "A different secrets digest key is already set for this process".to_string(),
        })),
    }
}

/// Sets the key unless one is already set, and returns whether this call set it.
///
/// For managers built several times in one process, each reading its own key
/// file: the first key wins.
pub fn set_secrets_digest_key_if_unset(key: [u8; 32]) -> bool {
    alien_core::secrets_digest_key::set_if_unset(key)
}

/// Uses a random key that lives as long as this process.
///
/// For a process that is the only one to step its deployments and keeps no
/// digest across restarts, such as a one-shot CLI run. After a restart the
/// stored digest never matches, so the first sync writes the secrets again.
pub fn set_ephemeral_secrets_digest_key() {
    let mut key = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut key);
    alien_core::secrets_digest_key::set_if_unset(key);
}

/// Whether a key has been set, by [`set_secrets_digest_key`] or
/// [`set_ephemeral_secrets_digest_key`].
pub fn secrets_digest_key_is_set() -> bool {
    alien_core::secrets_digest_key::get().is_some()
}

/// Digest of the secrets last written to the vault, recorded in runtime
/// metadata to skip unchanged syncs. Keyed per deployment (by its resource
/// prefix) from the process's key; see [`set_secrets_digest_key`]. A digest from
/// before the key, or from another key, never matches, so it reads as changed
/// and the secrets are written again once.
fn secrets_sync_hash(
    deployment_scope: &str,
    desired_secrets: &BTreeMap<String, String>,
) -> Result<String> {
    // Unit tests step deployments without an embedding process to set the key.
    #[cfg(test)]
    let key = alien_core::secrets_digest_key::get().or(Some([7; 32]));
    #[cfg(not(test))]
    let key = alien_core::secrets_digest_key::get();
    configured_secrets_sync_hash(key.as_ref(), deployment_scope, desired_secrets)
}

fn configured_secrets_sync_hash(
    key: Option<&[u8; 32]>,
    deployment_scope: &str,
    desired_secrets: &BTreeMap<String, String>,
) -> Result<String> {
    let key = key.ok_or_else(|| {
        AlienError::new(ErrorData::InternalError {
            message: "No secrets digest key is set; the embedding process must call \
                      set_secrets_digest_key"
                .to_string(),
        })
    })?;
    Ok(keyed_secrets_sync_hash(
        key,
        deployment_scope,
        desired_secrets,
    ))
}

fn keyed_secrets_sync_hash(
    key: &[u8; 32],
    deployment_scope: &str,
    desired_secrets: &BTreeMap<String, String>,
) -> String {
    let mut derive = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    derive.update(b"alien-secrets-sync\0");
    derive.update(deployment_scope.as_bytes());
    let deployment_key = derive.finalize().into_bytes();

    let mut mac = HmacSha256::new_from_slice(&deployment_key).expect("HMAC accepts any key length");
    mac.update(SECRETS_SYNC_SCHEMA_VERSION);
    for (name, value) in desired_secrets {
        mac.update(name.as_bytes());
        mac.update(b"\0");
        mac.update(value.as_bytes());
        mac.update(b"\0");
    }
    format!("{:x}", mac.finalize().into_bytes())
}

/// Keyed digest of one value held by a manager, as lowercase hex.
///
/// `HMAC(HMAC(K, "alien-values\0" || scope), slot || 0x00 || value)` with `K`
/// the process's key (see [`set_secrets_digest_key`]). The scope (`dep:<id>`)
/// is part of the key, so the same value in two deployments has two digests
/// and a digest cannot be matched across deployments. The control plane
/// stores the digest to notice changes and cannot use it to test guesses.
pub fn value_digest(scope: &str, slot: &str, value: &str) -> Result<String> {
    let key = process_digest_key()?;
    Ok(keyed_value_digest(&key, scope, slot, value))
}

/// Fingerprint of a deployment's environment variables, as `env-<hex>`.
///
/// Workloads carry it (in `ALIEN_SECRETS`) so a changed variable rolls them
/// out. It is keyed from the process's key (see [`set_secrets_digest_key`]),
/// so a copy of the workload settings cannot be used to test guesses at the
/// values.
pub fn environment_snapshot_hash(variables: &[EnvironmentVariable]) -> Result<String> {
    let key = process_digest_key()?;
    let mut derive = HmacSha256::new_from_slice(&key).expect("HMAC accepts any key length");
    derive.update(b"alien-env-snapshot\0");
    let snapshot_key = derive.finalize().into_bytes();

    let mut mac = HmacSha256::new_from_slice(&snapshot_key).expect("HMAC accepts any key length");
    for variable in variables {
        mac.update(variable.name.as_bytes());
        mac.update(b"=");
        mac.update(variable.value.as_bytes());
        mac.update(b"\n");
    }
    Ok(format!("env-{:x}", mac.finalize().into_bytes()))
}

/// Deploy 1 upgrade check: delete it, with the old hash functions below, in Deploy 2.
///
/// The hashes a workload carries were plain SHA-256 values before they were keyed. A workload
/// saved with an old hash and unchanged values must not roll because the hash is now keyed.
/// For each compute resource whose `ALIEN_SECRETS` carries the old hash of the snapshot's
/// variables, and each worker whose `ALIEN_RUNTIME_SECRETS` carries the old hash of the
/// monitoring headers, this rewrites the hash to the keyed one, so the resource compares equal
/// to its desired config. A hash that matches neither is left alone: its values changed and
/// the resource rolls. Returns the number of hashes rewritten.
pub(crate) fn adopt_unkeyed_hashes(
    stack_state: &mut StackState,
    snapshot: &EnvironmentVariablesSnapshot,
    monitoring: Option<&OtlpConfig>,
) -> Result<usize> {
    let unkeyed_environment_hash = unkeyed_environment_snapshot_hash(&snapshot.variables);
    let runtime_hashes = monitoring
        .map(|monitoring| {
            Ok::<_, AlienError<ErrorData>>((
                unkeyed_runtime_monitoring_secrets_hash(monitoring),
                runtime_monitoring_secrets_hash(monitoring)?,
            ))
        })
        .transpose()?;

    let mut adopted = 0;
    for (resource_id, resource_state) in stack_state.resources.iter_mut() {
        // The keyed hash is over the variables that apply to this resource, as injection
        // computes it, so an unchanged resource compares equal to its desired config.
        let applicable: Vec<EnvironmentVariable> = snapshot
            .variables
            .iter()
            .filter(|variable| {
                alien_core::environment_variable_applies(&variable.target_resources, resource_id)
            })
            .cloned()
            .collect();
        let environment_hashes = (
            unkeyed_environment_hash.clone(),
            environment_snapshot_hash(&applicable)?,
        );
        let configs = std::iter::once(&mut resource_state.config)
            .chain(resource_state.previous_config.as_mut());
        for config in configs {
            let Some(environment) = compute_environment_mut(config) else {
                continue;
            };
            if let Some(stored) = environment.get_mut(ENV_ALIEN_SECRETS) {
                adopted += usize::from(adopt_hash::<AlienSecretsConfig>(
                    stored,
                    &environment_hashes,
                    |config| &mut config.hash,
                )?);
            }
            if let (Some(stored), Some(hashes)) = (
                environment.get_mut(ENV_ALIEN_RUNTIME_SECRETS),
                &runtime_hashes,
            ) {
                adopted += usize::from(adopt_hash::<AlienRuntimeSecretsConfig>(
                    stored,
                    hashes,
                    |config| &mut config.hash,
                )?);
            }
        }
    }
    if adopted > 0 {
        info!(
            adopted,
            "Rewrote unkeyed workload hashes of unchanged values to keyed hashes"
        );
    }
    Ok(adopted)
}

/// Rewrites the hash in a stored JSON setting from `old` to `keyed`, when it equals `old`.
fn adopt_hash<T: Serialize + serde::de::DeserializeOwned>(
    stored: &mut String,
    (old, keyed): &(String, String),
    hash_of: impl Fn(&mut T) -> &mut String,
) -> Result<bool> {
    let Ok(mut parsed) = serde_json::from_str::<T>(stored) else {
        return Ok(false);
    };
    let hash = hash_of(&mut parsed);
    if hash != old || hash == keyed {
        return Ok(false);
    }
    *hash = keyed.clone();
    *stored =
        serde_json::to_string(&parsed)
            .into_alien_error()
            .context(ErrorData::InternalError {
                message: "Failed to serialize a workload hash setting".to_string(),
            })?;
    Ok(true)
}

/// The environment hash before it was keyed. Used only by [`adopt_unkeyed_hashes`].
fn unkeyed_environment_snapshot_hash(variables: &[EnvironmentVariable]) -> String {
    let mut hasher = Sha256::new();
    for variable in variables {
        hasher.update(variable.name.as_bytes());
        hasher.update(b"=");
        hasher.update(variable.value.as_bytes());
        hasher.update(b"\n");
    }
    format!("env-{:x}", hasher.finalize())
}

/// The monitoring secrets hash before it was keyed. Used only by [`adopt_unkeyed_hashes`].
fn unkeyed_runtime_monitoring_secrets_hash(monitoring: &OtlpConfig) -> String {
    let mut hasher = Sha256::new();
    hasher.update(monitoring.logs_auth_header.as_bytes());
    if monitoring.metrics_endpoint.is_some() {
        hasher.update(b"\0metrics\0");
        hasher.update(
            monitoring
                .metrics_auth_header
                .as_ref()
                .unwrap_or(&monitoring.logs_auth_header)
                .as_bytes(),
        );
    }
    format!("{:x}", hasher.finalize())
}

const HELD_VALUE_PREFIX: &str = "alien-held:";

/// The environment of a compute resource's config, if it is one.
fn compute_environment_mut(
    resource: &mut alien_core::Resource,
) -> Option<&mut HashMap<String, String>> {
    if resource.downcast_ref::<alien_core::Worker>().is_some() {
        return resource
            .downcast_mut::<alien_core::Worker>()
            .map(|r| &mut r.environment);
    }
    if resource.downcast_ref::<alien_core::Container>().is_some() {
        return resource
            .downcast_mut::<alien_core::Container>()
            .map(|r| &mut r.environment);
    }
    resource
        .downcast_mut::<alien_core::Daemon>()
        .map(|r| &mut r.environment)
}

fn held_value_marker(scope: &str, name: &str, value: &str) -> Result<String> {
    Ok(format!(
        "{HELD_VALUE_PREFIX}{}",
        value_digest(scope, &format!("env:{name}"), value)?
    ))
}

/// Replaces values a manager holds in `scope` (`held`: name and value) in the compute
/// resources' environments with `alien-held:<digest>`, so the state it hands
/// to a control plane carries no deployment value. Environment entries that
/// differ from the held value are left as they are.
pub fn redact_held_values(
    stack_state: &mut StackState,
    scope: &str,
    held: &[(String, String)],
) -> Result<()> {
    rewrite_held_values(stack_state, held, |name, value, current| {
        Ok((current == value)
            .then(|| held_value_marker(scope, name, value))
            .transpose()?)
    })
}

/// Like [`redact_held_values`], for values known only by the digest a sender
/// planned them with (`planned`: name and digest of `env:NAME`). An
/// environment entry whose own digest equals the planned one is replaced with
/// the same marker, so a value that was changed or deleted on the manager
/// after the step loaded it is still kept out of saved state.
pub fn redact_planned_values(
    stack_state: &mut StackState,
    scope: &str,
    planned: &[(String, String)],
) -> Result<()> {
    rewrite_held_values(stack_state, planned, |name, digest, current| {
        Ok(
            (value_digest(scope, &format!("env:{name}"), current)? == digest)
                .then(|| format!("{HELD_VALUE_PREFIX}{digest}")),
        )
    })
}

/// Replaces every compute environment entry whose value equals one of
/// `values` (`slot` and value) with `alien-held:<digest of that slot>`,
/// whatever the entry is named. For state whose environment names are not
/// known, because the stack that maps held inputs to variables is gone.
/// Empty values are skipped. An entry that only happens to equal a held value
/// is replaced too: that is the cost of not knowing the names.
pub fn redact_values_by_content(
    stack_state: &mut StackState,
    scope: &str,
    values: &[(String, String)],
) -> Result<()> {
    let markers = values
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(slot, value)| {
            Ok((
                value.as_str(),
                format!("{HELD_VALUE_PREFIX}{}", value_digest(scope, slot, value)?),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    if markers.is_empty() {
        return Ok(());
    }
    for resource_state in stack_state.resources.values_mut() {
        let configs = std::iter::once(&mut resource_state.config)
            .chain(resource_state.previous_config.as_mut());
        for config in configs {
            let Some(environment) = compute_environment_mut(config) else {
                continue;
            };
            for current in environment.values_mut() {
                if let Some((_, marker)) = markers.iter().find(|(value, _)| *value == current) {
                    *current = marker.clone();
                }
            }
        }
    }
    Ok(())
}

/// Undoes [`redact_held_values`] for the values `held` now has. A marker for
/// a value that has since changed stays, so it differs from the desired
/// environment and the resource is updated.
pub fn restore_held_values(
    stack_state: &mut StackState,
    scope: &str,
    held: &[(String, String)],
) -> Result<()> {
    rewrite_held_values(stack_state, held, |name, value, current| {
        Ok((current == held_value_marker(scope, name, value)?).then(|| value.to_string()))
    })
}

fn rewrite_held_values(
    stack_state: &mut StackState,
    held: &[(String, String)],
    replacement: impl Fn(&str, &str, &str) -> Result<Option<String>>,
) -> Result<()> {
    if held.is_empty() {
        return Ok(());
    }
    for resource_state in stack_state.resources.values_mut() {
        let configs = std::iter::once(&mut resource_state.config)
            .chain(resource_state.previous_config.as_mut());
        for config in configs {
            let Some(environment) = compute_environment_mut(config) else {
                continue;
            };
            for (name, value) in held {
                if let Some(current) = environment.get(name) {
                    if let Some(next) = replacement(name, value, current)? {
                        environment.insert(name.clone(), next);
                    }
                }
            }
        }
    }
    Ok(())
}

fn keyed_value_digest(key: &[u8; 32], scope: &str, slot: &str, value: &str) -> String {
    let mut derive = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    derive.update(b"alien-values\0");
    derive.update(scope.as_bytes());
    let value_key = derive.finalize().into_bytes();

    let mut mac = HmacSha256::new_from_slice(&value_key).expect("HMAC accepts any key length");
    mac.update(slot.as_bytes());
    mac.update(b"\0");
    mac.update(value.as_bytes());
    format!("{:x}", mac.finalize().into_bytes())
}

/// Interrupts all non-terminal, non-failed resources when a deployment failure is detected.
///
/// When one resource fails and the deployment stops, other resources may be left in
/// intermediate states (`Provisioning`, `Updating`, `Deleting`, `Pending`). This function
/// transitions them to their corresponding `*Failed` status with a `DeploymentInterrupted`
/// error, while preserving their controller state in `last_failed_state` for retry.
///
/// On retry, `retry_failed()` restores each interrupted resource from `last_failed_state`,
/// allowing it to resume exactly where it was interrupted.
///
/// # Arguments
/// * `stack_state` - The stack state to modify (mutable)
/// * `failed_resources` - The resources that actually failed (used to build the error message)
/// * `lifecycle` - Limit interruption to the resources owned by the failing phase, if specified
pub fn interrupt_in_progress_resources(
    stack_state: &mut StackState,
    failed_resources: &[(&str, &str)], // (resource_id, resource_type)
    lifecycle: Option<ResourceLifecycle>,
) -> Result<()> {
    // Pick the first real failure to reference in the interrupted error message.
    // If there are no failures yet (shouldn't happen), fall back to a generic message.
    let (ref_id, ref_type) = failed_resources
        .first()
        .copied()
        .unwrap_or(("unknown", "unknown"));

    let interrupted_error = AlienError::new(ErrorData::DeploymentInterrupted {
        failed_resource_id: ref_id.to_string(),
        failed_resource_type: ref_type.to_string(),
    })
    .into_generic();

    for resource_state in stack_state.resources.values_mut() {
        if lifecycle.is_some() && resource_state.lifecycle != lifecycle {
            continue;
        }
        let interrupted_status = match resource_state.status {
            // Already terminal — don't touch it.
            ResourceStatus::Running
            | ResourceStatus::Deleted
            | ResourceStatus::TeardownRequired
            | ResourceStatus::ProvisionFailed
            | ResourceStatus::UpdateFailed
            | ResourceStatus::DeleteFailed
            | ResourceStatus::RefreshFailed => continue,

            ResourceStatus::Provisioning | ResourceStatus::Pending => {
                ResourceStatus::ProvisionFailed
            }
            ResourceStatus::Updating => ResourceStatus::UpdateFailed,
            ResourceStatus::Deleting => ResourceStatus::DeleteFailed,
        };

        // Preserve the current controller state in last_failed_state so retry can resume from here.
        // For Pending resources (no controller yet), last_failed_state stays None and retry_failed()
        // will reset them back to Pending.
        resource_state.last_failed_state = resource_state.internal_state.clone();
        resource_state.status = interrupted_status;
        resource_state.progress = None;
        resource_state.error = Some(interrupted_error.clone());
        resource_state.retry_attempt = 0;
        resource_state
            .settle_failed_controller()
            .context(ErrorData::StackExecutionFailed {
                message: format!(
                    "Failed to record the interruption of '{}'",
                    resource_state.config.id()
                ),
            })?;
    }
    Ok(())
}

/// The deployment error for a stack whose every failure waits for the installation's setup to
/// run again (see [`alien_infra::requires_setup_rerun`]).
///
/// `None` when nothing failed, or when any failure needs something other than setup: waiting
/// for setup would hide that failure, which a retry reports instead. Resources interrupted by
/// a sibling's failure are not failures of their own.
pub(crate) fn setup_required_error(stack_state: &StackState) -> Option<AlienError<ErrorData>> {
    let mut waiting = Vec::new();
    for (resource_id, resource) in &stack_state.resources {
        if !matches!(
            resource.status,
            ResourceStatus::ProvisionFailed
                | ResourceStatus::UpdateFailed
                | ResourceStatus::DeleteFailed
                | ResourceStatus::RefreshFailed
        ) {
            continue;
        }
        let error = resource.error.as_ref()?;
        if error.code == "DEPLOYMENT_INTERRUPTED" {
            continue;
        }
        if !alien_infra::requires_setup_rerun(error) {
            return None;
        }
        waiting.push((resource_id.clone(), error.message.clone()));
    }
    if waiting.is_empty() {
        return None;
    }
    waiting.sort();
    let summary = waiting
        .iter()
        .map(|(resource_id, message)| format!("'{resource_id}': {message}"))
        .collect::<Vec<_>>()
        .join("; ");
    Some(AlienError::new(ErrorData::ResourceSetupRequired {
        resource_ids: waiting
            .into_iter()
            .map(|(resource_id, _)| resource_id)
            .collect(),
        summary,
    }))
}

/// Whether `stack_state` has failed resources and every one of them was interrupted by another
/// resource's failure.
///
/// The failure that interrupted them is no longer recorded, so it has been repaired, and the
/// interrupted resources can resume where they stopped.
pub(crate) fn only_interrupted_failures(stack_state: &StackState) -> bool {
    let mut failed = stack_state
        .resources
        .values()
        .filter(|resource| {
            matches!(
                resource.status,
                ResourceStatus::ProvisionFailed
                    | ResourceStatus::UpdateFailed
                    | ResourceStatus::DeleteFailed
                    | ResourceStatus::RefreshFailed
            )
        })
        .peekable();
    failed.peek().is_some()
        && failed.all(|resource| {
            resource
                .error
                .as_ref()
                .is_some_and(|error| error.code == "DEPLOYMENT_INTERRUPTED")
        })
}

/// Creates an aggregated error from resource errors in a stack state.
///
/// Collects errors from all failed resources. Resources that carry a
/// `DEPLOYMENT_INTERRUPTED` error (stopped as a side-effect of a sibling failure)
/// are counted separately and excluded from `resource_errors` so the caller gets
/// an accurate picture of what actually broke vs. what was collateral damage.
///
/// Returns `None` if no resources carry a real failure. Interrupted resources
/// are fallout from another failure, not a standalone headline cause.
pub fn create_aggregated_error_from_stack_state(stack_state: &StackState) -> Option<AlienError> {
    use crate::error::ResourceError;

    let mut resource_errors: Vec<ResourceError> = Vec::new();
    let mut interrupted_resources: usize = 0;

    for resource in stack_state.resources.values() {
        let Some(error) = resource.error.as_ref() else {
            continue;
        };

        if error.code == "DEPLOYMENT_INTERRUPTED" {
            interrupted_resources += 1;
        } else {
            resource_errors.push(ResourceError {
                resource_id: resource.config.id().to_string(),
                resource_type: resource.resource_type.clone(),
                error: Some(error.clone().into_generic()),
            });
        }
    }

    if resource_errors.is_empty() {
        return None;
    }

    let total_resources = stack_state.resources.len();
    let failed_resources = resource_errors.len();

    Some(
        AlienError::new(ErrorData::DeploymentFailed {
            resource_errors,
            total_resources,
            failed_resources,
            interrupted_resources,
        })
        .into_generic(),
    )
}

/// Derive the single headline deployment error from durable deployment state.
///
/// Deployment-level errors win because they describe failures outside a
/// specific resource. Resource controller errors remain preserved on
/// `StackState.resources[*].error` and are summarized only when there is no
/// deployment-level error.
pub fn deployment_headline_error_from_state(
    state: &alien_core::DeploymentState,
) -> Option<AlienError> {
    let deployment_error = deployment_state_error_from_headline(state.error.clone());
    if deployment_error.is_some() {
        return deployment_error;
    }

    if !state.status.is_failed() {
        return None;
    }

    state
        .stack_state
        .as_ref()
        .and_then(create_aggregated_error_from_stack_state)
}

/// Removes a derived resource-error summary before rebuilding deployment state.
///
/// DEPLOYMENT_FAILED with resource counts is a display projection of
/// StackState resource errors, not a deployment-level error.
pub fn deployment_state_error_from_headline(error: Option<AlienError>) -> Option<AlienError> {
    error.filter(|error| !is_resource_error_headline(error))
}

fn is_resource_error_headline(error: &AlienError) -> bool {
    if error.code != "DEPLOYMENT_FAILED" {
        return false;
    }

    let Some(context) = error
        .context
        .as_ref()
        .and_then(serde_json::Value::as_object)
    else {
        return false;
    };

    context
        .get("resource_errors")
        .is_some_and(serde_json::Value::is_array)
        && context
            .get("total_resources")
            .is_some_and(serde_json::Value::is_number)
        && context
            .get("failed_resources")
            .is_some_and(serde_json::Value::is_number)
        && context
            .get("interrupted_resources")
            .is_some_and(serde_json::Value::is_number)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_stored_cloud_deployer_secrets_binding_is_read_as_the_kubernetes_secret_pods_read() {
        let mut state = StackState::new(Platform::Kubernetes);
        state.resource_prefix = "acme-prod".to_string();
        let kubernetes =
            ClientConfig::Kubernetes(Box::new(alien_core::KubernetesClientConfig::InCluster {
                namespace: Some("apps".to_string()),
                additional_headers: None,
            }));
        // A deployment registered before this rule: the vault is bound to Secret Manager.
        let stored = VaultBinding::secret_manager("acme-prod-deployer-secrets");
        let binding =
            kubernetes_deployer_secrets_binding(Platform::Kubernetes, &stored, &state, &kubernetes)
                .expect("a cloud binding on a Kubernetes target is replaced");
        assert_eq!(
            binding,
            VaultBinding::kubernetes_secret("apps", "acme-prod-deployer-secrets")
        );
        // The name reports (and so each pod's secretKeyRef) carry is the Secret's name, in
        // the release namespace.
        let location = deployer_secret_location(
            &binding,
            "db-password",
            &DeployerSecretLocationContext::default(),
        )
        .expect("location");
        assert_eq!(
            location.store,
            alien_core::DeployerSecretStore::KubernetesSecret
        );

        // A Kubernetes binding, or any other platform, is left as stored.
        assert!(kubernetes_deployer_secrets_binding(
            Platform::Kubernetes,
            &binding,
            &state,
            &kubernetes
        )
        .is_none());
        assert!(
            kubernetes_deployer_secrets_binding(Platform::Gcp, &stored, &state, &kubernetes)
                .is_none()
        );
    }

    use super::*;

    const OTEL_EXPORTER_OTLP_HEADERS: &str = "OTEL_EXPORTER_OTLP_HEADERS";
    const OTEL_EXPORTER_OTLP_METRICS_HEADERS: &str = "OTEL_EXPORTER_OTLP_METRICS_HEADERS";

    // ── inject_environment_variables tests ──────────────────────────

    use alien_core::{
        DeploymentState, DeploymentStatus, ExternalBindings, Platform, Resource, ResourceEntry,
        ResourceLifecycle, ResourceStatus, RuntimeMetadata, StackResourceState, StackSettings,
        Vault, VaultBinding, Worker, WorkerCode,
    };
    use alien_error::GenericError;
    use indexmap::IndexMap;

    /// A worker as the executor recorded it: its config injected with deployer secrets whose
    /// store version is `version`, failed mid-update.
    fn failed_worker_with_deployer_secret(
        image: &str,
        version: &str,
    ) -> (Resource, StackResourceState) {
        let mut worker = Worker::new("api".to_string())
            .code(WorkerCode::Image {
                image: image.to_string(),
            })
            .permissions("default".to_string())
            .build();
        let secret = DeployerSecretEnv {
            name: "API_KEY".to_string(),
            vault_key: "api-key".to_string(),
            secret_name: "stack-api-key".to_string(),
            vault_name: None,
            label: "API key".to_string(),
            required: true,
            version: Some(version.to_string()),
        };
        inject_into_environment(
            "api",
            ComputeKind::Worker,
            &mut worker.environment,
            &make_snapshot(&[("PLAIN_VAR", "plain")], &[]),
            Platform::Aws,
            &[secret],
        )
        .expect("inject");
        let resource = Resource::new(worker);
        let mut state = StackResourceState::new_pending(
            Worker::RESOURCE_TYPE.to_string(),
            resource.clone(),
            Some(ResourceLifecycle::Live),
            vec![],
        );
        state.status = ResourceStatus::UpdateFailed;
        let checkpoint: Box<dyn alien_infra::ResourceController> = Box::new(
            serde_json::from_value::<alien_infra::TestWorkerController>(serde_json::json!({
                "state": "updateCodePolling",
                "identifier": "test:worker:api"
            }))
            .expect("checkpoint"),
        );
        state
            .set_internal_controller(Some(checkpoint.clone()))
            .expect("controller");
        state
            .set_last_failed_controller(Some(checkpoint))
            .expect("checkpoint");
        (resource, state)
    }

    fn stack_with(resource: Resource) -> Stack {
        let mut stack = Stack::new("retry".to_string()).build();
        stack.resources.insert(
            resource.id().to_string(),
            ResourceEntry {
                config: resource,
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
        stack
    }

    /// Deployer-secret metadata is refreshed from the secret store while a deployment runs. A
    /// failure whose config differs only there (a rewritten secret under a new version) is the
    /// same update and resumes; one with a real change does not.
    #[test]
    fn retry_ignores_deployer_secret_metadata_when_comparing_configs() {
        let (_, recorded) = failed_worker_with_deployer_secret("api:v1", "1");

        let (same, _) = failed_worker_with_deployer_secret("api:v1", "1");
        let mut state = StackState::new(Platform::Aws);
        state.resources.insert("api".to_string(), recorded.clone());
        let outcome = resume_unchanged_failed_resources(&mut state, &stack_with(same), |_| true)
            .expect("retry");
        assert_eq!(outcome.retried, ["api"], "same metadata resumes");

        let (rewritten, _) = failed_worker_with_deployer_secret("api:v1", "2");
        let mut state = StackState::new(Platform::Aws);
        state.resources.insert("api".to_string(), recorded.clone());
        let outcome =
            resume_unchanged_failed_resources(&mut state, &stack_with(rewritten), |_| true)
                .expect("retry");
        assert_eq!(outcome.retried, ["api"], "a new secret version resumes");
        assert!(outcome.unresumed.is_empty());
        assert_eq!(state.resources["api"].status, ResourceStatus::Updating);

        let (changed, _) = failed_worker_with_deployer_secret("api:v2", "1");
        let mut state = StackState::new(Platform::Aws);
        state.resources.insert("api".to_string(), recorded);
        let outcome = resume_unchanged_failed_resources(&mut state, &stack_with(changed), |_| true)
            .expect("retry");
        assert!(outcome.retried.is_empty());
        assert_eq!(outcome.unresumed.len(), 1, "a new image is a real change");
    }

    /// A refresh-failed workload whose target config changed is left for the planner. Resuming
    /// it would re-apply the OLD config (the planner skips config changes on a resource that is
    /// already updating), so a fix release over a crash-looping workload would redeploy the
    /// broken spec.
    #[test]
    fn retry_leaves_a_refresh_failed_resource_with_a_changed_config_to_the_planner() {
        let (_, mut recorded) = failed_worker_with_deployer_secret("api:v1", "1");
        recorded.status = ResourceStatus::RefreshFailed;

        let (same, _) = failed_worker_with_deployer_secret("api:v1", "1");
        let mut state = StackState::new(Platform::Aws);
        state.resources.insert("api".to_string(), recorded.clone());
        let outcome = resume_unchanged_failed_resources(&mut state, &stack_with(same), |_| true)
            .expect("retry");
        assert_eq!(outcome.retried, ["api"], "an unchanged refresh failure resumes");

        let (fixed, _) = failed_worker_with_deployer_secret("api:v2", "1");
        let mut state = StackState::new(Platform::Aws);
        state.resources.insert("api".to_string(), recorded);
        let outcome = resume_unchanged_failed_resources(&mut state, &stack_with(fixed), |_| true)
            .expect("retry");
        assert!(outcome.retried.is_empty(), "a changed config is not re-applied as it was");
        assert_eq!(state.resources["api"].status, ResourceStatus::RefreshFailed);
        assert_eq!(outcome.unresumed.len(), 1);
    }

    fn make_snapshot(
        plain: &[(&str, &str)],
        secret: &[(&str, &str)],
    ) -> EnvironmentVariablesSnapshot {
        let mut variables = Vec::new();
        for (name, value) in plain {
            variables.push(EnvironmentVariable {
                name: name.to_string(),
                value: value.to_string(),
                var_type: EnvironmentVariableType::Plain,
                target_resources: None,
            });
        }
        for (name, value) in secret {
            variables.push(EnvironmentVariable {
                name: name.to_string(),
                value: value.to_string(),
                var_type: EnvironmentVariableType::Secret,
                target_resources: None,
            });
        }
        EnvironmentVariablesSnapshot {
            variables,
            hash: "test-hash".to_string(),
            created_at: String::new(),
        }
    }

    fn make_config(snapshot: EnvironmentVariablesSnapshot) -> DeploymentConfig {
        DeploymentConfig::builder()
            .stack_settings(StackSettings::default())
            .environment_variables(snapshot)
            .allow_frozen_changes(false)
            .external_bindings(ExternalBindings::default())
            .build()
    }

    #[tokio::test]
    async fn stored_secret_presence_skips_vault_checks_for_both_provider_kinds() {
        let mut stack = make_single_function_stack("demo-worker");
        stack.inputs = vec![serde_json::from_value(serde_json::json!({
            "id": "apiKey", "kind": "secret", "providedBy": ["developer", "deployer"],
            "required": true, "label": "API key", "description": ""
        }))
        .unwrap()];
        let mut config = make_config(make_snapshot(&[], &[]));
        config.stored_secret_input_ids = Some(vec!["apiKey".to_string()]);
        let mut state = StackState::new(Platform::Test);
        let reports =
            check_deployer_secrets(&stack, &state, &ClientConfig::Test, &config, Platform::Test)
                .await
                .unwrap();
        assert!(reports.is_empty());
        assert!(config.input_values.is_empty());
        let missing = DeployerSecretReport {
            input_id: "apiKey".to_string(),
            label: "API key".to_string(),
            required: true,
            status: DeployerSecretStatus::Missing,
            message: None,
            version: None,
            location: alien_core::DeployerSecretLocation {
                commands: None,
                store: alien_core::DeployerSecretStore::LocalVault,
                name: "input-api-key".to_string(),
                vault_name: None,
                console_url: None,
                cli_command: String::new(),
                delete_command: None,
            },
        };
        assert!(deployer_secrets_blocking_start(
            &stack,
            &config,
            Platform::Test,
            &[missing.clone()]
        )
        .is_empty());
        config.stored_secret_input_ids = Some(Vec::new());
        let reports =
            check_deployer_secrets(&stack, &state, &ClientConfig::Test, &config, Platform::Test)
                .await
                .unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].status, DeployerSecretStatus::Missing);
        assert!(reports[0]
            .message
            .as_deref()
            .unwrap()
            .contains("Setup required"));
        state.resources.insert(
            alien_core::DEPLOYER_SECRETS_VAULT_ID.to_string(),
            StackResourceState::new_pending(
                Vault::RESOURCE_TYPE.to_string(),
                Resource::new(
                    Vault::new(alien_core::DEPLOYER_SECRETS_VAULT_ID.to_string()).build(),
                ),
                Some(ResourceLifecycle::Frozen),
                Vec::new(),
            ),
        );
        assert!(check_deployer_secrets(
            &stack,
            &state,
            &ClientConfig::Test,
            &config,
            Platform::Test
        )
        .await
        .is_err());
        assert_eq!(
            deployer_secrets_blocking_start(&stack, &config, Platform::Test, &[missing.clone()])
                .len(),
            1
        );
        config.stored_secret_input_ids = Some(vec!["apiKey".to_string()]);
        stack.inputs[0].provided_by = vec![alien_core::StackInputProvider::Deployer];
        assert!(check_deployer_secrets(
            &stack,
            &state,
            &ClientConfig::Test,
            &config,
            Platform::Test
        )
        .await
        .unwrap()
        .is_empty());
        assert!(
            deployer_secrets_blocking_start(&stack, &config, Platform::Test, &[missing]).is_empty(),
            "stored inputs keep their delivery regardless of native vault presence"
        );
    }

    fn make_single_function_stack(function_id: &str) -> Stack {
        let function = Worker::new(function_id.to_string())
            .code(WorkerCode::Image {
                image: "test:latest".to_string(),
            })
            .permissions("default".to_string())
            .build();

        let mut resources = IndexMap::new();
        resources.insert(
            function_id.to_string(),
            ResourceEntry {
                config: alien_core::Resource::new(function),
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );

        let mut profiles = IndexMap::new();
        profiles.insert("default".to_string(), alien_core::PermissionProfile::new());

        Stack {
            id: "test-stack".to_string(),
            resources,
            permissions: alien_core::PermissionsConfig {
                profiles,
                management: alien_core::ManagementPermissions::Auto,
            },
            supported_platforms: None,
            inputs: Vec::new(),
            dynamic_container_repositories: Vec::new(),
            dynamic_container_image_resources: Vec::new(),
            extensions: Vec::new(),
            operations: None,
            built_architectures: Default::default(),
        }
    }

    /// A prepared stack: preflights add the `secrets` vault whenever a
    /// workload reads secrets from it.
    fn with_secrets_vault(mut stack: Stack) -> Stack {
        stack.resources.insert(
            SECRETS_VAULT_ID.to_string(),
            ResourceEntry {
                config: Resource::new(Vault::new(SECRETS_VAULT_ID.to_string()).build()),
                lifecycle: ResourceLifecycle::Frozen,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );
        stack
    }

    fn make_worker_resource_state(id: &str, error: Option<AlienError>) -> StackResourceState {
        let worker = Worker::new(id.to_string())
            .code(WorkerCode::Image {
                image: "test:latest".to_string(),
            })
            .permissions("default".to_string())
            .build();
        let resource = Resource::new(worker);

        StackResourceState {
            progress: None,
            display_name: None,
            description: None,
            resource_type: resource.resource_type().as_ref().to_string(),
            internal_state: None,
            status: ResourceStatus::ProvisionFailed,
            outputs: None,
            config: resource,
            previous_config: None,
            retry_attempt: 0,
            error,
            lifecycle: Some(ResourceLifecycle::Live),
            controller_platform: None,
            dependencies: Vec::new(),
            last_failed_state: None,
            remote_binding_params: None,
            external_binding: false,
            dependency_update_pending: false,
            requested_update_ran: None,
        }
    }

    fn generic_error(code_message: &str) -> AlienError {
        AlienError::new(GenericError {
            message: code_message.to_string(),
        })
    }

    fn make_deployment_state(
        status: DeploymentStatus,
        stack_state: Option<StackState>,
        error: Option<AlienError>,
    ) -> DeploymentState {
        DeploymentState {
            status,
            platform: Platform::Test,
            current_release: None,
            target_release: None,
            stack_state,
            error,
            environment_info: None,
            runtime_metadata: None,
            retry_requested: false,
            protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
        }
    }

    fn stack_state_with_resource_error() -> StackState {
        let mut stack_state = StackState::new(Platform::Test);
        stack_state.resources.insert(
            "worker".to_string(),
            make_worker_resource_state("worker", Some(generic_error("worker failed"))),
        );
        stack_state
    }

    /// A deployment waits for setup only when every real failure needs setup. A sibling it
    /// interrupted does not count; any other failure does, because only a retry reports it.
    #[test]
    fn only_failures_that_all_need_setup_wait_for_setup() {
        let missing_grant = || {
            AlienError::new(alien_infra::ErrorData::ManagementPermissionMissing {
                resource_id: "db".to_string(),
                operation: "inspect EBS volume growth".to_string(),
                action: "ec2:DescribeVolumesModifications".to_string(),
            })
            .into_generic()
        };
        let interrupted = AlienError::new(ErrorData::DeploymentInterrupted {
            failed_resource_id: "db".to_string(),
            failed_resource_type: "worker".to_string(),
        })
        .into_generic();
        let mut stack_state = StackState::new(Platform::Test);
        stack_state.resources.insert(
            "db".to_string(),
            make_worker_resource_state("db", Some(missing_grant())),
        );
        stack_state.resources.insert(
            "sibling".to_string(),
            make_worker_resource_state("sibling", Some(interrupted)),
        );

        let error = setup_required_error(&stack_state).expect("db waits for setup");
        assert_eq!(error.code, "DEPLOYMENT_RESOURCE_SETUP_REQUIRED");
        assert_eq!(
            error.context.as_ref().unwrap()["resource_ids"],
            serde_json::json!(["db"])
        );
        assert!(error.message.contains("ec2:DescribeVolumesModifications"));
        assert!(
            error.message.contains("retry the deployment"),
            "a stack update does not hand the deployment back: {}",
            error.message
        );

        let mut mixed = stack_state.clone();
        mixed.resources.insert(
            "api".to_string(),
            make_worker_resource_state("api", Some(generic_error("api failed"))),
        );
        assert!(setup_required_error(&mixed).is_none());

        let mut recovered = stack_state;
        recovered.resources.get_mut("db").unwrap().status = ResourceStatus::Running;
        assert!(
            setup_required_error(&recovered).is_none(),
            "a stale error on a running resource is not a failure"
        );
    }

    #[test]
    fn running_deployment_does_not_publish_resource_error_headline() {
        let state = make_deployment_state(
            DeploymentStatus::Running,
            Some(stack_state_with_resource_error()),
            None,
        );

        assert!(deployment_headline_error_from_state(&state).is_none());
    }

    #[test]
    fn failed_deployment_publishes_resource_error_headline() {
        let state = make_deployment_state(
            DeploymentStatus::ProvisioningFailed,
            Some(stack_state_with_resource_error()),
            None,
        );

        let error = deployment_headline_error_from_state(&state).unwrap();
        assert_eq!(error.code, "DEPLOYMENT_FAILED");
    }

    #[test]
    fn derived_resource_headline_is_not_replayed_as_deployment_error() {
        let headline = create_aggregated_error_from_stack_state(&stack_state_with_resource_error());

        assert!(deployment_state_error_from_headline(headline).is_none());
    }

    #[test]
    fn genuine_deployment_error_is_preserved() {
        let error = generic_error("deployment failed");

        let preserved = deployment_state_error_from_headline(Some(error.clone())).unwrap();
        assert_eq!(preserved.code, error.code);
        assert_eq!(preserved.message, error.message);
    }

    #[test]
    fn aggregate_error_ignores_interrupted_only_resources() {
        let mut stack_state = StackState::new(Platform::Test);
        stack_state.resources.insert(
            "skipped".to_string(),
            make_worker_resource_state(
                "skipped",
                Some(
                    AlienError::new(ErrorData::DeploymentInterrupted {
                        failed_resource_id: "failed".to_string(),
                        failed_resource_type: "worker".to_string(),
                    })
                    .into_generic(),
                ),
            ),
        );

        assert!(create_aggregated_error_from_stack_state(&stack_state).is_none());
    }

    #[test]
    fn aggregate_error_counts_failed_and_interrupted_resources() {
        let mut stack_state = StackState::new(Platform::Test);
        stack_state.resources.insert(
            "failed".to_string(),
            make_worker_resource_state("failed", Some(generic_error("worker failed"))),
        );
        stack_state.resources.insert(
            "skipped".to_string(),
            make_worker_resource_state(
                "skipped",
                Some(
                    AlienError::new(ErrorData::DeploymentInterrupted {
                        failed_resource_id: "failed".to_string(),
                        failed_resource_type: "worker".to_string(),
                    })
                    .into_generic(),
                ),
            ),
        );

        let error = create_aggregated_error_from_stack_state(&stack_state)
            .expect("real resource error should create aggregate deployment error");

        assert_eq!(error.code, "DEPLOYMENT_FAILED");
        assert_eq!(
            error.context.as_ref().and_then(|context| context
                .get("failed_resources")
                .and_then(serde_json::Value::as_u64)),
            Some(1)
        );
        assert_eq!(
            error.context.as_ref().and_then(|context| context
                .get("interrupted_resources")
                .and_then(serde_json::Value::as_u64)),
            Some(1)
        );
    }

    #[test]
    fn test_inject_adds_alien_secrets_when_secret_vars_present() {
        set_secrets_digest_key_if_unset([9; 32]);
        let snapshot = make_snapshot(
            &[("PLAIN_VAR", "pv")],
            &[
                ("SECRET_TOKEN", "st"),
                ("SECRET_KEY", "sk"),
                (ENV_ALIEN_COMMANDS_TOKEN, "runtime-only"),
            ],
        );
        let config = make_config(snapshot);
        let mut stack = make_single_function_stack("worker");

        inject_environment_variables(&mut stack, &config, Platform::Aws, &[]).unwrap();

        let func = stack
            .resources
            .get("worker")
            .unwrap()
            .config
            .downcast_ref::<Worker>()
            .unwrap();

        // Plain var injected directly
        assert_eq!(func.environment.get("PLAIN_VAR").unwrap(), "pv");

        // ALIEN_SECRETS present with both secret keys
        let alien_secrets_raw = func.environment.get(ENV_ALIEN_SECRETS).unwrap();
        let parsed: AlienSecretsConfig = serde_json::from_str(alien_secrets_raw).unwrap();
        assert!(parsed.keys.contains(&"SECRET_TOKEN".to_string()));
        assert!(parsed.keys.contains(&"SECRET_KEY".to_string()));
        assert!(!parsed.keys.contains(&ENV_ALIEN_COMMANDS_TOKEN.to_string()));
        assert!(parsed.hash.starts_with("env-"), "{}", parsed.hash);

        // Secret values NOT injected as plain env vars
        assert!(!func.environment.contains_key("SECRET_TOKEN"));
        assert!(!func.environment.contains_key("SECRET_KEY"));
        assert!(!func.environment.contains_key(ENV_ALIEN_COMMANDS_TOKEN));
    }

    #[test]
    fn test_inject_no_alien_secrets_when_only_plain_vars() {
        let snapshot = make_snapshot(&[("APP_ENV", "prod")], &[]);
        let config = make_config(snapshot);
        let mut stack = make_single_function_stack("worker");

        inject_environment_variables(&mut stack, &config, Platform::Aws, &[]).unwrap();

        let func = stack
            .resources
            .get("worker")
            .unwrap()
            .config
            .downcast_ref::<Worker>()
            .unwrap();

        assert_eq!(func.environment.get("APP_ENV").unwrap(), "prod");
        assert!(!func.environment.contains_key(ENV_ALIEN_SECRETS));
    }

    #[test]
    fn test_inject_respects_target_resources_for_secrets() {
        let mut snapshot = make_snapshot(&[], &[]);
        snapshot.variables.push(EnvironmentVariable {
            name: "TARGETED_SECRET".to_string(),
            value: "val".to_string(),
            var_type: EnvironmentVariableType::Secret,
            target_resources: Some(vec!["other-fn".to_string()]),
        });
        let config = make_config(snapshot);
        let mut stack = make_single_function_stack("worker");

        inject_environment_variables(&mut stack, &config, Platform::Aws, &[]).unwrap();

        let func = stack
            .resources
            .get("worker")
            .unwrap()
            .config
            .downcast_ref::<Worker>()
            .unwrap();

        // Secret targeted at "other-fn" should NOT produce ALIEN_SECRETS on "worker"
        assert!(!func.environment.contains_key(ENV_ALIEN_SECRETS));
    }

    /// The held set is exactly what delivery gives the missing secret: the Workers whose
    /// environment carries it, plus what depends on them. A Worker the secret does not target
    /// neither holds nor reads it.
    #[test]
    fn held_set_matches_delivery() {
        let mut stack = make_single_function_stack("reader");
        for id in ["bystander", "dependent"] {
            let entry = make_single_function_stack(id)
                .resources
                .shift_remove(id)
                .unwrap();
            stack.resources.insert(id.to_string(), entry);
        }
        stack.resources.get_mut("dependent").unwrap().dependencies =
            vec![alien_core::ResourceRef::new(
                Worker::RESOURCE_TYPE,
                "reader",
            )];
        stack.inputs = vec![serde_json::from_value(serde_json::json!({
            "id": "apiKey", "kind": "secret", "providedBy": ["deployer"],
            "required": true, "label": "API key", "description": "",
            "env": [{"name": "API_KEY", "targetResources": ["reader"]}]
        }))
        .unwrap()];
        let config = make_config(make_snapshot(&[], &[]));
        let missing = DeployerSecretReport {
            input_id: "apiKey".to_string(),
            label: "API key".to_string(),
            required: true,
            status: DeployerSecretStatus::Missing,
            message: None,
            version: None,
            location: alien_core::DeployerSecretLocation {
                commands: None,
                store: alien_core::DeployerSecretStore::LocalVault,
                name: "input-api-key".to_string(),
                vault_name: None,
                console_url: None,
                cli_command: String::new(),
                delete_command: None,
            },
        };

        let injected = inject_environment_variables(
            &mut stack,
            &config,
            Platform::Aws,
            std::slice::from_ref(&missing),
        )
        .unwrap();
        let held = resources_held_for_missing_secrets(&stack, &injected, &[&missing]);

        let carries_secret = |id: &str| {
            let worker = stack.resources[id].config.downcast_ref::<Worker>().unwrap();
            worker
                .environment
                .values()
                .any(|value| value.contains("input-api-key"))
        };
        assert!(
            carries_secret("reader"),
            "delivery reaches the targeted Worker"
        );
        assert!(!carries_secret("bystander"));
        assert_eq!(
            held,
            BTreeSet::from(["reader".to_string(), "dependent".to_string()])
        );
        assert!(!held.contains("bystander"));
    }

    /// Adds an internet-egress sandbox and the egress gateway container Alien installs for it.
    fn with_managed_gateway(mut stack: Stack) -> Stack {
        let sandbox = alien_core::Sandbox::new("subject".to_string())
            .code(alien_core::SandboxCode::Image {
                image: "test:latest".to_string(),
                bundled_from: None,
            })
            .egress(alien_core::SandboxEgress::Internet)
            .lifecycle(alien_core::SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        let gateway = alien_core::Container::new(
            alien_core::sandbox_egress::SANDBOX_EGRESS_GATEWAY_ID.into(),
        )
        .code(alien_core::ContainerCode::Image {
            image: "test:latest".to_string(),
        })
        .cpu(alien_core::ResourceSpec {
            min: "0.25".to_string(),
            desired: "0.25".to_string(),
        })
        .memory(alien_core::ResourceSpec {
            min: "256Mi".to_string(),
            desired: "256Mi".to_string(),
        })
        .permissions("default".to_string())
        .build();
        for (id, config) in [
            ("subject".to_string(), Resource::new(sandbox)),
            (
                alien_core::sandbox_egress::SANDBOX_EGRESS_GATEWAY_ID.to_string(),
                Resource::new(gateway),
            ),
        ] {
            stack.resources.insert(
                id,
                ResourceEntry {
                    config,
                    lifecycle: ResourceLifecycle::Live,
                    dependencies: Vec::new(),
                    display_name: None,
                    description: None,
                    remote_access: false,
                    enabled_when: None,
                },
            );
        }
        stack
    }

    fn snapshot_with_untargeted_and_targeted_plain_vars() -> EnvironmentVariablesSnapshot {
        let mut snapshot = make_snapshot(&[("APP_FLAG", "on")], &[]);
        snapshot.variables.push(EnvironmentVariable {
            name: "GATEWAY_ONLY".to_string(),
            value: "yes".to_string(),
            var_type: EnvironmentVariableType::Plain,
            target_resources: Some(vec!["sandbox-egress-*".to_string()]),
        });
        snapshot
    }

    /// An untargeted variable is for the stack's own workloads. The egress gateway is a
    /// container Alien adds itself, so it must not receive one (and must not restart when
    /// one changes). Not even a variable that names it does.
    #[test]
    fn untargeted_variables_skip_the_managed_egress_gateway() {
        let gateway_id = alien_core::sandbox_egress::SANDBOX_EGRESS_GATEWAY_ID;
        let config = make_config(snapshot_with_untargeted_and_targeted_plain_vars());
        let mut stack = with_managed_gateway(make_compute_stack());

        inject_environment_variables(&mut stack, &config, Platform::Aws, &[]).unwrap();

        for id in ["worker", "web", "agent"] {
            assert_eq!(
                resource_env(&stack, id).get("APP_FLAG").map(String::as_str),
                Some("on"),
                "application resource '{id}' keeps receiving untargeted variables"
            );
        }
        let gateway_env = resource_env(&stack, gateway_id);
        assert!(
            !gateway_env.contains_key("APP_FLAG"),
            "the gateway must not receive an untargeted variable: {gateway_env:?}"
        );
        assert!(
            !gateway_env.contains_key("GATEWAY_ONLY"),
            "a variable that names the gateway does not reach it either: {gateway_env:?}"
        );
    }

    /// Two Workers with secrets: a change targeted at one changes only that Worker's
    /// `ALIEN_SECRETS`, so the other does not redeploy.
    #[test]
    fn a_targeted_change_redeploys_only_the_worker_it_targets() {
        set_secrets_digest_key_if_unset([9; 32]);
        let secrets_of = |stack: &Stack, id: &str| -> AlienSecretsConfig {
            serde_json::from_str(&resource_env(stack, id)[ENV_ALIEN_SECRETS]).unwrap()
        };
        let build = |value: &str| {
            let mut snapshot = make_snapshot(&[], &[("SHARED", "s")]);
            snapshot.variables.push(EnvironmentVariable {
                name: "ONLY_A".to_string(),
                value: value.to_string(),
                var_type: EnvironmentVariableType::Plain,
                target_resources: Some(vec!["worker-a".to_string()]),
            });
            let mut stack = make_single_function_stack("worker-a");
            let b = make_single_function_stack("worker-b")
                .resources
                .swap_remove("worker-b")
                .unwrap();
            stack.resources.insert("worker-b".to_string(), b);
            inject_environment_variables(&mut stack, &make_config(snapshot), Platform::Aws, &[])
                .unwrap();
            stack
        };
        let before = build("1");
        let after = build("2");
        assert_ne!(
            secrets_of(&before, "worker-a").hash,
            secrets_of(&after, "worker-a").hash
        );
        assert_eq!(
            secrets_of(&before, "worker-b").hash,
            secrets_of(&after, "worker-b").hash
        );
    }

    #[test]
    fn kubernetes_projects_all_compute_secrets_natively() {
        let snapshot = make_snapshot(&[("APP_ENV", "prod")], &[("APP_SECRET", "s3cret")]);
        let config = make_config(snapshot);
        let mut stack = make_compute_stack();

        inject_environment_variables(&mut stack, &config, Platform::Kubernetes, &[]).unwrap();

        // Kubernetes controllers project all compute secrets via secretKeyRef:
        // no pointer and no raw value enters the resource config.
        for id in ["worker", "web", "agent"] {
            let env = resource_env(&stack, id);
            assert!(
                !env.contains_key(ENV_ALIEN_SECRETS),
                "'{id}' must not get ALIEN_SECRETS on Kubernetes"
            );
            assert!(
                !env.contains_key("APP_SECRET"),
                "'{id}' must not get the raw secret value"
            );
            assert_eq!(
                env.get("APP_ENV").unwrap(),
                "prod",
                "'{id}' still gets plain vars"
            );
        }
    }

    #[test]
    fn vault_pointer_is_limited_to_worker_hosts_without_native_projection() {
        // Runtime-less Containers/Daemons have nothing that could load the
        // ALIEN_SECRETS pointer; the hosting layer projects their secrets
        // natively before process start on every platform.
        // Workers keep it only on hosts without native projection.
        for platform in [
            Platform::Local,
            Platform::Test,
            Platform::Aws,
            Platform::Kubernetes,
            Platform::Machines,
        ] {
            let snapshot = make_snapshot(&[], &[("APP_SECRET", "s3cret")]);
            let config = make_config(snapshot);
            let mut stack = make_compute_stack();

            inject_environment_variables(&mut stack, &config, platform, &[]).unwrap();

            let worker_env = resource_env(&stack, "worker");
            assert_eq!(
                worker_env.contains_key(ENV_ALIEN_SECRETS),
                !matches!(platform, Platform::Kubernetes | Platform::Machines),
                "{platform:?}: Worker pointer must match host delivery"
            );
            for id in ["web", "agent"] {
                let env = resource_env(&stack, id);
                assert!(
                    !env.contains_key(ENV_ALIEN_SECRETS),
                    "{platform:?}: runtime-less '{id}' must never receive ALIEN_SECRETS"
                );
            }
        }
    }

    #[test]
    fn test_monitoring_injects_resource_attributes() {
        let mut stack = make_single_function_stack("worker");
        let monitoring = OtlpConfig {
            logs_endpoint: "https://manager.test/v1/logs".to_string(),
            logs_auth_header: "authorization=Bearer token".to_string(),
            metrics_endpoint: None,
            metrics_auth_header: None,
            resource_attributes: std::collections::HashMap::from([
                ("alien.workspace_id".to_string(), "ws_test".to_string()),
                ("alien.deployment_id".to_string(), "dep_test".to_string()),
            ]),
        };

        inject_monitoring_environment_variables(&mut stack, &monitoring, Platform::Aws).unwrap();

        let func = stack
            .resources
            .get("worker")
            .unwrap()
            .config
            .downcast_ref::<Worker>()
            .unwrap();

        let attributes = func.environment.get(OTEL_RESOURCE_ATTRIBUTES).unwrap();
        assert!(attributes.contains("alien.deployment_id=dep_test"));
        assert!(attributes.contains("alien.workspace_id=ws_test"));
    }

    #[test]
    fn test_monitoring_resource_attributes_override_existing_alien_keys() {
        let mut stack = make_single_function_stack("worker");
        stack
            .resources
            .get_mut("worker")
            .unwrap()
            .config
            .downcast_mut::<Worker>()
            .unwrap()
            .environment
            .insert(
                OTEL_RESOURCE_ATTRIBUTES.to_string(),
                "custom=value,alien.deployment_id=wrong".to_string(),
            );
        let monitoring = OtlpConfig {
            logs_endpoint: "https://manager.test/v1/logs".to_string(),
            logs_auth_header: "authorization=Bearer token".to_string(),
            metrics_endpoint: None,
            metrics_auth_header: None,
            resource_attributes: std::collections::HashMap::from([(
                "alien.deployment_id".to_string(),
                "dep_test".to_string(),
            )]),
        };

        inject_monitoring_environment_variables(&mut stack, &monitoring, Platform::Aws).unwrap();

        let func = stack
            .resources
            .get("worker")
            .unwrap()
            .config
            .downcast_ref::<Worker>()
            .unwrap();

        assert_eq!(
            func.environment.get(OTEL_RESOURCE_ATTRIBUTES).unwrap(),
            "alien.deployment_id=dep_test,custom=value"
        );
    }

    fn make_compute_stack() -> Stack {
        let mut stack = make_single_function_stack("worker");

        let container = alien_core::Container::new("web".to_string())
            .code(alien_core::ContainerCode::Image {
                image: "test:latest".to_string(),
            })
            .cpu(alien_core::ResourceSpec {
                min: "0.25".to_string(),
                desired: "0.5".to_string(),
            })
            .memory(alien_core::ResourceSpec {
                min: "256Mi".to_string(),
                desired: "512Mi".to_string(),
            })
            .permissions("default".to_string())
            .build();
        stack.resources.insert(
            "web".to_string(),
            ResourceEntry {
                config: Resource::new(container),
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );

        let daemon = alien_core::Daemon::new("agent".to_string())
            .code(alien_core::DaemonCode::Image {
                image: "test:latest".to_string(),
            })
            .permissions("default".to_string())
            .build();
        stack.resources.insert(
            "agent".to_string(),
            ResourceEntry {
                config: Resource::new(daemon),
                lifecycle: ResourceLifecycle::Live,
                dependencies: Vec::new(),
                display_name: None,
                description: None,
                remote_access: false,
                enabled_when: None,
            },
        );

        stack
    }

    fn make_monitoring_with_metrics() -> OtlpConfig {
        OtlpConfig {
            logs_endpoint: "https://manager.test/v1/logs".to_string(),
            logs_auth_header: "authorization=Bearer logs-token".to_string(),
            metrics_endpoint: Some("https://manager.test/v1/metrics".to_string()),
            metrics_auth_header: None,
            resource_attributes: std::collections::HashMap::new(),
        }
    }

    fn pre_v2_snapshot_only_sync_hash(config: &DeploymentConfig) -> String {
        let mut hasher = Sha256::new();
        hasher.update(config.environment_variables.hash.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    #[tokio::test]
    async fn boundary_freshness_precedes_secret_sync_and_metadata_changes() {
        let management = alien_core::RemoteStackManagement::new("management".to_string()).build();
        let stack = Stack::new("boundary".to_string())
            .add(management.clone(), ResourceLifecycle::Frozen)
            .build();
        let mut saved = StackResourceState::new_pending(
            "remote-stack-management".to_string(),
            Resource::new(management),
            Some(ResourceLifecycle::Frozen),
            vec![],
        );
        saved.status = ResourceStatus::Running;
        saved
            .set_internal_controller(Some(Box::new(
                alien_infra::AwsRemoteStackManagementController::mock_ready("management"),
            )))
            .unwrap();
        saved.internal_state.as_mut().unwrap()["permissionsBoundaryArn"] = serde_json::json!(
            "arn:aws:iam::123456789012:policy/test-deployment-management-boundary"
        );
        let mut state = StackState::new(Platform::Aws);
        state.resources.insert("management".to_string(), saved);
        let client = ClientConfig::Aws(Box::new(alien_core::AwsClientConfig {
            account_id: "123456789012".to_string(),
            region: "us-east-1".to_string(),
            credentials: alien_core::AwsCredentials::AccessKeys {
                access_key_id: "test".to_string(),
                secret_access_key: "test".to_string(),
                session_token: None,
            },
            service_overrides: None,
        }));
        let config = make_config(make_snapshot(&[], &[]));
        let mut metadata = RuntimeMetadata::default();
        metadata.initial_setup_authority = alien_core::InitialSetupAuthority::ImportedHandoff;
        metadata.vault_credentials_revoked = true;
        let before = serde_json::to_value(&metadata).unwrap();
        let error = sync_secrets_to_vault(&stack, &state, &client, &config, &mut metadata)
            .await
            .unwrap_err();
        assert!(alien_infra::requires_setup_rerun(&error.into_generic()));
        assert_eq!(serde_json::to_value(&metadata).unwrap(), before);

        metadata.initial_setup_authority = alien_core::InitialSetupAuthority::DirectSetup;
        assert!(
            !sync_secrets_to_vault(&stack, &state, &client, &config, &mut metadata)
                .await
                .unwrap()
        );
        metadata.initial_setup_authority = alien_core::InitialSetupAuthority::ImportedHandoff;
        state
            .resources
            .get_mut("management")
            .unwrap()
            .internal_state
            .as_mut()
            .unwrap()["permissionsBoundaryArn"] = serde_json::Value::Null;
        assert!(
            !sync_secrets_to_vault(&stack, &state, &client, &config, &mut metadata)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn machines_skips_stack_vault_secret_sync() {
        let mut config = make_config(make_snapshot(&[], &[("API_TOKEN", "secret")]));
        config.monitoring = Some(make_monitoring_with_metrics());
        let stack_state = StackState::new(Platform::Machines);
        let expected_hash =
            secrets_sync_hash(&stack_state.resource_prefix, &BTreeMap::new()).unwrap();
        let mut runtime_metadata = RuntimeMetadata::default();

        let synced = sync_secrets_to_vault(
            &make_single_function_stack("worker"),
            &stack_state,
            &ClientConfig::Machines,
            &config,
            &mut runtime_metadata,
        )
        .await
        .expect("Machines should not require a stack secrets vault");

        assert!(!synced);
        assert_eq!(
            runtime_metadata.last_synced_env_vars_hash.as_deref(),
            Some(expected_hash.as_str())
        );
        assert!(runtime_metadata.last_synced_secret_names.is_empty());
    }

    #[tokio::test]
    async fn deployment_without_secrets_vault_skips_empty_reconcile_and_deletion() {
        let stack_state = StackState::new(Platform::Test);
        let config = make_config(make_snapshot(&[], &[]));
        let expected_hash =
            secrets_sync_hash(&stack_state.resource_prefix, &BTreeMap::new()).unwrap();
        let mut runtime_metadata = RuntimeMetadata::default();

        let synced = sync_secrets_to_vault(
            &Stack::new("empty".to_string()).build(),
            &stack_state,
            &ClientConfig::Test,
            &config,
            &mut runtime_metadata,
        )
        .await
        .expect("an empty deployment should not require a secrets vault");

        assert!(!synced);
        assert_eq!(
            runtime_metadata.last_synced_env_vars_hash.as_deref(),
            Some(expected_hash.as_str())
        );
        assert!(!revoke_deployment_vault_credentials(
            &Stack::new("empty".to_string()).build(),
            &stack_state,
            &ClientConfig::Test,
            &config,
            &mut runtime_metadata,
        )
        .await
        .expect("deleting an empty deployment should not require a secrets vault"));
        assert_eq!(
            runtime_metadata.last_synced_env_vars_hash.as_deref(),
            Some(expected_hash.as_str())
        );
    }

    #[tokio::test]
    async fn deployment_without_secrets_vault_does_not_ignore_desired_secrets() {
        let config = make_config(make_snapshot(&[], &[("API_TOKEN", "secret")]));

        assert!(
            sync_secrets_to_vault(
                &make_single_function_stack("worker"),
                &StackState::new(Platform::Test),
                &ClientConfig::Test,
                &config,
                &mut RuntimeMetadata::default(),
            )
            .await
            .is_err(),
            "a missing vault must remain an error when secrets need persistence"
        );
    }

    #[tokio::test]
    async fn container_only_secret_does_not_require_stack_vault() {
        let mut stack = make_compute_stack();
        stack.resources.shift_remove("worker");
        let config = make_config(make_snapshot(&[], &[("API_TOKEN", "secret")]));
        let mut metadata = RuntimeMetadata::default();

        let synced = sync_secrets_to_vault(
            &stack,
            &StackState::new(Platform::Aws),
            &ClientConfig::Test,
            &config,
            &mut metadata,
        )
        .await
        .expect("Container secrets use native projection without the stack vault");

        assert!(!synced);
        assert!(metadata.last_synced_secret_names.is_empty());
    }

    /// Workers on one vault can't have different secrets under one name. A Container's copy
    /// of the name never enters the vault.
    #[tokio::test]
    async fn one_vault_never_gives_a_worker_another_workers_secret() {
        let mut stack = make_compute_stack();
        let worker = stack.resources["worker"].clone();
        stack.resources.insert("jobs".to_string(), worker);
        let secret = |value: &str, target: &str| EnvironmentVariable {
            name: "API_KEY".to_string(),
            value: value.to_string(),
            var_type: EnvironmentVariableType::Secret,
            target_resources: Some(vec![target.to_string()]),
        };
        let config = |variables| {
            make_config(EnvironmentVariablesSnapshot {
                variables,
                hash: "pair".to_string(),
                created_at: "now".to_string(),
            })
        };
        let separate = config(vec![
            secret("for-web", "web"),
            secret("for-worker", "worker"),
        ]);
        assert!(refuse_shared_vault_conflict(&stack, Platform::Aws, &separate).is_ok());
        assert_eq!(
            desired_vault_secrets(&stack, Platform::Aws, &separate)["API_KEY"],
            "for-worker"
        );

        let shared = config(vec![
            secret("for-worker", "worker"),
            secret("for-jobs", "jobs"),
        ]);
        let error = sync_secrets_to_vault(
            &stack,
            &StackState::new(Platform::Aws),
            &ClientConfig::Test,
            &shared,
            &mut RuntimeMetadata::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "INVALID_ENVIRONMENT_VARIABLES");
        assert!(error.message.contains("API_KEY") && error.message.contains("'jobs'"));
        assert!(!error.message.contains("for-"), "{}", error.message);
        assert!(refuse_shared_vault_conflict(&stack, Platform::Kubernetes, &shared).is_ok());

        // A value for every workload and another one for a single Worker.
        let everywhere = |value: &str| EnvironmentVariable {
            target_resources: None,
            ..secret(value, "")
        };
        let overridden = config(vec![everywhere("for-all"), secret("for-jobs", "jobs")]);
        assert!(refuse_shared_vault_conflict(&stack, Platform::Aws, &overridden).is_err());
        let replaced = config(vec![secret("for-jobs", "jobs"), everywhere("for-all")]);
        assert!(refuse_shared_vault_conflict(&stack, Platform::Aws, &replaced).is_ok());
    }

    #[test]
    fn vault_contains_only_secrets_targeted_to_vault_backed_workers() {
        let mut config = make_config(EnvironmentVariablesSnapshot {
            variables: vec![
                EnvironmentVariable {
                    name: "WORKER_TOKEN".to_string(),
                    value: "worker-secret".to_string(),
                    var_type: EnvironmentVariableType::Secret,
                    target_resources: Some(vec!["worker".to_string()]),
                },
                EnvironmentVariable {
                    name: "CONTAINER_TOKEN".to_string(),
                    value: "container-secret".to_string(),
                    var_type: EnvironmentVariableType::Secret,
                    target_resources: Some(vec!["web".to_string()]),
                },
            ],
            hash: "targeted".to_string(),
            created_at: "now".to_string(),
        });
        config.monitoring = Some(make_monitoring_with_metrics());

        let desired = desired_vault_secrets(&make_compute_stack(), Platform::Aws, &config);

        assert_eq!(
            desired.keys().cloned().collect::<Vec<_>>(),
            vec![
                "WORKER_TOKEN".to_string(),
                RUNTIME_OTLP_LOGS_AUTH_HEADER_SECRET.to_string(),
                RUNTIME_OTLP_METRICS_AUTH_HEADER_SECRET.to_string(),
            ]
        );
    }

    #[test]
    fn kubernetes_worker_keeps_runtime_monitoring_secrets_in_vault() {
        let mut config = make_config(make_snapshot(&[], &[("APP_TOKEN", "app-secret")]));
        config.monitoring = Some(make_monitoring_with_metrics());

        let desired = desired_vault_secrets(
            &make_single_function_stack("worker"),
            Platform::Kubernetes,
            &config,
        );

        assert_eq!(
            desired.keys().cloned().collect::<Vec<_>>(),
            vec![
                RUNTIME_OTLP_LOGS_AUTH_HEADER_SECRET.to_string(),
                RUNTIME_OTLP_METRICS_AUTH_HEADER_SECRET.to_string(),
            ]
        );
    }

    #[test]
    fn vault_reconcile_deletes_owned_names_and_reserved_legacy_command_token() {
        let mut config = make_config(make_snapshot(&[], &[("KEEP", "current")]));
        config.monitoring = Some(OtlpConfig {
            logs_endpoint: "https://manager.test/v1/logs".to_string(),
            logs_auth_header: "authorization=Bearer current".to_string(),
            metrics_endpoint: None,
            metrics_auth_header: None,
            resource_attributes: HashMap::new(),
        });
        let desired = desired_vault_secrets(
            &make_single_function_stack("worker"),
            Platform::Aws,
            &config,
        );
        let previously_owned = vec![
            "KEEP".to_string(),
            "REMOVED".to_string(),
            RUNTIME_OTLP_LOGS_AUTH_HEADER_SECRET.to_string(),
            RUNTIME_OTLP_METRICS_AUTH_HEADER_SECRET.to_string(),
        ];

        let removed = vault_secret_names_to_remove(&previously_owned, &desired);

        assert_eq!(
            removed,
            vec![
                "REMOVED".to_string(),
                RUNTIME_OTLP_METRICS_AUTH_HEADER_SECRET.to_string(),
                ENV_ALIEN_COMMANDS_TOKEN.to_string(),
            ]
        );
        assert!(desired.contains_key("KEEP"));
        assert!(desired.contains_key(RUNTIME_OTLP_LOGS_AUTH_HEADER_SECRET));
        assert!(!removed.contains(&"UNRELATED".to_string()));
    }

    #[test]
    fn token_only_legacy_metadata_cannot_take_the_empty_reconcile_fast_path() {
        let removed = vault_secret_names_to_remove(&[], &BTreeMap::new());
        assert_eq!(removed, vec![ENV_ALIEN_COMMANDS_TOKEN.to_string()]);
    }

    #[test]
    fn desired_vault_secrets_excludes_runtime_command_token() {
        let config = make_config(make_snapshot(
            &[],
            &[
                ("APP_SECRET", "app-value"),
                (ENV_ALIEN_COMMANDS_TOKEN, "runtime-only"),
            ],
        ));

        let desired = desired_vault_secrets(
            &make_single_function_stack("worker"),
            Platform::Aws,
            &config,
        );

        assert_eq!(desired.get("APP_SECRET"), Some(&"app-value".to_string()));
        assert!(!desired.contains_key(ENV_ALIEN_COMMANDS_TOKEN));
    }

    /// The AWS SSM vault reports a denied delete as a cloud-platform error
    /// wrapping the denial. Only that lets a removed secret go; any other
    /// failure still fails the sync.
    #[test]
    fn a_denied_delete_is_recognised_through_the_error_chain() {
        let mut denied = AlienError::new(GenericError {
            message: "Request failed with HTTP 400: Bad Request".to_string(),
        });
        denied.code = "REMOTE_ACCESS_DENIED".to_string();
        let mut wrapped = AlienError::new(GenericError {
            message: "Failed to delete parameter".to_string(),
        });
        wrapped.code = "CLOUD_PLATFORM_ERROR".to_string();
        wrapped.source = Some(Box::new(denied));
        assert!(is_access_denied(&wrapped));

        let mut throttled = AlienError::new(GenericError {
            message: "Rate exceeded".to_string(),
        });
        throttled.code = "CLOUD_PLATFORM_ERROR".to_string();
        throttled.http_status_code = Some(429);
        assert!(!is_access_denied(&throttled));
    }

    #[tokio::test]
    async fn missing_setup_reports_the_cloud_specific_customer_order_without_io() {
        let mut stack = make_single_function_stack("worker");
        stack.inputs = vec![serde_json::from_value(serde_json::json!({
            "id": "apiKey", "kind": "secret", "providedBy": ["deployer"],
            "required": true, "label": "API key", "description": ""
        }))
        .unwrap()];
        let config = make_config(make_snapshot(&[], &[]));
        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            let state = StackState::with_resource_prefix(platform, "acme".into());
            // Test credentials cannot call a cloud API: this path needs none.
            let reports =
                check_deployer_secrets(&stack, &state, &ClientConfig::Test, &config, platform)
                    .await
                    .unwrap();
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].status, DeployerSecretStatus::Missing);
            assert_eq!(
                deployer_secrets_blocking_start(&stack, &config, platform, &reports).len(),
                1
            );
            let message = reports[0].message.as_deref().unwrap();
            let location = &reports[0].location;
            if platform == Platform::Azure {
                assert!(message.contains("rerun setup to create"));
                assert!(location.vault_name.is_none());
                assert!(location.cli_command.is_empty());
                assert!(location.commands.is_none());
            } else {
                assert!(message.contains("then rerun setup"));
                assert_eq!(location.name, "acme-deployer-secrets-api-key");
                assert!(location.cli_command.contains(&location.name));
                assert!(location
                    .commands
                    .as_ref()
                    .unwrap()
                    .windows
                    .prompt
                    .contains(&location.name));
            }
        }
    }

    #[tokio::test]
    async fn native_slot_presence_preserves_stored_input_delivery() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().to_string_lossy().to_string();
        let client = ClientConfig::Local {
            state_directory: directory.clone(),
        };
        let mut state = StackState::new(Platform::Local);
        for name in [alien_core::DEPLOYER_SECRETS_VAULT_ID] {
            let mut vault = StackResourceState::new_pending(
                Vault::RESOURCE_TYPE.to_string(),
                Resource::new(Vault::new(name.to_string()).build()),
                Some(ResourceLifecycle::Frozen),
                Vec::new(),
            );
            vault.remote_binding_params =
                Some(serde_json::to_value(VaultBinding::local(name, &directory)).unwrap());
            vault.status = ResourceStatus::Running;
            state.resources.insert(name.to_string(), vault);
        }
        let provider = BindingsProvider::from_stack_state(&state, client.clone()).unwrap();
        let deployer = provider
            .load_vault(alien_core::DEPLOYER_SECRETS_VAULT_ID)
            .await
            .unwrap();
        let mut stack = make_single_function_stack("worker");
        stack.inputs = vec![serde_json::from_value(serde_json::json!({
            "id": "apiKey", "kind": "secret", "providedBy": ["deployer"],
            "required": true, "label": "API key", "description": "",
            "env": [{"name": "API_KEY"}]
        }))
        .unwrap()];
        stack.inputs.push(
            serde_json::from_value(serde_json::json!({
                "id": "storedKey", "kind": "secret", "providedBy": ["deployer"],
                "required": true, "label": "Stored key", "description": "",
                "env": [{"name": "STORED_KEY"}]
            }))
            .unwrap(),
        );
        let mut config = make_config(make_snapshot(&[], &[("STORED_KEY", "stored-value")]));
        config.stored_secret_input_ids = Some(vec!["storedKey".to_string()]);
        // A customer following setup outputs may write this extra key. It must
        // not switch stored delivery to a vault with no corresponding grant.
        deployer
            .set_secret("stored-key", "extra-customer-value")
            .await
            .unwrap();
        let reports = check_deployer_secrets(&stack, &state, &client, &config, Platform::Local)
            .await
            .unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].status, DeployerSecretStatus::Missing);
        assert_eq!(
            deployer_secrets_blocking_start(&stack, &config, Platform::Local, &reports).len(),
            1
        );
        assert!(reports[0].message.is_none());
        assert!(reports[0]
            .location
            .cli_command
            .contains("set deployer-secrets api-key"));
        deployer
            .set_secret("api-key", "fake-new-value")
            .await
            .unwrap();
        let reports = check_deployer_secrets(&stack, &state, &client, &config, Platform::Local)
            .await
            .unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].input_id, "apiKey");
        assert_eq!(reports[0].status, DeployerSecretStatus::Present);
        assert!(
            deployer_secrets_blocking_start(&stack, &config, Platform::Local, &reports).is_empty()
        );
        inject_environment_variables(&mut stack, &config, Platform::Aws, &reports).unwrap();
        let worker = stack.resources["worker"]
            .config
            .downcast_ref::<Worker>()
            .unwrap();
        let delivery: AlienSecretsConfig =
            serde_json::from_str(&worker.environment[ENV_ALIEN_SECRETS]).unwrap();
        assert_eq!(delivery.keys, vec!["STORED_KEY"]);
        assert_eq!(delivery.deployer_secrets.len(), 1);
        assert_eq!(delivery.deployer_secrets[0].vault_key, "api-key");
    }

    /// The digest an attacker holding runtime metadata could compute for a guess,
    /// as the unkeyed v3 scheme recorded it.
    fn unkeyed_v3_digest(secrets: &BTreeMap<String, String>) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"\0vault-sync:vault-backed-consumers:v3\0");
        for (name, value) in secrets {
            hasher.update(name.as_bytes());
            hasher.update(b"\0");
            hasher.update(value.as_bytes());
            hasher.update(b"\0");
        }
        format!("{:x}", hasher.finalize())
    }

    /// A local secrets vault for sync tests.
    fn local_secrets_vault() -> (tempfile::TempDir, ClientConfig, StackState) {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let state_dir = temp.path().to_string_lossy().to_string();
        let client_config = ClientConfig::Local {
            state_directory: state_dir.clone(),
        };
        let mut vault_state = StackResourceState::new_pending(
            Vault::RESOURCE_TYPE.to_string(),
            Resource::new(Vault::new("secrets".to_string()).build()),
            Some(ResourceLifecycle::Frozen),
            Vec::new(),
        );
        vault_state.status = ResourceStatus::Running;
        vault_state.remote_binding_params = Some(
            serde_json::to_value(VaultBinding::local("secrets", &state_dir))
                .expect("local vault binding"),
        );
        let mut stack_state = StackState::new(Platform::Local);
        stack_state
            .resources
            .insert("secrets".to_string(), vault_state);
        (temp, client_config, stack_state)
    }

    /// Runtime metadata reaches the control plane. Its sync digest must not
    /// confirm a guessed secret value.
    #[tokio::test]
    async fn the_recorded_sync_digest_does_not_confirm_a_guessed_secret() {
        let (_temp, client_config, stack_state) = local_secrets_vault();
        let stack = with_secrets_vault(make_single_function_stack("worker"));
        let config = make_config(make_snapshot(&[], &[("DB_PASSWORD", "hunter2")]));
        let mut metadata = RuntimeMetadata::default();
        assert!(sync_secrets_to_vault(
            &stack,
            &stack_state,
            &client_config,
            &config,
            &mut metadata
        )
        .await
        .expect("sync"));
        let recorded = metadata.last_synced_env_vars_hash.expect("recorded digest");

        // Whoever stores the metadata knows the names and can guess the value.
        let guess = desired_vault_secrets(&stack, Platform::Local, &config);
        assert_eq!(
            guess.get("DB_PASSWORD").map(String::as_str),
            Some("hunter2")
        );
        assert_ne!(
            recorded,
            unkeyed_v3_digest(&guess),
            "the right guess must not match"
        );
        let mut unkeyed_v4 = Sha256::new();
        unkeyed_v4.update(SECRETS_SYNC_SCHEMA_VERSION);
        for (name, value) in &guess {
            unkeyed_v4.update(name.as_bytes());
            unkeyed_v4.update(b"\0");
            unkeyed_v4.update(value.as_bytes());
            unkeyed_v4.update(b"\0");
        }
        assert_ne!(recorded, format!("{:x}", unkeyed_v4.finalize()));
    }

    #[test]
    fn a_missing_key_is_an_error_not_a_random_key() {
        let secrets = BTreeMap::from([("API_TOKEN".to_string(), "value".to_string())]);
        let error = configured_secrets_sync_hash(None, "deployment-a", &secrets).unwrap_err();
        assert!(error.to_string().contains("secrets digest key"), "{error}");
        assert!(configured_secrets_sync_hash(Some(&[1; 32]), "deployment-a", &secrets).is_ok());
    }

    #[test]
    fn a_second_key_is_refused_but_the_same_key_is_not() {
        set_secrets_digest_key([7; 32]).unwrap();
        set_secrets_digest_key([7; 32]).unwrap();
        assert!(set_secrets_digest_key([8; 32]).is_err());
        set_ephemeral_secrets_digest_key();
        assert!(secrets_digest_key_is_set());
    }

    #[test]
    fn sync_digests_depend_on_the_key_and_the_deployment() {
        let secrets = BTreeMap::from([("API_TOKEN".to_string(), "value".to_string())]);
        let digest = keyed_secrets_sync_hash(&[1; 32], "deployment-a", &secrets);
        assert_eq!(
            digest,
            keyed_secrets_sync_hash(&[1; 32], "deployment-a", &secrets)
        );
        assert_ne!(
            digest,
            keyed_secrets_sync_hash(&[2; 32], "deployment-a", &secrets)
        );
        assert_ne!(
            digest,
            keyed_secrets_sync_hash(&[1; 32], "deployment-b", &secrets)
        );
    }

    #[test]
    fn value_digests_depend_on_the_key_the_scope_the_slot_and_the_value() {
        let d = |key: u8, scope: &str, slot: &str, value: &str| {
            keyed_value_digest(&[key; 32], scope, slot, value)
        };
        let digest = d(1, "dep:a", "env:API_TOKEN", "value");
        assert_eq!(digest.len(), 64);
        assert_eq!(digest, d(1, "dep:a", "env:API_TOKEN", "value"));
        assert_ne!(digest, d(2, "dep:a", "env:API_TOKEN", "value"));
        assert_ne!(digest, d(1, "dep:b", "env:API_TOKEN", "value"));
        assert_ne!(digest, d(1, "dep:a", "env:OTHER", "value"));
        assert_ne!(digest, d(1, "dep:a", "env:API_TOKEN", "other"));
        // Scope, slot and value are separated, so moving a byte between them changes the digest.
        assert_ne!(d(1, "dep:a", "env:AB", "C"), d(1, "dep:a", "env:A", "BC"));
        assert_ne!(d(1, "dep:ab", "env:C", "v"), d(1, "dep:a", "env:bC", "v"));
    }

    /// A deployment upgraded from the unkeyed digest writes its secrets once,
    /// then skips unchanged syncs again.
    #[tokio::test]
    async fn a_digest_from_before_the_key_resyncs_once() {
        let (_temp, client_config, stack_state) = local_secrets_vault();
        let stack = with_secrets_vault(make_single_function_stack("worker"));
        let config = make_config(make_snapshot(&[], &[("API_TOKEN", "v1")]));

        let mut metadata = RuntimeMetadata::default();
        metadata.last_synced_env_vars_hash = Some(unkeyed_v3_digest(&desired_vault_secrets(
            &stack,
            Platform::Local,
            &config,
        )));
        metadata.last_synced_secret_names = vec!["API_TOKEN".to_string()];

        assert!(
            sync_secrets_to_vault(&stack, &stack_state, &client_config, &config, &mut metadata)
                .await
                .expect("first sync after the upgrade"),
            "an unkeyed digest reads as changed, not as an error"
        );
        let vault = BindingsProvider::from_stack_state(&stack_state, client_config.clone())
            .expect("bindings provider")
            .load_vault("secrets")
            .await
            .expect("local vault");
        assert_eq!(vault.get_secret("API_TOKEN").await.expect("synced"), "v1");
        assert!(
            !sync_secrets_to_vault(&stack, &stack_state, &client_config, &config, &mut metadata)
                .await
                .expect("second sync"),
            "the keyed digest now matches"
        );
    }

    #[tokio::test]
    async fn vault_sync_removes_stale_owned_values_and_preserves_unrelated_values() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let state_dir = temp.path().to_string_lossy().to_string();
        let client_config = ClientConfig::Local {
            state_directory: state_dir.clone(),
        };

        let mut vault_state = StackResourceState::new_pending(
            Vault::RESOURCE_TYPE.to_string(),
            Resource::new(Vault::new("secrets".to_string()).build()),
            Some(ResourceLifecycle::Frozen),
            Vec::new(),
        );
        vault_state.status = ResourceStatus::Running;
        vault_state.remote_binding_params = Some(
            serde_json::to_value(VaultBinding::local("secrets", &state_dir))
                .expect("local vault binding"),
        );
        let mut stack_state = StackState::new(Platform::Local);
        stack_state
            .resources
            .insert("secrets".to_string(), vault_state);

        let provider = BindingsProvider::from_stack_state(&stack_state, client_config.clone())
            .expect("bindings provider");
        let vault = provider.load_vault("secrets").await.expect("local vault");
        vault
            .set_secret("UNRELATED", "keep-me")
            .await
            .expect("seed unrelated value");
        vault
            .set_secret(ENV_ALIEN_COMMANDS_TOKEN, "legacy-runtime-token")
            .await
            .expect("seed previously synced runtime token");

        let mut first = make_config(make_snapshot(
            &[],
            &[
                ("KEEP", "v1"),
                ("REMOVE", "old"),
                (ENV_ALIEN_COMMANDS_TOKEN, "current-runtime-token"),
            ],
        ));
        first.environment_variables.hash = "first".to_string();
        first.monitoring = Some(make_monitoring_with_metrics());
        let mut metadata = RuntimeMetadata::default();
        let stack = with_secrets_vault(make_single_function_stack("worker"));
        // This is the real pre-inventory upgrade case: the old hash exists, but there is no list
        // of owned names. The reserved token still has to be deleted from the shared vault.
        metadata.last_synced_env_vars_hash = Some("legacy".to_string());
        metadata.vault_credentials_revoked = true;
        metadata.last_synced_secret_names.clear();
        assert!(
            sync_secrets_to_vault(&stack, &stack_state, &client_config, &first, &mut metadata)
                .await
                .expect("first sync")
        );
        assert!(!metadata.vault_credentials_revoked);
        assert!(vault.get_secret(ENV_ALIEN_COMMANDS_TOKEN).await.is_err());
        assert_eq!(
            vault
                .get_secret("KEEP")
                .await
                .expect("ordinary app secret remains available"),
            "v1"
        );
        assert!(!metadata
            .last_synced_secret_names
            .contains(&ENV_ALIEN_COMMANDS_TOKEN.to_string()));

        let mut second = make_config(make_snapshot(&[], &[("KEEP", "v2")]));
        second.environment_variables.hash = "second".to_string();
        second.monitoring = Some(OtlpConfig {
            logs_endpoint: "https://manager.test/v1/logs".to_string(),
            logs_auth_header: "authorization=Bearer next".to_string(),
            metrics_endpoint: None,
            metrics_auth_header: None,
            resource_attributes: HashMap::new(),
        });
        assert!(sync_secrets_to_vault(
            &stack,
            &stack_state,
            &client_config,
            &second,
            &mut metadata
        )
        .await
        .expect("second sync"));

        assert_eq!(vault.get_secret("KEEP").await.expect("kept value"), "v2");
        assert_eq!(
            vault
                .get_secret("UNRELATED")
                .await
                .expect("unrelated value"),
            "keep-me"
        );
        assert!(vault.get_secret("REMOVE").await.is_err());
        assert!(vault
            .get_secret(RUNTIME_OTLP_METRICS_AUTH_HEADER_SECRET)
            .await
            .is_err());
        assert_eq!(
            metadata.last_synced_secret_names,
            vec![
                "KEEP".to_string(),
                RUNTIME_OTLP_LOGS_AUTH_HEADER_SECRET.to_string(),
            ]
        );

        let mut third = make_config(make_snapshot(&[], &[]));
        third.environment_variables.hash = "third".to_string();
        assert!(
            sync_secrets_to_vault(&stack, &stack_state, &client_config, &third, &mut metadata)
                .await
                .expect("delete-only sync")
        );
        assert!(vault.get_secret("KEEP").await.is_err());
        assert!(vault
            .get_secret(RUNTIME_OTLP_LOGS_AUTH_HEADER_SECRET)
            .await
            .is_err());
        assert_eq!(
            vault
                .get_secret("UNRELATED")
                .await
                .expect("unrelated survives delete-only sync"),
            "keep-me"
        );
        assert!(metadata.last_synced_secret_names.is_empty());

        // A deployment upgraded from the pre-v2 sync can have only a stored hash: there was no
        // owned-name inventory, and the token may be its only secret. The schema hash must force
        // this reconcile past the empty-desired fast path and delete the reserved legacy value.
        vault
            .set_secret(ENV_ALIEN_COMMANDS_TOKEN, "legacy-token-only")
            .await
            .expect("reseed legacy token-only value");
        let mut token_only = make_config(make_snapshot(
            &[],
            &[(ENV_ALIEN_COMMANDS_TOKEN, "current-runtime-token")],
        ));
        token_only.environment_variables.hash = "token-only".to_string();
        let old_hash = pre_v2_snapshot_only_sync_hash(&token_only);
        let policy_hash =
            secrets_sync_hash(&stack_state.resource_prefix, &BTreeMap::new()).unwrap();
        assert_ne!(old_hash, policy_hash);
        let mut legacy_metadata = RuntimeMetadata::default();
        legacy_metadata.last_synced_env_vars_hash = Some(old_hash);

        assert!(sync_secrets_to_vault(
            &stack,
            &stack_state,
            &client_config,
            &token_only,
            &mut legacy_metadata,
        )
        .await
        .expect("legacy token-only cleanup"));
        assert!(vault.get_secret(ENV_ALIEN_COMMANDS_TOKEN).await.is_err());
        assert!(legacy_metadata.last_synced_secret_names.is_empty());
        assert_eq!(
            legacy_metadata.last_synced_env_vars_hash.as_deref(),
            Some(policy_hash.as_str())
        );
        assert!(!sync_secrets_to_vault(
            &stack,
            &stack_state,
            &client_config,
            &token_only,
            &mut legacy_metadata,
        )
        .await
        .expect("already-clean token-only sync is idempotent"));
        assert!(vault.get_secret(ENV_ALIEN_COMMANDS_TOKEN).await.is_err());
    }

    /// A deployment whose setup failed before the vault was created still has to delete: its
    /// `secrets` vault is queued with no binding, so nothing was ever written to it.
    #[tokio::test]
    async fn deployment_deletion_skips_a_secrets_vault_that_was_never_provisioned() {
        let mut stack_state = StackState::new(Platform::Test);
        stack_state.resources.insert(
            "secrets".to_string(),
            StackResourceState::new_pending(
                Vault::RESOURCE_TYPE.to_string(),
                Resource::new(Vault::new("secrets".to_string()).build()),
                Some(ResourceLifecycle::Frozen),
                Vec::new(),
            ),
        );
        assert_eq!(
            stack_state.resources["secrets"].status,
            ResourceStatus::Pending
        );
        assert!(stack_state.resources["secrets"].outputs.is_none());

        let config = make_config(make_snapshot(&[], &[("API_TOKEN", "secret")]));
        let mut metadata = RuntimeMetadata {
            last_synced_env_vars_hash: Some("previous-sync".to_string()),
            last_synced_secret_names: vec!["API_TOKEN".to_string()],
            ..RuntimeMetadata::default()
        };

        let deleted = revoke_deployment_vault_credentials(
            &make_single_function_stack("worker"),
            &stack_state,
            &ClientConfig::Test,
            &config,
            &mut metadata,
        )
        .await
        .expect("a never-provisioned vault must not block deployment deletion");

        assert!(
            !deleted,
            "nothing was deleted from a vault that never existed"
        );
        assert_eq!(
            metadata.last_synced_env_vars_hash.as_deref(),
            Some("previous-sync")
        );
        assert_eq!(metadata.last_synced_secret_names, vec!["API_TOKEN"]);
    }

    #[tokio::test]
    async fn deployment_deletion_refuses_missing_binding_without_losing_secret_inventory() {
        let mut state = StackState::new(Platform::Test);
        let mut vault = StackResourceState::new_pending(
            Vault::RESOURCE_TYPE.to_string(),
            Resource::new(Vault::new(SECRETS_VAULT_ID.to_string()).build()),
            Some(ResourceLifecycle::Frozen),
            Vec::new(),
        );
        vault.status = ResourceStatus::Running;
        state.resources.insert(SECRETS_VAULT_ID.to_string(), vault);
        let mut metadata = RuntimeMetadata {
            last_synced_env_vars_hash: Some("installed".to_string()),
            last_synced_secret_names: vec![
                "DATA_KEY".to_string(),
                ENV_ALIEN_COMMANDS_TOKEN.to_string(),
            ],
            ..RuntimeMetadata::default()
        };
        let before = serde_json::to_value(&metadata).unwrap();
        let state: StackState =
            serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
        let error = revoke_deployment_vault_credentials(
            &make_single_function_stack("worker"),
            &state,
            &ClientConfig::Test,
            &make_config(make_snapshot(&[], &[])),
            &mut metadata,
        )
        .await
        .expect_err("an imported vault without a binding cannot claim revocation");
        assert!(error.to_string().contains("restore its binding"));
        assert_eq!(serde_json::to_value(metadata).unwrap(), before);
    }

    #[tokio::test]
    async fn deployment_deletion_revokes_runtime_credentials_and_retains_user_secrets() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let state_dir = temp.path().to_string_lossy().to_string();
        let client_config = ClientConfig::Local {
            state_directory: state_dir.clone(),
        };
        let mut vault_state = StackResourceState::new_pending(
            Vault::RESOURCE_TYPE.to_string(),
            Resource::new(Vault::new("secrets".to_string()).build()),
            Some(ResourceLifecycle::Frozen),
            Vec::new(),
        );
        vault_state.status = ResourceStatus::Running;
        vault_state.remote_binding_params = Some(
            serde_json::to_value(VaultBinding::local("secrets", &state_dir))
                .expect("local vault binding"),
        );
        let mut stack_state = StackState::new(Platform::Local);
        stack_state
            .resources
            .insert("secrets".to_string(), vault_state);

        let provider = BindingsProvider::from_stack_state(&stack_state, client_config.clone())
            .expect("bindings provider");
        let vault = provider.load_vault("secrets").await.expect("local vault");
        for (name, value) in [
            ("CURRENT", "current-value"),
            ("REMOVED", "removed-value"),
            (RUNTIME_OTLP_LOGS_AUTH_HEADER_SECRET, "monitoring-value"),
            (RUNTIME_OTLP_METRICS_AUTH_HEADER_SECRET, "old-metrics-value"),
            (ENV_ALIEN_COMMANDS_TOKEN, "old-runtime-token"),
            ("UNRELATED", "keep-me"),
        ] {
            vault
                .set_secret(name, value)
                .await
                .expect("seed vault value");
        }

        let mut config = make_config(make_snapshot(&[], &[("CURRENT", "current-value")]));
        config.monitoring = Some(OtlpConfig {
            logs_endpoint: "https://manager.test/v1/logs".to_string(),
            logs_auth_header: "monitoring-value".to_string(),
            metrics_endpoint: None,
            metrics_auth_header: None,
            resource_attributes: HashMap::new(),
        });
        let mut metadata = RuntimeMetadata {
            last_synced_env_vars_hash: Some("previous-sync".to_string()),
            last_synced_secret_names: vec!["CURRENT".to_string(), "REMOVED".to_string()],
            ..RuntimeMetadata::default()
        };

        // Simulate a checkpoint retry after the first credential was removed but its
        // response was lost. A later provider read fails: inventory must remain intact.
        vault
            .delete_secret(ENV_ALIEN_COMMANDS_TOKEN)
            .await
            .expect("first revocation applied");
        let file = temp.path().join("secrets.json");
        let saved = std::fs::read(&file).expect("saved vault contents");
        std::fs::write(&file, b"invalid json").expect("simulate unreadable provider state");
        let before = serde_json::to_value(&metadata).unwrap();
        assert!(revoke_deployment_vault_credentials(
            &make_single_function_stack("worker"),
            &stack_state,
            &client_config,
            &config,
            &mut metadata,
        )
        .await
        .is_err());
        assert_eq!(serde_json::to_value(&metadata).unwrap(), before);
        std::fs::write(&file, saved).expect("provider recovered");
        metadata = serde_json::from_value(before).expect("reload failed checkpoint");

        assert!(revoke_deployment_vault_credentials(
            &make_single_function_stack("worker"),
            &stack_state,
            &client_config,
            &config,
            &mut metadata,
        )
        .await
        .expect("revoke deployment credentials"));

        for name in runtime_credential_names() {
            assert!(
                vault.get_secret(name).await.is_err(),
                "{name} should be deleted"
            );
        }
        assert_eq!(
            vault
                .get_secret("UNRELATED")
                .await
                .expect("unrelated value"),
            "keep-me"
        );
        assert!(metadata.last_synced_env_vars_hash.is_none());
        assert_eq!(
            metadata.last_synced_secret_names,
            vec!["CURRENT", "REMOVED"]
        );
        // Retry from serialized metadata after credentials are already absent. Even if
        // current config no longer declares the values, keep their recovery inventory.
        let mut metadata: RuntimeMetadata =
            serde_json::from_value(serde_json::to_value(&metadata).unwrap()).unwrap();
        revoke_deployment_vault_credentials(
            &make_single_function_stack("worker"),
            &stack_state,
            &client_config,
            &make_config(make_snapshot(&[], &[])),
            &mut metadata,
        )
        .await
        .expect("idempotent credential revocation after reload");
        assert_eq!(
            metadata.last_synced_secret_names,
            vec!["CURRENT", "REMOVED"]
        );
        for (name, expected) in [("CURRENT", "current-value"), ("REMOVED", "removed-value")] {
            assert_eq!(
                vault.get_secret(name).await.expect("retained user secret"),
                expected
            );
        }
        for name in runtime_credential_names() {
            assert!(
                vault.get_secret(name).await.is_err(),
                "{name} stays revoked"
            );
        }
    }

    fn resource_env<'a>(stack: &'a Stack, id: &str) -> &'a HashMap<String, String> {
        let entry = &stack.resources.get(id).expect("resource exists").config;
        if let Some(worker) = entry.downcast_ref::<Worker>() {
            &worker.environment
        } else if let Some(container) = entry.downcast_ref::<alien_core::Container>() {
            &container.environment
        } else if let Some(daemon) = entry.downcast_ref::<alien_core::Daemon>() {
            &daemon.environment
        } else {
            panic!("resource '{id}' is not a compute resource");
        }
    }

    #[test]
    fn monitoring_cloud_platforms_inject_worker_only() {
        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            let mut stack = make_compute_stack();
            let monitoring = make_monitoring_with_metrics();

            inject_monitoring_environment_variables(&mut stack, &monitoring, platform).unwrap();

            let worker_env = resource_env(&stack, "worker");
            assert_eq!(
                worker_env.get(OTEL_EXPORTER_OTLP_LOGS_ENDPOINT).unwrap(),
                "https://manager.test/v1/logs",
                "{platform:?}: worker gets the logs endpoint"
            );
            assert!(
                worker_env.contains_key(ENV_ALIEN_RUNTIME_SECRETS),
                "{platform:?}: worker gets the runtime-secrets pointer"
            );

            for id in ["web", "agent"] {
                let env = resource_env(&stack, id);
                assert!(
                    env.is_empty(),
                    "{platform:?}: '{id}' must get no OTLP vars (got {:?})",
                    env.keys().collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn monitoring_self_hosted_platforms_inject_all_compute() {
        for platform in [Platform::Kubernetes, Platform::Local, Platform::Test] {
            let mut stack = make_compute_stack();
            let monitoring = make_monitoring_with_metrics();

            inject_monitoring_environment_variables(&mut stack, &monitoring, platform).unwrap();

            for id in ["worker", "web", "agent"] {
                let env = resource_env(&stack, id);
                assert_eq!(
                    env.get(OTEL_EXPORTER_OTLP_LOGS_ENDPOINT).unwrap(),
                    "https://manager.test/v1/logs",
                    "{platform:?}: '{id}' gets the logs endpoint"
                );
                assert_eq!(
                    env.get(OTEL_EXPORTER_OTLP_METRICS_ENDPOINT).unwrap(),
                    "https://manager.test/v1/metrics",
                    "{platform:?}: '{id}' gets the metrics endpoint"
                );
                assert_eq!(
                    env.get(OTEL_SERVICE_NAME).unwrap(),
                    id,
                    "{platform:?}: '{id}' gets its name as service name"
                );
            }

            let worker_env = resource_env(&stack, "worker");
            assert!(
                worker_env.contains_key(ENV_ALIEN_RUNTIME_SECRETS),
                "{platform:?}: Worker gets the runtime-secrets pointer"
            );

            for id in ["web", "agent"] {
                let env = resource_env(&stack, id);
                assert!(
                    !env.contains_key(ENV_ALIEN_RUNTIME_SECRETS),
                    "{platform:?}: runtime-less '{id}' must not get a runtime-secrets pointer"
                );
                for header in [
                    OTEL_EXPORTER_OTLP_HEADERS,
                    OTEL_EXPORTER_OTLP_METRICS_HEADERS,
                ] {
                    assert!(
                        !env.contains_key(header),
                        "{platform:?}: runtime-less '{id}' must not store raw monitoring header '{header}' in resource config"
                    );
                }
            }
        }
    }

    fn worker_state_with_environment(id: &str, environment: &[(&str, &str)]) -> StackResourceState {
        let mut state = make_worker_resource_state(id, None);
        let worker = state.config.downcast_mut::<Worker>().unwrap();
        worker.environment = environment
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        state
    }

    fn environment_of(state: &StackState, id: &str) -> HashMap<String, String> {
        state.resources[id]
            .config
            .downcast_ref::<Worker>()
            .unwrap()
            .environment
            .clone()
    }

    #[test]
    fn redacted_state_carries_no_held_value_and_restores_to_the_original() {
        set_secrets_digest_key([7; 32]).unwrap();
        let canary = "canary-value-7f3a".to_string();
        let held = vec![("API_URL".to_string(), canary.clone())];
        let mut state = StackState::new(Platform::Aws);
        let mut worker = worker_state_with_environment(
            "api",
            &[("API_URL", &canary), ("OTHER", "plain"), ("SAME_NAME", "x")],
        );
        worker.previous_config = Some(worker.config.clone());
        state.resources.insert("api".to_string(), worker);
        // A resource whose variable has the held name but another value is not held.
        state.resources.insert(
            "other".to_string(),
            worker_state_with_environment("other", &[("API_URL", "someone-else")]),
        );
        let original = serde_json::to_value(&state).unwrap();

        redact_held_values(&mut state, "dep:dep_1", &held).unwrap();

        let json = serde_json::to_string(&state).unwrap();
        assert!(!json.contains(&canary), "{json}");
        let env = environment_of(&state, "api");
        assert!(env["API_URL"].starts_with("alien-held:"), "{env:?}");
        assert_eq!(env["OTHER"], "plain");
        assert_eq!(environment_of(&state, "other")["API_URL"], "someone-else");
        assert_ne!(serde_json::to_value(&state).unwrap(), original);

        restore_held_values(&mut state, "dep:dep_1", &held).unwrap();
        assert_eq!(serde_json::to_value(&state).unwrap(), original);
    }

    #[test]
    fn a_value_known_by_its_planned_digest_is_redacted_to_the_same_marker() {
        set_secrets_digest_key([7; 32]).unwrap();
        let scope = "dep:dep_1";
        let planned_digest = value_digest(scope, "env:TOKEN", "planned").unwrap();
        let mut state = StackState::new(Platform::Aws);
        state.resources.insert(
            "api".to_string(),
            worker_state_with_environment("api", &[("TOKEN", "planned"), ("OTHER", "planned")]),
        );
        let mut by_value = state.clone();

        redact_planned_values(
            &mut state,
            scope,
            &[("TOKEN".to_string(), planned_digest.clone())],
        )
        .unwrap();

        let env = environment_of(&state, "api");
        assert_eq!(env["TOKEN"], format!("alien-held:{planned_digest}"));
        assert_eq!(env["OTHER"], "planned", "only the planned name is touched");
        redact_held_values(
            &mut by_value,
            scope,
            &[("TOKEN".to_string(), "planned".to_string())],
        )
        .unwrap();
        assert_eq!(
            environment_of(&by_value, "api")["TOKEN"],
            env["TOKEN"],
            "the marker is the one redacting by value gives"
        );

        let mut changed = StackState::new(Platform::Aws);
        changed.resources.insert(
            "api".to_string(),
            worker_state_with_environment("api", &[("TOKEN", "someone-elses")]),
        );
        redact_planned_values(
            &mut changed,
            scope,
            &[("TOKEN".to_string(), planned_digest)],
        )
        .unwrap();
        assert_eq!(environment_of(&changed, "api")["TOKEN"], "someone-elses");
    }

    #[test]
    fn a_marker_for_a_value_that_changed_is_not_restored() {
        set_secrets_digest_key([7; 32]).unwrap();
        let mut state = StackState::new(Platform::Aws);
        state.resources.insert(
            "api".to_string(),
            worker_state_with_environment("api", &[("TOKEN", "first")]),
        );
        redact_held_values(
            &mut state,
            "dep:dep_1",
            &[("TOKEN".to_string(), "first".to_string())],
        )
        .unwrap();
        let marker = environment_of(&state, "api")["TOKEN"].clone();

        restore_held_values(
            &mut state,
            "dep:dep_1",
            &[("TOKEN".to_string(), "second".to_string())],
        )
        .unwrap();

        // The desired environment has "second"; the stale marker differs from it.
        assert_eq!(environment_of(&state, "api")["TOKEN"], marker);
    }

    #[test]
    fn a_marker_from_another_deployment_is_not_restored() {
        set_secrets_digest_key([7; 32]).unwrap();
        let held = vec![("TOKEN".to_string(), "value".to_string())];
        let mut state = StackState::new(Platform::Aws);
        state.resources.insert(
            "api".to_string(),
            worker_state_with_environment("api", &[("TOKEN", "value")]),
        );
        redact_held_values(&mut state, "dep:dep_1", &held).unwrap();
        let marker = environment_of(&state, "api")["TOKEN"].clone();

        restore_held_values(&mut state, "dep:dep_2", &held).unwrap();

        assert_eq!(environment_of(&state, "api")["TOKEN"], marker);
    }

    #[test]
    fn the_environment_snapshot_hash_is_keyed_and_follows_the_values() {
        set_secrets_digest_key([7; 32]).unwrap();
        let variable = |name: &str, value: &str| EnvironmentVariable {
            name: name.to_string(),
            value: value.to_string(),
            var_type: EnvironmentVariableType::Secret,
            target_resources: None,
        };
        let one = environment_snapshot_hash(&[variable("A", "1")]).unwrap();
        assert_eq!(
            one,
            environment_snapshot_hash(&[variable("A", "1")]).unwrap()
        );
        assert_ne!(
            one,
            environment_snapshot_hash(&[variable("A", "2")]).unwrap()
        );
        assert_ne!(
            one,
            environment_snapshot_hash(&[variable("B", "1")]).unwrap()
        );

        let mut unkeyed = Sha256::new();
        unkeyed.update(b"A=1\n");
        assert_ne!(one, format!("env-{:x}", unkeyed.finalize()));
        assert!(one.starts_with("env-") && one.len() == 4 + 64);
    }
}

/// The provider a step of `state` runs with: `provider`, or real clients when the caller passes
/// none. A deployment whose release lists extensions needs a provider that loaded each of them,
/// or its controllers would run without their interceptors. During an update, the current
/// release's extensions are checked against the provider chosen for it.
pub(crate) fn service_provider_for(
    state: &DeploymentState,
    provider: Option<std::sync::Arc<dyn alien_infra::PlatformServiceProvider>>,
) -> Result<std::sync::Arc<dyn alien_infra::PlatformServiceProvider>> {
    let releases = [
        ("current", state.current_release.as_ref()),
        ("target", state.target_release.as_ref()),
    ];
    let Some(provider) = provider else {
        if let Some((which, release)) = releases
            .into_iter()
            .filter_map(|(which, release)| release.map(|release| (which, release)))
            .find(|(_, release)| !release.stack.extensions.is_empty())
        {
            return Err(AlienError::new(ErrorData::MissingConfiguration {
                message: format!(
                    "The {which} release {} uses extensions {:?}; pass the service provider that loaded them",
                    release_name(release),
                    extension_names(&release.stack)
                ),
            }));
        }
        if let Some((release_id, stack)) = state
            .unfinished_update()
            .filter(|(_, stack)| !stack.extensions.is_empty())
        {
            return Err(AlienError::new(ErrorData::MissingConfiguration {
                message: format!(
                    "The unfinished release {release_id} uses extensions {:?}; pass the service provider that loaded them",
                    extension_names(stack)
                ),
            }));
        }
        return Ok(std::sync::Arc::new(
            alien_infra::DefaultPlatformServiceProvider::default(),
        ));
    };
    let [(_, current), (_, target)] = releases;
    match (state.unfinished_update(), target) {
        (Some((release_id, stack)), _) => {
            check_loaded("unfinished", release_id, stack, provider.as_ref())?
        }
        (None, Some(target)) => check_loaded(
            "target",
            release_name(target),
            &target.stack,
            provider.as_ref(),
        )?,
        (None, None) => {}
    }
    if let Some(current) = current {
        check_loaded(
            "current",
            release_name(current),
            &current.stack,
            current_release_provider(state, &provider)?.as_ref(),
        )?;
    }
    Ok(provider)
}

/// The provider that carries the current release's extensions. While the deployment moves to
/// the target release, it deletes the resources the target release removes, and the whole
/// deployment's resources if the deployment is deleted, with their data protection.
///
/// It is `provider` when there is no target release or both list the same extensions, the
/// provider without interceptors when the current release lists none, and otherwise the
/// provider the caller loaded for the current release.
pub(crate) fn current_release_provider(
    state: &DeploymentState,
    provider: &std::sync::Arc<dyn alien_infra::PlatformServiceProvider>,
) -> Result<std::sync::Arc<dyn alien_infra::PlatformServiceProvider>> {
    let (Some(current), Some(target), Some(applied)) = (
        &state.current_release,
        &state.target_release,
        state.applied_stack(),
    ) else {
        return Ok(provider.clone());
    };
    if current.stack.extensions == applied.extensions {
        return Ok(provider.clone());
    }
    if current.stack.extensions.is_empty() {
        return Ok(provider
            .without_interceptors()
            .unwrap_or_else(|| provider.clone()));
    }
    provider.for_current_release().ok_or_else(|| {
        AlienError::new(ErrorData::MissingConfiguration {
            message: format!(
                "The current release {} uses extensions {:?} and the release it moves to, {}, {:?}; the service provider for the current release is not loaded",
                release_name(current),
                extension_names(&current.stack),
                state
                    .unfinished_update()
                    .map_or(release_name(target), |(release_id, _)| release_id),
                extension_names(applied)
            ),
        })
    })
}

/// What a deployment's service provider was loaded for: the extensions of the stack it applies
/// and those of its current release. A step can change them (an unfinished update finishes, a
/// newer target is prepared), and the provider loaded before it then lacks a release's
/// extensions, so the runner stops for its caller to load the provider again.
pub(crate) fn extensions_loaded_for(
    state: &DeploymentState,
) -> (
    Vec<alien_core::ExtensionManifest>,
    Vec<alien_core::ExtensionManifest>,
) {
    (
        state
            .applied_stack()
            .map(|stack| stack.extensions.clone())
            .unwrap_or_default(),
        state
            .current_release
            .as_ref()
            .map(|release| release.stack.extensions.clone())
            .unwrap_or_default(),
    )
}

/// Fails unless `provider` loaded each extension the `which` release lists.
fn check_loaded(
    which: &str,
    release_id: &str,
    stack: &Stack,
    provider: &dyn alien_infra::PlatformServiceProvider,
) -> Result<()> {
    alien_infra::LoadedExtensions::from_provider(stack, provider)
        .context(ErrorData::MissingConfiguration {
            message: format!(
                "The {which} release {release_id} uses extensions {:?}; the service provider for it has not loaded them",
                extension_names(stack)
            ),
        })?;
    Ok(())
}

fn release_name(release: &alien_core::ReleaseInfo) -> &str {
    release.release_id.as_deref().unwrap_or("(unnamed)")
}

/// Each extension `stack` lists, with its version and bundle digest, so two releases of one
/// extension read apart.
fn extension_names(stack: &Stack) -> Vec<String> {
    stack
        .extensions
        .iter()
        .map(|extension| {
            format!(
                "{} {} ({})",
                extension.name, extension.version, extension.digest
            )
        })
        .collect()
}

#[cfg(test)]
mod service_provider_tests {
    use super::*;
    use alien_core::{DeploymentStatus, ReleaseInfo};

    fn state(extensions: serde_json::Value) -> DeploymentState {
        let stack: Stack = serde_json::from_value(serde_json::json!({
            "id": "app",
            "resources": {},
            "extensions": extensions
        }))
        .unwrap();
        DeploymentState {
            status: DeploymentStatus::Pending,
            platform: Platform::Aws,
            current_release: None,
            target_release: Some(ReleaseInfo {
                release_id: Some("rel_1".to_string()),
                version: None,
                description: None,
                stack,
                signed: None,
                signer_lists: Vec::new(),
            }),
            stack_state: None,
            environment_info: None,
            runtime_metadata: None,
            error: None,
            retry_requested: false,
            protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
        }
    }

    #[test]
    fn a_release_with_extensions_needs_the_provider_that_loaded_them() {
        let error = service_provider_for(
            &state(serde_json::json!([{
                "name": "acme",
                "version": "1.0.0",
                "digest": "sha256:0",
                "resourceTypes": {}
            }])),
            None,
        )
        .err()
        .expect("no silent default for a release with extensions");
        assert!(error.message.contains("acme"), "{error}");

        assert!(service_provider_for(&state(serde_json::json!([])), None).is_ok());
    }

    #[derive(Debug)]
    struct NeverStepped;

    #[async_trait::async_trait]
    impl alien_infra::step_protocol::Transport for NeverStepped {
        async fn step(
            &self,
            _request: &alien_infra::step_protocol::protocol::StepRequest,
            _timeout: std::time::Duration,
        ) -> std::result::Result<
            alien_infra::step_protocol::protocol::StepResponse,
            alien_infra::step_protocol::TransportFailure,
        > {
            unreachable!("the test never steps")
        }
    }

    /// A newer target arrived while an update was in a step it can't stop: the update finishes
    /// on the stack it was prepared from, so the type only that release defines keeps its
    /// extension's controller, though neither the current nor the target release lists it.
    #[test]
    fn an_unfinished_update_keeps_its_releases_controllers() {
        use alien_infra::step_protocol::test_controller::DNS_ZONE;

        let release = |id: &str, stack: Stack| ReleaseInfo {
            release_id: Some(id.to_string()),
            version: None,
            description: None,
            stack,
            signed: None,
            signer_lists: Vec::new(),
        };
        let empty: Stack = serde_json::from_value(serde_json::json!({
            "id": "app", "resources": {}
        }))
        .unwrap();
        let with_zone: Stack = serde_json::from_value(serde_json::json!({
            "id": "app",
            "resources": {},
            "extensions": [{
                "name": "acme", "version": "1.0.0", "digest": "sha256:0",
                "resourceTypes": { DNS_ZONE: {
                    "lifecycles": ["live"], "holdsData": false,
                    "setup": { "cloudformation": [], "terraform": [], "helm": [], "importers": [] },
                    "controllerPlatforms": ["test"], "permissionSets": [],
                    "link": { "permissionSets": [] }, "schemas": { "config": {}, "outputs": {} }
                }}
            }]
        }))
        .unwrap();
        let state = DeploymentState {
            status: DeploymentStatus::Updating,
            platform: Platform::Test,
            current_release: Some(release("rel_a", empty.clone())),
            target_release: Some(release("rel_c", empty)),
            stack_state: None,
            environment_info: None,
            runtime_metadata: Some(alien_core::RuntimeMetadata {
                pending_prepared_stack: Some(with_zone),
                pending_prepared_release_id: Some("rel_b".to_string()),
                ..Default::default()
            }),
            error: None,
            retry_requested: false,
            protocol_version: alien_core::DEPLOYMENT_PROTOCOL_VERSION,
        };
        let loaded = std::sync::Arc::new(
            alien_infra::LoadedExtensions::default()
                .with_hooks("acme", crate::testing::no_hooks("acme"))
                .with_controller(
                    "acme",
                    alien_infra::step_protocol::ProxyFactory::new(
                        "dep",
                        std::sync::Arc::new(NeverStepped),
                        None,
                    ),
                ),
        );
        let provider: std::sync::Arc<dyn alien_infra::PlatformServiceProvider> =
            std::sync::Arc::new(
                alien_infra::DefaultPlatformServiceProvider::default()
                    .with_releases(&state, |_| Ok(loaded.clone()))
                    .unwrap(),
            );

        let provider = service_provider_for(&state, Some(provider)).unwrap();
        let registry = resource_registry(&state, &provider).unwrap();
        registry
            .get_controller(DNS_ZONE.into(), Platform::Test)
            .unwrap();
    }

    /// The provider is loaded for the releases' extensions. Once the unfinished update finishes,
    /// its release becomes the current one and the newer target is applied, so the extensions
    /// change and the runner stops for the provider to be loaded again; a release change that
    /// keeps them leaves the provider as it is.
    #[test]
    fn finishing_an_unfinished_update_changes_what_the_provider_is_loaded_for() {
        let release = |id: &str, stack: Stack| ReleaseInfo {
            release_id: Some(id.to_string()),
            version: None,
            description: None,
            stack,
            signed: None,
            signer_lists: Vec::new(),
        };
        let empty: Stack = serde_json::from_value(serde_json::json!({
            "id": "app", "resources": {}
        }))
        .unwrap();
        let with_acme: Stack = serde_json::from_value(serde_json::json!({
            "id": "app", "resources": {},
            "extensions": [{ "name": "acme", "version": "1.0.0", "digest": "sha256:0", "resourceTypes": {} }]
        }))
        .unwrap();
        let mut unfinished = state(serde_json::json!([]));
        unfinished.current_release = Some(release("rel_a", empty.clone()));
        unfinished.target_release = Some(release("rel_c", empty.clone()));
        unfinished.runtime_metadata = Some(alien_core::RuntimeMetadata {
            pending_prepared_stack: Some(with_acme.clone()),
            pending_prepared_release_id: Some("rel_b".to_string()),
            ..Default::default()
        });

        let mut finished = unfinished.clone();
        finished.current_release = Some(release("rel_b", with_acme));
        finished.runtime_metadata = Some(alien_core::RuntimeMetadata::default());
        assert_ne!(
            extensions_loaded_for(&unfinished),
            extensions_loaded_for(&finished)
        );

        let mut moved_on = finished.clone();
        moved_on.target_release = Some(release("rel_d", empty));
        assert_eq!(
            extensions_loaded_for(&finished),
            extensions_loaded_for(&moved_on)
        );
    }
}
