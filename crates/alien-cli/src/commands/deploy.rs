//! Deploy command — creates or updates a deployment via the manager.
//!
//! Flow:
//! 1. Resolve/create deployment (via platform API for DG tokens, or from tracker)
//! 2. Discover manager URL (resolve_manager for OAuth, DG endpoint for DG tokens)
//! 3. Run step loop via manager (acquire → step → reconcile → release)

#[path = "deploy_setup_validation.rs"]
mod setup_validation;

use crate::commands::deployments::{parse_resource_prefix, MonitoringMode};

use crate::commands::{
    create_initial_deployment, deployment_actions, fetch_dev_deployment_live_state, value_access,
    wait_for_dev_deployment_ready_with_progress,
};
use crate::deployment_tracking::{
    validate_token, DeploymentToken, DeploymentTracker, ValidatedDeploymentInfo,
};
use crate::error::{ErrorData, Result};
use crate::execution_context::ExecutionMode;
use crate::ui::{command, contextual_heading, dim_label, success_line, FixedSteps};
use alien_cli_common::{
    network::{self, NetworkArgs, NetworkMode},
    SetupItem,
};
use alien_core::{
    ClientConfig, ComputeSettings, DeploymentState, DeploymentStatus, NetworkSettings, Platform,
};
use alien_deployment::loop_contract::{LoopOperation, LoopOutcome, LoopStopReason};
use alien_deployment::manager_api_transport::{
    acquire_deployment_with_payload, acquire_setup_run_deployment,
    combine_operation_and_finalization, finalize_step_loop, release_deployment,
    ManagerApiTransport,
};
use alien_deployment::runner::{RunnerPolicy, RunnerResult};
use alien_error::{AlienError, Context, ContextError, GenericError, IntoAlienError};
use alien_infra::ClientConfigExt;
use alien_manager_api::SdkResultExt as _;
use alien_platform_api::types::{
    DeploymentListItemResponse, DeploymentListItemResponseStatus, DeploymentUpdateOperationStatus,
    ListDeploymentsIncludeItem,
};
use alien_platform_api::Client as SdkClient;
use alien_platform_api::SdkResultExt as _;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use clap::Parser;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, USER_AGENT};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use tracing::info;
use uuid::Uuid;

#[derive(Parser, Debug, Clone)]
#[command(
    about = "Provision and update a customer deployment",
    long_about = "Provision and update a customer deployment in their cloud account.",
    after_help = "EXAMPLES:
    # Deploy to your own AWS environment
    alien deploy --name production --platform aws --secret-input descopeAccessKey=...

    # Deploy into an existing customer deployment group
    alien deploy --deployment-group customer-123 --name production --platform aws

    # Create a Machines deployment and print a host join command
    alien deploy --name eu-prod --machines

    # Set up a deployment from a customer deployment-group token
    alien deploy --token dg_abc123... --name production --platform aws

    # Deploy an existing deployment (uses stored API key)
    alien deploy --name production --platform aws

    # Read a deployment token from a protected file
    alien deploy --token-file deployment-token.txt --name prod --platform aws

    # Deploy without heartbeat capability
    alien deploy --token ax_deployment_xyz... --name prod --platform aws --no-heartbeat"
)]
pub struct DeployArgs {
    /// Deployment API key for authentication (optional if deployment is already tracked)
    #[arg(long, conflicts_with = "token_file")]
    pub token: Option<String>,

    /// Read the deployment API key from a file instead of exposing it in command arguments.
    #[arg(long)]
    pub token_file: Option<PathBuf>,

    /// Deployment name for identification in tracking
    #[arg(long)]
    pub name: Option<String>,

    /// Existing deployment group ID, name, or external ID for a new deployment.
    /// The group is inferred when --token contains a deployment-group key.
    #[arg(long, conflicts_with_all = ["token", "token_file"])]
    pub deployment_group: Option<String>,

    /// Target platform for the deployment (aws, gcp, azure, machines)
    #[arg(long, conflicts_with = "machines")]
    pub platform: Option<String>,

    /// Create or update a Machines deployment and print a host join command
    #[arg(long)]
    pub machines: bool,

    /// TOML file containing deployment settings.
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// Downgrade a quota failure to a visible warning for this deployment (repeatable).
    #[arg(
        long = "quota-warning-override",
        conflicts_with = "clear_quota_warning_overrides"
    )]
    pub quota_warning_overrides: Vec<String>,

    /// Remove all saved quota warning overrides from this deployment.
    #[arg(long)]
    pub clear_quota_warning_overrides: bool,

    /// Validate the config locally without authentication, API calls, or deployment tracking.
    #[arg(long, requires = "config")]
    pub validate_only: bool,

    /// Stack input value for setup (id=value).
    #[arg(long = "input")]
    pub input_values: Vec<String>,

    /// Secret stack input value for setup (id=value).
    #[arg(long = "secret-input")]
    pub secret_input_values: Vec<String>,

    /// Customer setup item to install, for a deployment-group token whose group
    /// offers more than one. The API rejects the request without it.
    #[arg(long = "setup-item", value_enum)]
    pub setup_item: Option<SetupItem>,

    /// Public subdomain for deployments in your own environment.
    ///
    /// This is only accepted when creating a new deployment without --token.
    #[arg(long)]
    pub public_subdomain: Option<String>,

    /// Physical-name prefix for generated cloud resources.
    /// Omit to let the manager generate one.
    #[arg(long, value_parser = parse_resource_prefix)]
    pub resource_prefix: Option<String>,

    /// Disable heartbeat capability
    #[arg(long)]
    pub no_heartbeat: bool,

    /// Grant ongoing setup permissions for a new deployment in your own AWS, GCP or Azure environment.
    /// Alien can then add and change infrastructure without a separate setup run.
    #[arg(long)]
    pub automatic_setup: bool,

    /// Run a recommended setup update on an installed deployment without asking first.
    #[arg(long, short = 'y')]
    pub yes: bool,

    /// Telemetry / monitoring mode.
    /// "auto" (default) uses the parent manager's built-in log store or external OTLP integration.
    /// "off" disables all monitoring.
    #[arg(long, value_enum, default_value_t = MonitoringMode::Auto)]
    pub monitoring: MonitoringMode,

    /// Manager to use for deployment.
    /// Omit for auto-resolve (platform resolves from deployment record).
    /// Use "none" to deploy without a manager (e.g., bootstrapping the manager itself).
    /// Or pass a specific manager ID.
    #[arg(long)]
    pub manager: Option<String>,

    /// Release channel followed by a newly created deployment.
    #[arg(long, default_value = "production")]
    pub channel: String,

    #[command(flatten)]
    pub network: NetworkArgs,
}

impl DeployArgs {
    fn resolve_token_file(&mut self) -> Result<()> {
        let Some(path) = self.token_file.as_deref() else {
            return Ok(());
        };
        let raw = std::fs::read_to_string(path).into_alien_error().context(
            ErrorData::ConfigurationError {
                message: format!("Failed to read token file {}", path.display()),
            },
        )?;
        let token = raw.trim();
        if token.is_empty() {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "token-file".to_string(),
                message: format!("Token file {} is empty", path.display()),
            }));
        }
        self.token = Some(token.to_owned());
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct ResolvedDeployArgs {
    name: String,
    platform: String,
    platform_enum: Platform,
    setup_management: alien_core::SetupManagement,
    network_settings: Option<NetworkSettings>,
    compute_settings: Option<ComputeSettings>,
    domain_settings: Option<alien_core::DomainSettings>,
    input_values: HashMap<String, serde_json::Value>,
    public_subdomain: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeployConfigFile {
    name: Option<String>,
    platform: Option<String>,
    setup_management: Option<alien_core::SetupManagement>,
    network: Option<DeployConfigNetwork>,
    compute: Option<ComputeSettings>,
    domains: Option<alien_core::DomainSettings>,
    inputs: Option<HashMap<String, String>>,
    secret_inputs: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum DeployConfigNetwork {
    UseDefault,
    Create {
        cidr: Option<String>,
        #[serde(default = "default_config_availability_zones")]
        availability_zones: u8,
    },
    ByoVpcAws {
        vpc_id: String,
        public_subnet_ids: Vec<String>,
        private_subnet_ids: Vec<String>,
        #[serde(default)]
        security_group_ids: Vec<String>,
    },
    ByoVpcGcp {
        network_name: String,
        subnet_name: String,
        region: String,
    },
    ByoVnetAzure {
        vnet_resource_id: String,
        public_subnet_name: String,
        private_subnet_name: String,
    },
}

fn default_config_availability_zones() -> u8 {
    2
}

impl From<DeployConfigNetwork> for NetworkSettings {
    fn from(value: DeployConfigNetwork) -> Self {
        match value {
            DeployConfigNetwork::UseDefault => NetworkSettings::UseDefault,
            DeployConfigNetwork::Create {
                cidr,
                availability_zones,
            } => NetworkSettings::Create {
                cidr,
                availability_zones,
            },
            DeployConfigNetwork::ByoVpcAws {
                vpc_id,
                public_subnet_ids,
                private_subnet_ids,
                security_group_ids,
            } => NetworkSettings::ByoVpcAws {
                vpc_id,
                public_subnet_ids,
                private_subnet_ids,
                security_group_ids,
            },
            DeployConfigNetwork::ByoVpcGcp {
                network_name,
                subnet_name,
                region,
            } => NetworkSettings::ByoVpcGcp {
                network_name,
                subnet_name,
                region,
            },
            DeployConfigNetwork::ByoVnetAzure {
                vnet_resource_id,
                public_subnet_name,
                private_subnet_name,
            } => NetworkSettings::ByoVnetAzure {
                vnet_resource_id,
                public_subnet_name,
                private_subnet_name,
                application_gateway_subnet_name: None,
                private_endpoint_subnet_name: None,
            },
        }
    }
}

fn resolve_deploy_args(args: &DeployArgs) -> Result<ResolvedDeployArgs> {
    let config = match args.config.as_ref() {
        Some(path) => Some(read_deploy_config(path)?),
        None => None,
    };

    let platform = if args.machines {
        "machines".to_string()
    } else {
        args.platform
            .clone()
            .or_else(|| config.as_ref().and_then(|config| config.platform.clone()))
            .ok_or_else(|| {
                AlienError::new(ErrorData::ValidationError {
                    field: "platform".to_string(),
                    message: "--platform, --machines, or config field `platform` is required."
                        .to_string(),
                })
            })?
    };

    let platform_enum = Platform::from_str(&platform).map_err(|e| {
        AlienError::new(ErrorData::ValidationError {
            field: "platform".to_string(),
            message: e,
        })
    })?;
    let setup_management = if args.automatic_setup {
        alien_core::SetupManagement::Automatic
    } else {
        config
            .as_ref()
            .and_then(|config| config.setup_management)
            .unwrap_or_default()
    };
    if setup_management == alien_core::SetupManagement::Automatic
        && !matches!(
            platform_enum,
            Platform::Aws | Platform::Gcp | Platform::Azure
        )
    {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "automatic-setup".to_string(),
            message:
                "Automatic setup is supported for CLI-installed AWS, GCP and Azure deployments."
                    .to_string(),
        }));
    }

    alien_preflights::quotas::validate_warning_overrides(
        platform_enum,
        &args.quota_warning_overrides,
    )
    .context(ErrorData::ValidationError {
        field: "quota-warning-override".into(),
        message: "Invalid quota warning override".into(),
    })?;

    let name = args
        .name
        .clone()
        .or_else(|| config.as_ref().and_then(|config| config.name.clone()))
        .ok_or_else(|| {
            AlienError::new(ErrorData::ValidationError {
                field: "name".to_string(),
                message: "--name or config field `name` is required.".to_string(),
            })
        })?;

    let network_settings = resolve_network_settings(args, config.as_ref(), &platform)?;
    if let Some(settings) = network_settings.as_ref() {
        network::validate_network_settings_for_platform(settings, platform_enum).map_err(
            |message| {
                AlienError::new(ErrorData::ValidationError {
                    field: "network".to_string(),
                    message,
                })
            },
        )?;
    }
    let compute_settings = config.as_ref().and_then(|config| config.compute.clone());
    validate_compute_settings(compute_settings.as_ref())?;
    let input_values = collect_raw_input_values(
        config.as_ref(),
        &args.input_values,
        &args.secret_input_values,
    )?;
    if args.token.is_some() && args.public_subdomain.is_some() {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "public-subdomain".to_string(),
            message:
                "--public-subdomain is only supported when creating a deployment without --token."
                    .to_string(),
        }));
    }

    Ok(ResolvedDeployArgs {
        name,
        platform,
        platform_enum,
        setup_management,
        network_settings,
        compute_settings,
        domain_settings: config.as_ref().and_then(|config| config.domains.clone()),
        input_values,
        public_subdomain: args.public_subdomain.clone(),
    })
}

fn validate_compute_settings(compute: Option<&ComputeSettings>) -> Result<()> {
    let Some(compute) = compute else {
        return Ok(());
    };
    for (pool, selection) in &compute.pools {
        selection.validate().map_err(|message| {
            AlienError::new(ErrorData::ValidationError {
                field: format!("compute.pools.{pool}"),
                message,
            })
        })?;
    }
    Ok(())
}

fn read_deploy_config(path: &Path) -> Result<DeployConfigFile> {
    let resolved_path = resolved_config_path(path);
    let contents = std::fs::read_to_string(path).into_alien_error().context(
        ErrorData::FileOperationFailed {
            operation: "read".to_string(),
            file_path: resolved_path.display().to_string(),
            reason: format!(
                "Failed to read deploy config '{}' (relative paths are resolved from the current working directory)",
                path.display()
            ),
        },
    )?;
    toml::from_str(&contents)
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!(
                "Failed to parse deploy config '{}' (resolved as '{}')",
                path.display(),
                resolved_path.display()
            ),
        })
}

fn resolved_config_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn resolve_network_settings(
    args: &DeployArgs,
    config: Option<&DeployConfigFile>,
    platform: &str,
) -> Result<Option<NetworkSettings>> {
    let cli_network = network::parse_network_settings(&args.network, platform).map_err(|e| {
        AlienError::new(ErrorData::ValidationError {
            field: "network".to_string(),
            message: e,
        })
    })?;
    if cli_network.is_some() || args.network.network_mode != NetworkMode::Auto {
        return Ok(cli_network);
    }

    Ok(config
        .and_then(|config| config.network.clone())
        .map(NetworkSettings::from))
}

fn collect_raw_input_values(
    config: Option<&DeployConfigFile>,
    input_values: &[String],
    secret_input_values: &[String],
) -> Result<HashMap<String, serde_json::Value>> {
    let mut values = HashMap::new();

    if let Some(config_inputs) = config.and_then(|config| config.inputs.as_ref()) {
        for (id, value) in config_inputs {
            values.insert(id.clone(), serde_json::Value::String(value.clone()));
        }
    }
    if let Some(config_inputs) = config.and_then(|config| config.secret_inputs.as_ref()) {
        for (id, value) in config_inputs {
            values.insert(id.clone(), serde_json::Value::String(value.clone()));
        }
    }
    for input in input_values {
        let (id, value) = parse_stack_input_arg(input, "--input")?;
        values.insert(id, parse_raw_stack_input_value(&value));
    }
    for input in secret_input_values {
        let (id, value) = parse_stack_input_arg(input, "--secret-input")?;
        values.insert(id, serde_json::Value::String(value));
    }

    Ok(values)
}

pub(crate) fn parse_raw_stack_input_value(value: &str) -> serde_json::Value {
    match serde_json::from_str::<Vec<String>>(value) {
        Ok(values) => {
            serde_json::Value::Array(values.into_iter().map(serde_json::Value::String).collect())
        }
        Err(_) => serde_json::Value::String(value.to_string()),
    }
}

fn to_sdk_stack_input_values(
    values: &HashMap<String, serde_json::Value>,
) -> Result<HashMap<String, alien_platform_api::types::StackInputValueRequest>> {
    values
        .iter()
        .map(|(id, value)| {
            let value = match value {
                serde_json::Value::String(value) => {
                    alien_platform_api::types::StackInputValueRequest::Variant0(value.clone())
                }
                serde_json::Value::Number(value) => {
                    let value = value.as_f64().ok_or_else(|| {
                        AlienError::new(ErrorData::ValidationError {
                            field: id.clone(),
                            message: "Stack input number must be finite.".to_string(),
                        })
                    })?;
                    alien_platform_api::types::StackInputValueRequest::Variant1(value)
                }
                serde_json::Value::Bool(value) => {
                    alien_platform_api::types::StackInputValueRequest::Variant2(*value)
                }
                serde_json::Value::Array(values)
                    if values.iter().all(serde_json::Value::is_string) =>
                {
                    alien_platform_api::types::StackInputValueRequest::Variant3(
                        values
                            .iter()
                            .filter_map(|value| value.as_str().map(ToString::to_string))
                            .collect(),
                    )
                }
                _ => {
                    return Err(AlienError::new(ErrorData::ValidationError {
                        field: id.clone(),
                        message: "Stack input must be a string, number, boolean, or string list."
                            .to_string(),
                    }));
                }
            };
            Ok((id.clone(), value))
        })
        .collect()
}

pub(crate) fn parse_stack_input_arg(input: &str, flag: &str) -> Result<(String, String)> {
    let Some((id, value)) = input.split_once('=') else {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: flag.trim_start_matches("--").to_string(),
            message: format!(
                "Invalid {flag} format: '{input}'. Use {}",
                if flag == "--secret-input-file" {
                    "ID=PATH"
                } else {
                    "id=value"
                }
            ),
        }));
    };
    let id = id.trim();
    if id.is_empty() {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: flag.trim_start_matches("--").to_string(),
            message: format!("Invalid {flag} format: input id cannot be empty"),
        }));
    }
    Ok((id.to_string(), value.to_string()))
}

/// Create authenticated platform client
fn create_platform_client(api_key: &str, base_url: &str) -> Result<SdkClient> {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {}", api_key))
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Invalid authorization header value".to_string(),
            })?,
    );
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static(crate::http_client::USER_AGENT),
    );

    let http_client = crate::http_client::builder()
        .default_headers(headers)
        .build()
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to create HTTP client".to_string(),
        })?;

    Ok(SdkClient::new_with_client(base_url, http_client))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiDeploymentGroup {
    id: String,
    project_id: String,
    /// Set by the by-name call: `true` when that call inserted the group. A
    /// manager that predates the field leaves it out.
    #[serde(default)]
    created: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiDeploymentGroupList {
    items: Vec<ApiDeploymentGroupListItem>,
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiDeploymentGroupListItem {
    id: String,
    name: String,
    external_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FirstPartyDeploymentSession {
    token: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateDeploymentApiResponse {
    deployment: CreateDeploymentApiDeployment,
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateDeploymentApiDeployment {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MachinesJoinTokenResponse {
    join_token: String,
    control_plane_url: Option<String>,
    cluster_id: Option<String>,
    #[serde(default)]
    capacity_groups: Option<std::collections::BTreeMap<String, alien_core::MachineProfile>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WrappedMachinesJoinToken<'a> {
    join_token: &'a str,
    control_plane_url: &'a str,
    cluster_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    capacity_groups: Option<&'a std::collections::BTreeMap<String, alien_core::MachineProfile>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeploymentInfoResponse {
    packages: Option<DeploymentInfoPackages>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeploymentInfoPackages {
    cli: Option<DeploymentInfoCliPackage>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeploymentInfoCliPackage {
    command_name: Option<String>,
    install_scripts: Option<DeploymentInfoInstallScripts>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeploymentInfoInstallScripts {
    linux: Option<String>,
}

async fn create_self_deployment(
    ctx: &ExecutionMode,
    tracker: &mut DeploymentTracker,
    resolved_args: &ResolvedDeployArgs,
    args: &DeployArgs,
) -> Result<crate::deployment_tracking::TrackedDeployment> {
    if ctx.is_standalone() {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "token".to_string(),
            message: "Pass --token: this manager creates deployments with a deployment-group token (from `alien onboard`)."
                .to_string(),
        }));
    }

    let base_url = ctx.base_url();
    let auth = ctx.auth_http().await?;
    let workspace = ctx.resolve_platform_workspace_context(true).await?;
    let (project_id, _project_link) = ctx.resolve_project(None, true).await?;

    // Without --deployment-group the new deployment gets its own group named
    // after it. Deployment names are unique only within a group, so a
    // deployment with this name in another group (created from another machine,
    // or untracked here) would silently get a same-named twin with its own
    // cloud resources.
    if args.deployment_group.is_none() {
        let existing = live_deployments_named(
            auth.sdk_client(),
            workspace.query.as_deref(),
            &project_id,
            &resolved_args.name,
        )
        .await?;
        if !existing.is_empty() {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "name".to_string(),
                message: duplicate_deployment_name_message(&resolved_args.name, &existing),
            }));
        }
    }

    let deployment_group = match args.deployment_group.as_deref() {
        Some(reference) => {
            resolve_self_deployment_group(
                &auth.client,
                &base_url,
                workspace.query.as_deref(),
                &project_id,
                reference,
            )
            .await?
        }
        None => {
            ensure_self_deployment_group(
                &auth.client,
                &base_url,
                workspace.query.as_deref(),
                &resolved_args.name,
                &project_id,
            )
            .await?
        }
    };
    // Only a group that `ensure_self_deployment_group` just made is ours to
    // remove. A group the user named was there before this run.
    let made_group = if args.deployment_group.is_none() {
        Some(deployment_group.created)
    } else {
        None
    };
    let (create_response, withheld) = match create_deployment_in_group(
        &auth,
        &workspace,
        &base_url,
        &deployment_group.id,
        resolved_args,
        args,
        &project_id,
    )
    .await
    {
        Ok(created) => created,
        Err(error) => {
            return Err(settle_group_after_refusal(
                &auth.client,
                &base_url,
                workspace.query.as_deref(),
                &deployment_group.id,
                made_group,
                error,
            )
            .await);
        }
    };
    // The deployment exists from here on, so a failure below is not a refused
    // create and the group is not cleaned up.
    store_withheld_answers(
        auth.sdk_client(),
        &workspace.name,
        &create_response.deployment.id,
        &withheld,
    )
    .await?;
    let deployment_token = create_response.token.ok_or_else(|| {
        AlienError::new(ErrorData::ConfigurationError {
            message: "Server did not return deployment token".to_string(),
        })
    })?;

    info!("   Deployment created: {}", create_response.deployment.id);
    tracker
        .add_deployment(resolved_args.name.clone(), deployment_token, &base_url)
        .await
        .context(ErrorData::ConfigurationError {
            message: "Failed to track newly created deployment".to_string(),
        })
}

/// Deployments in the project, in any group, that are named exactly `name` and
/// not deleted.
pub(super) async fn live_deployments_named(
    client: &SdkClient,
    workspace: Option<&str>,
    project_id: &str,
    name: &str,
) -> Result<Vec<DeploymentListItemResponse>> {
    let mut matches = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        // `search` is a substring match on deployment and group names; the
        // exact name is checked below.
        let mut request = client
            .list_deployments()
            .project(project_id)
            .search(name)
            .include(vec![ListDeploymentsIncludeItem::DeploymentGroup])
            .limit(NonZeroU64::new(100).expect("constant is non-zero"));
        if let Some(workspace) = workspace {
            request = request.workspace(workspace);
        }
        if let Some(cursor) = cursor.as_deref() {
            request = request.cursor(cursor);
        }
        let page = request
            .send()
            .await
            .into_sdk_error()
            .context(ErrorData::ApiRequestFailed {
                message: format!("Failed to check for an existing deployment named '{name}'"),
                url: None,
            })?
            .into_inner();
        matches.extend(page.items.into_iter().filter(|deployment| {
            deployment.name == name
                && deployment.status != DeploymentListItemResponseStatus::Deleted
        }));
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    Ok(matches)
}

fn duplicate_deployment_name_message(
    name: &str,
    existing: &[DeploymentListItemResponse],
) -> String {
    let references = existing
        .iter()
        .map(|deployment| match deployment.deployment_group.as_ref() {
            Some(group) => format!(
                "{} in group '{}'",
                deployment.id.as_str(),
                group.name.as_str()
            ),
            None => deployment.id.to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let update_hint = match existing {
        [deployment] => format!(
            "To update it from this machine, save a deployment key with `alien deployments token {} > deployment-token.txt` and run `alien deploy --token-file deployment-token.txt --name {name}`.",
            deployment.id.as_str()
        ),
        _ => format!(
            "To update one of them from this machine, save its deployment key with `alien deployments token <id> > deployment-token.txt` and run `alien deploy --token-file deployment-token.txt --name {name}`."
        ),
    };
    format!(
        "A deployment named '{name}' already exists in this project ({references}), and this machine has no stored key for it. {update_hint} To create another deployment with this name, pass --deployment-group with an existing group."
    )
}

async fn resolve_self_deployment_group(
    http_client: &reqwest::Client,
    base_url: &str,
    workspace: Option<&str>,
    project_id: &str,
    reference: &str,
) -> Result<ApiDeploymentGroup> {
    if reference.starts_with("dg_") {
        let path = format!("/v1/deployment-groups/{}", urlencoding::encode(reference));
        let url = api_url(base_url, &path, workspace)?;
        let response = http_client
            .get(url)
            .send()
            .await
            .into_alien_error()
            .context(ErrorData::ApiRequestFailed {
                message: format!("Failed to resolve deployment group {reference}"),
                url: None,
            })?;
        let group: ApiDeploymentGroup =
            parse_api_response(response, "Failed to resolve deployment group").await?;
        if group.project_id != project_id {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "deployment-group".to_string(),
                message: format!(
                    "Deployment group '{reference}' belongs to a different project. Pass a group from the selected project."
                ),
            }));
        }
        return Ok(group);
    }

    let mut matches = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut url = api_url(base_url, "/v1/deployment-groups", workspace)?;
        url.query_pairs_mut()
            .append_pair("project", project_id)
            .append_pair(
                "limit",
                &NonZeroU64::new(100)
                    .expect("constant is non-zero")
                    .to_string(),
            );
        if let Some(cursor) = cursor.as_deref() {
            url.query_pairs_mut().append_pair("cursor", cursor);
        }
        let response = http_client
            .get(url)
            .send()
            .await
            .into_alien_error()
            .context(ErrorData::ApiRequestFailed {
                message: format!("Failed to resolve deployment group {reference}"),
                url: None,
            })?;
        let groups: ApiDeploymentGroupList =
            parse_api_response(response, "Failed to list deployment groups").await?;
        matches.extend(groups.items.into_iter().filter(|group| {
            group.name == reference || group.external_id.as_deref() == Some(reference)
        }));
        cursor = groups.next_cursor;
        if cursor.is_none() {
            break;
        }
    }

    match matches.as_slice() {
        [group] => Ok(ApiDeploymentGroup {
            id: group.id.clone(),
            project_id: project_id.to_string(),
            created: None,
        }),
        [] => Err(AlienError::new(ErrorData::ValidationError {
            field: "deployment-group".to_string(),
            message: format!(
                "Deployment group '{reference}' was not found in this project. Run `alien onboard <customer-name> --allow <email|@domain>` or pass an existing group ID, name, or external ID."
            ),
        })),
        _ => Err(AlienError::new(ErrorData::ValidationError {
            field: "deployment-group".to_string(),
            message: format!(
                "Deployment group reference '{reference}' is ambiguous. Pass the group ID instead."
            ),
        })),
    }
}

async fn ensure_self_deployment_group(
    http_client: &reqwest::Client,
    base_url: &str,
    workspace: Option<&str>,
    name: &str,
    project_id: &str,
) -> Result<ApiDeploymentGroup> {
    let url = api_url(base_url, "/v1/deployment-groups/by-name", workspace)?;
    let response = http_client
        .put(url)
        .json(&serde_json::json!({
            "name": name,
            "project": project_id,
            "maxDeployments": 1,
        }))
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to ensure deployment group".to_string(),
        })?;
    parse_api_response(response, "Failed to ensure deployment group").await
}

async fn create_deployment_in_group(
    auth: &crate::auth::AuthHttp,
    workspace: &crate::execution_context::PlatformWorkspaceContext,
    base_url: &str,
    deployment_group_id: &str,
    resolved_args: &ResolvedDeployArgs,
    args: &DeployArgs,
    project_id: &str,
) -> Result<(CreateDeploymentApiResponse, WithheldAnswers)> {
    let session = create_first_party_deployment_session(
        &auth.client,
        base_url,
        workspace.query.as_deref(),
        deployment_group_id,
    )
    .await?;
    create_first_party_deployment_without_storing_answers(
        base_url,
        &session.token,
        resolved_args,
        args,
        project_id,
    )
    .await
}

/// A refused create must not leave the group it made behind. `made_group` is
/// `None` when the user chose the group, and otherwise what the by-name call
/// said about creating it. The manager refuses to delete a group that has a
/// deployment, so a create that got further than it looks is safe. A manager
/// that does not say whether it made the group gets nothing deleted: the group
/// id is in the error so the user can remove it.
async fn settle_group_after_refusal(
    http_client: &reqwest::Client,
    base_url: &str,
    workspace: Option<&str>,
    group_id: &str,
    made_group: Option<Option<bool>>,
    error: AlienError<ErrorData>,
) -> AlienError<ErrorData> {
    let note = match made_group {
        None | Some(Some(false)) => return error,
        Some(None) => format!(
            "No deployment was created. Deployment group {group_id} may be empty; this manager did not say whether the run created it. Delete it with `alien deployment-groups delete {group_id}` if it is not needed."
        ),
        Some(Some(true)) => match delete_deployment_group(http_client, base_url, workspace, group_id).await {
            Ok(true) => format!("No deployment was created. Deleted the empty deployment group {group_id} this run made."),
            Ok(false) => format!(
                "Deployment group {group_id} already holds a deployment, so it was kept."
            ),
            Err(delete_error) => format!(
                "No deployment was created. Could not delete the empty deployment group {group_id} this run made ({delete_error}). Delete it with `alien deployment-groups delete {group_id}`."
            ),
        },
    };
    error.context(ErrorData::ConfigurationError { message: note })
}

async fn delete_deployment_group(
    http_client: &reqwest::Client,
    base_url: &str,
    workspace: Option<&str>,
    group_id: &str,
) -> Result<bool> {
    let path = format!("/v1/deployment-groups/{}", urlencoding::encode(group_id));
    let url = api_url(base_url, &path, workspace)?;
    let response = http_client
        .delete(url)
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to delete deployment group".to_string(),
        })?;
    // The manager refuses to delete a group that holds a deployment.
    if response.status() == reqwest::StatusCode::CONFLICT {
        return Ok(false);
    }
    parse_empty_api_response(response, "Failed to delete deployment group").await?;
    Ok(true)
}

async fn create_first_party_deployment_session(
    http_client: &reqwest::Client,
    base_url: &str,
    workspace: Option<&str>,
    deployment_group_id: &str,
) -> Result<FirstPartyDeploymentSession> {
    let path = format!(
        "/v1/deployment-groups/{}/first-party-session",
        urlencoding::encode(deployment_group_id)
    );
    let url = api_url(base_url, &path, workspace)?;
    let response = http_client
        .post(url)
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to create first-party deployment session".to_string(),
        })?;
    parse_api_response(response, "Failed to create first-party deployment session").await
}

async fn set_first_party_deployment_inputs(
    base_url: &str,
    session_token: &str,
    platform: &str,
    input_values: &HashMap<String, serde_json::Value>,
    release_channel: &str,
) -> Result<()> {
    let http_client = create_platform_http_client(session_token)?;
    let url = api_url(base_url, "/v1/deployments/first-party-inputs", None)?;
    let response = http_client
        .put(url)
        .json(&first_party_inputs_request_body(
            platform,
            input_values,
            release_channel,
        ))
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to set first-party deployment inputs".to_string(),
        })?;
    parse_empty_api_response(response, "Failed to set first-party deployment inputs").await
}

fn first_party_inputs_request_body(
    platform: &str,
    input_values: &HashMap<String, serde_json::Value>,
    release_channel: &str,
) -> serde_json::Value {
    serde_json::json!({
        "platform": platform,
        "inputValues": input_values,
        "releaseChannel": release_channel,
    })
}

/// The answers a deploy holds back from the create request, by input id.
type WithheldAnswers = serde_json::Map<String, serde_json::Value>;

/// Creates a deployment from a first-party session. Only the answers to
/// boolean inputs go to the hosted inputs endpoint: the platform plans
/// resources from them, a boolean is never a secret, and the manager can start
/// the first apply as soon as the deployment exists. No other answer does,
/// whether the user gave it as a secret or as an ordinary input: whether an
/// input is a secret is the stack's to say, and a deployment manager that holds
/// values must be the only one to see them, so they are written after the
/// create, to the manager for the inputs it holds and to the platform for the
/// rest. An older platform that validates and stores inputs itself and
/// refuses the create for a missing required input gets that one answer back
/// in the inputs, once.
/// The caller stores the returned answers: once the deployment exists, a
/// failure to store them is not a refused create.
async fn create_first_party_deployment_without_storing_answers(
    base_url: &str,
    session_token: &str,
    resolved_args: &ResolvedDeployArgs,
    args: &DeployArgs,
    project_id: &str,
) -> Result<(CreateDeploymentApiResponse, WithheldAnswers)> {
    let mut inputs = HashMap::new();
    let mut withheld = serde_json::Map::new();
    for (id, value) in resolved_args.input_values.clone() {
        withheld.insert(id, value);
    }
    if !withheld.is_empty()
        && setup_validation::is_prepared_before_creation(resolved_args.platform_enum)
    {
        // Reading the release needs the session bound to this channel first.
        set_first_party_deployment_inputs(
            base_url,
            session_token,
            &resolved_args.platform,
            &inputs,
            &args.channel,
        )
        .await?;
        let gates =
            setup_validation::boolean_input_ids(base_url, session_token, resolved_args, args).await;
        for id in gates {
            if let Some(value) = withheld.remove(&id) {
                inputs.insert(id, value);
            }
        }
    }
    loop {
        // Bind the preparation request to this exact channel even without inputs.
        set_first_party_deployment_inputs(
            base_url,
            session_token,
            &resolved_args.platform,
            &inputs,
            &args.channel,
        )
        .await?;
        match send_group_session_create(base_url, session_token, resolved_args, args, project_id)
            .await?
        {
            Ok(response) => return Ok((response, withheld)),
            Err(error) => {
                let Some(input) = value_access::missing_required_input(&error, &withheld) else {
                    return Err(group_session_create_failed(&error));
                };
                if let Some(value) = withheld.remove(&input) {
                    inputs.insert(input, value);
                }
            }
        }
    }
}

#[cfg(test)]
async fn create_first_party_deployment(
    client: &alien_platform_api::Client,
    workspace: &str,
    base_url: &str,
    session_token: &str,
    resolved_args: &ResolvedDeployArgs,
    args: &DeployArgs,
    project_id: &str,
) -> Result<CreateDeploymentApiResponse> {
    let (response, withheld) = create_first_party_deployment_without_storing_answers(
        base_url,
        session_token,
        resolved_args,
        args,
        project_id,
    )
    .await?;
    store_withheld_answers(client, workspace, &response.deployment.id, &withheld).await?;
    Ok(response)
}

#[cfg(test)]
fn deploy_inputs_for_test(
    platform: &str,
    input_values: HashMap<String, serde_json::Value>,
) -> (ResolvedDeployArgs, DeployArgs) {
    let resolved = ResolvedDeployArgs {
        name: "customer".to_string(),
        platform: platform.to_string(),
        platform_enum: Platform::from_str(platform).expect("a platform"),
        setup_management: alien_core::SetupManagement::Manual,
        network_settings: None,
        compute_settings: None,
        domain_settings: None,
        input_values,
        public_subdomain: None,
    };
    let args = DeployArgs::try_parse_from(["deploy", "--name", "customer", "--platform", platform])
        .expect("deployment arguments should parse");
    (resolved, args)
}

#[cfg(test)]
pub(crate) async fn create_first_party_deployment_for_test(
    client: &alien_platform_api::Client,
    workspace: &str,
    base_url: &str,
    platform: &str,
    input_values: HashMap<String, serde_json::Value>,
) -> Result<serde_json::Value> {
    let (resolved, args) = deploy_inputs_for_test(platform, input_values);
    let created = create_first_party_deployment(
        client, workspace, base_url, "session", &resolved, &args, "prj",
    )
    .await?;
    Ok(serde_json::json!({ "deploymentId": created.deployment.id }))
}

#[cfg(test)]
pub(crate) async fn gate_inputs_for_test(
    base_url: &str,
    platform: &str,
) -> std::collections::HashSet<String> {
    let (resolved, args) = deploy_inputs_for_test(platform, HashMap::new());
    setup_validation::validate_before_creation(base_url, "token", &resolved, &args)
        .await
        .expect("the release is prepared")
}

fn group_session_create_failed(error: &AlienError<GenericError>) -> AlienError<ErrorData> {
    AlienError::new(ErrorData::ConfigurationError {
        message: format!(
            "Failed to create deployment ({}): {}",
            error.code, error.message
        ),
    })
}

/// The outer error is a failure to send or to read the answer; the inner one
/// is the platform's refusal, with its code and context.
async fn send_group_session_create(
    base_url: &str,
    session_token: &str,
    resolved_args: &ResolvedDeployArgs,
    args: &DeployArgs,
    project_id: &str,
) -> Result<std::result::Result<CreateDeploymentApiResponse, AlienError<GenericError>>> {
    setup_validation::validate_before_creation(base_url, session_token, resolved_args, args)
        .await?;
    let http_client = create_platform_http_client(session_token)?;
    let body = deployment_create_request_body(resolved_args, args, project_id)?;

    let url = api_url(base_url, "/v1/deployments", None)?;
    let response = http_client
        .post(url)
        .json(&body)
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to create deployment".to_string(),
        })?;
    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        return Ok(Err(value_access::platform_error(status.as_u16(), &text)));
    }
    response
        .json()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to create deployment: failed to parse response".to_string(),
        })
        .map(Ok)
}

pub(crate) fn deployment_manager_http_client(
    deployment_token: &str,
    workspace: Option<&str>,
) -> Result<reqwest::Client> {
    let deployment_auth = format!("Bearer {deployment_token}");
    match workspace {
        Some(workspace) => crate::auth::client_with_auth_and_workspace(&deployment_auth, workspace),
        None => crate::auth::client_with_header(&deployment_auth),
    }
}

pub(super) use alien_cli_common::SETUP_CAPABILITIES;

fn deployment_create_request_body(
    resolved_args: &ResolvedDeployArgs,
    args: &DeployArgs,
    project_id: &str,
) -> Result<serde_json::Value> {
    let stack_settings = deployment_stack_settings_json(resolved_args, args)?;
    let mut body = serde_json::json!({
        "name": resolved_args.name,
        "project": project_id,
        "platform": resolved_args.platform,
        "stackSettings": stack_settings,
        "inputValues": {},
        "releaseChannel": args.channel,
        "setupMethod": "cli",
        "setupCapabilities": SETUP_CAPABILITIES,
    });

    if let Some(setup_item) = args.setup_item {
        body["setupItem"] = serde_json::Value::String(setup_item.api_name().to_string());
    }
    if let Some(resource_prefix) = args.resource_prefix.as_ref() {
        body["resourcePrefix"] = serde_json::Value::String(resource_prefix.clone());
    }
    if let Some(public_subdomain) = resolved_args.public_subdomain.as_ref() {
        body["publicSubdomain"] = serde_json::Value::String(public_subdomain.clone());
    }
    Ok(body)
}

fn deployment_stack_settings_json(
    resolved_args: &ResolvedDeployArgs,
    args: &DeployArgs,
) -> Result<serde_json::Value> {
    let mut settings = serde_json::json!({
        "deploymentModel": if uses_push_deployment_model(resolved_args.platform_enum) {
            "push"
        } else {
            "pull"
        },
        "heartbeats": if args.no_heartbeat { "off" } else { "on" },
        "telemetry": match args.monitoring {
            MonitoringMode::Off => "off",
            MonitoringMode::Auto => "auto",
        },
        "updates": "auto",
        "setupManagement": resolved_args.setup_management,
    });

    if args.clear_quota_warning_overrides || !args.quota_warning_overrides.is_empty() {
        settings["quotaWarningOverrides"] = serde_json::json!(args.quota_warning_overrides);
    }
    if let Some(access) = args.network.endpoint_access {
        settings["endpointAccess"] = serde_json::json!(access);
    }

    if let Some(network_settings) = resolved_args.network_settings.as_ref() {
        settings["network"] = serde_json::to_value(network_settings)
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to serialize network settings".to_string(),
            })?;
    }

    if let Some(compute_settings) = resolved_args.compute_settings.as_ref() {
        settings["compute"] = serde_json::to_value(compute_settings)
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to serialize compute settings".to_string(),
            })?;
    }

    if let Some(domains) = resolved_args.domain_settings.as_ref() {
        settings["domains"] = serde_json::to_value(domains).into_alien_error().context(
            ErrorData::ConfigurationError {
                message: "Failed to serialize domain settings".to_string(),
            },
        )?;
    }

    Ok(settings)
}

fn uses_push_deployment_model(platform: Platform) -> bool {
    matches!(
        platform,
        Platform::Aws | Platform::Gcp | Platform::Azure | Platform::Machines | Platform::Test
    )
}

async fn create_machines_join_command(
    base_url: &str,
    deployment_token: &str,
    deployment_id: &str,
    platform: Platform,
) -> Result<String> {
    let info = fetch_deployment_info(base_url, deployment_token, platform)
        .await
        .ok();
    let join_token = create_machines_join_token(base_url, deployment_token, deployment_id).await?;
    let cli_name = info
        .as_ref()
        .and_then(|info| info.packages.as_ref())
        .and_then(|packages| packages.cli.as_ref())
        .and_then(|cli| cli.command_name.as_deref())
        .unwrap_or("alien-deploy");
    let install_script_url = info
        .as_ref()
        .and_then(|info| info.packages.as_ref())
        .and_then(|packages| packages.cli.as_ref())
        .and_then(|cli| cli.install_scripts.as_ref())
        .and_then(|scripts| scripts.linux.as_deref());

    Ok(machines_join_command(
        cli_name,
        install_script_url,
        &join_token,
    ))
}

async fn fetch_deployment_info(
    base_url: &str,
    token: &str,
    platform: Platform,
) -> Result<DeploymentInfoResponse> {
    let http_client = create_platform_http_client(token)?;
    let mut url = api_url(base_url, "/v1/deployment-info", None)?;
    url.query_pairs_mut()
        .append_pair("platform", platform.as_str());
    let response = http_client
        .get(url)
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to fetch deployment info".to_string(),
        })?;
    parse_api_response(response, "Failed to fetch deployment info").await
}

async fn create_machines_join_token(
    base_url: &str,
    token: &str,
    deployment_id: &str,
) -> Result<String> {
    let http_client = create_platform_http_client(token)?;
    let path = format!(
        "/v1/machines/deployments/{}/join-tokens/rotate",
        urlencoding::encode(deployment_id)
    );
    let response = http_client
        .post(api_url(base_url, &path, None)?)
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to create Machines join token".to_string(),
        })?;
    let response: MachinesJoinTokenResponse =
        parse_api_response(response, "Failed to create Machines join token").await?;
    normalize_machines_join_token_response(response)
}

/// Returns the token a host passes to `join`. The API returns an `aj1_` token
/// that already carries the control plane URL and cluster ID; a raw token is
/// wrapped with them the same way `alien deploy --machines` does.
pub(crate) fn host_join_token(
    join_token: &str,
    control_plane_url: &str,
    cluster_id: &str,
) -> Result<String> {
    normalize_machines_join_token_response(MachinesJoinTokenResponse {
        join_token: join_token.to_string(),
        control_plane_url: Some(control_plane_url.to_string()),
        cluster_id: Some(cluster_id.to_string()),
        capacity_groups: None,
    })
}

fn normalize_machines_join_token_response(response: MachinesJoinTokenResponse) -> Result<String> {
    let join_token = response.join_token.trim();
    if join_token.is_empty() {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: "Platform API returned an empty Machines join token".to_string(),
        }));
    }
    if join_token.starts_with("aj1_") {
        return Ok(join_token.to_string());
    }

    let control_plane_url = response
        .control_plane_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let cluster_id = response
        .cluster_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());

    match (control_plane_url, cluster_id) {
        (Some(control_plane_url), Some(cluster_id)) => {
            validate_machines_control_plane_url(control_plane_url)?;
            let payload = WrappedMachinesJoinToken {
                join_token,
                control_plane_url,
                cluster_id,
                capacity_groups: response.capacity_groups.as_ref(),
            };
            let json = serde_json::to_vec(&payload).into_alien_error().context(
                ErrorData::ConfigurationError {
                    message: "Failed to encode Machines join token context".to_string(),
                },
            )?;
            Ok(format!("aj1_{}", URL_SAFE_NO_PAD.encode(json)))
        }
        _ => Err(AlienError::new(ErrorData::ConfigurationError {
            message:
                "Platform API returned a raw Machines join token without control plane context"
                    .to_string(),
        })),
    }
}

fn validate_machines_control_plane_url(value: &str) -> Result<()> {
    let url = reqwest::Url::parse(value).map_err(|e| {
        AlienError::new(ErrorData::ConfigurationError {
            message: format!("Platform API returned an invalid Machines control plane URL: {e}"),
        })
    })?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: "Platform API returned an invalid Machines control plane URL".to_string(),
        }));
    }
    Ok(())
}

pub(crate) fn machines_join_command(
    cli_name: &str,
    install_script_url: Option<&str>,
    join_token: &str,
) -> String {
    if let Some(install_script_url) = install_script_url {
        return format!(
            "curl -fsSL {} | sudo bash -s -- join --token {}",
            shell_single_quote(install_script_url),
            shell_single_quote(join_token)
        );
    }

    format!(
        "sudo {cli_name} join --token {}",
        shell_single_quote(join_token)
    )
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn api_url(base_url: &str, path: &str, workspace: Option<&str>) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(&format!("{}{}", base_url.trim_end_matches('/'), path))
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Invalid platform API base URL".to_string(),
        })?;
    if let Some(workspace) = workspace {
        url.query_pairs_mut().append_pair("workspace", workspace);
    }
    Ok(url)
}

/// Converts the deployment settings to a typed API client's settings. A
/// client generated from an older spec drops compute pool fields it doesn't
/// know, such as a data disk choice, so that is refused instead of sent.
fn typed_stack_settings<T>(settings: &serde_json::Value, api: &str) -> Result<T>
where
    T: serde::de::DeserializeOwned + serde::Serialize,
{
    let typed: T = serde_json::from_value(settings.clone())
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!("Failed to convert deployment settings for the {api}"),
        })?;
    let sent =
        serde_json::to_value(&typed)
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to serialize deployment settings".to_string(),
            })?;
    if let Some(pools) = settings.pointer("/compute/pools") {
        super::deployment_actions::ensure_pool_fields_kept(pools, &sent["compute"]["pools"])?;
    }
    Ok(typed)
}

/// Creates a deployment with the stack input answers given to `alien deploy`.
///
/// Only the answers to boolean inputs (`gate_inputs`) are in the first create
/// request. The platform plans resources from them, a boolean is never a
/// secret, and the manager can start the first apply as soon as the
/// deployment exists. Whether any other input is a secret is the stack's to
/// say, and a deployment manager that holds values must be the only one to
/// see a secret: the hosted API would read it from the request body even if
/// it refused the request. The other answers are written after the
/// deployment exists, to the manager for the inputs it holds and to the
/// platform for the rest. When the platform rejects the create for a missing
/// required input (an older platform that validates and stores inputs
/// itself), that one answer is put back and the create is sent again. An
/// answer is put back at most once over the whole create: any refusal or
/// missing-input error for an input already put back fails it. A failure to
/// store the answers leaves the deployment in place and says how to retry.
pub(crate) async fn create_deployment_with_answers(
    client: &alien_platform_api::Client,
    workspace: &str,
    request: &mut alien_platform_api::types::NewDeploymentRequest,
    answers: &HashMap<String, serde_json::Value>,
    gate_inputs: &std::collections::HashSet<String>,
) -> Result<alien_platform_api::types::CreateDeploymentResponse> {
    let failed = |message: &str| ErrorData::ConfigurationError {
        message: message.to_string(),
    };
    let mut withheld = serde_json::Map::new();
    let ids: Vec<String> = request.input_values.keys().cloned().collect();
    for id in ids {
        if gate_inputs.contains(&id) {
            continue;
        }
        if request.input_values.remove(&id).is_some() {
            if let Some(value) = answers.get(&id) {
                withheld.insert(id, value.clone());
            }
        }
    }
    let mut put_back = std::collections::HashSet::new();
    let response = loop {
        match client
            .create_deployment()
            .workspace(workspace)
            .body(&*request)
            .send()
            .await
            .into_sdk_error()
        {
            Ok(response) => break response.into_inner(),
            Err(error) if value_access::is_held_value_refusal(&error) => {
                let Some(input) = value_access::refused_input(&error)
                    .filter(|input| request.input_values.contains_key(input))
                else {
                    return Err(error).context(failed(
                        "Failed to create deployment with deployment group token",
                    ));
                };
                if put_back.contains(&input) {
                    return Err(error).context(failed(&format!(
                        "The platform refused the answer for '{input}' again after it was put back"
                    )));
                }
                request.input_values.remove(&input);
                if let Some(value) = answers.get(&input) {
                    withheld.insert(input, value.clone());
                }
            }
            Err(error) => {
                let Some(input) = value_access::missing_required_input(&error, &withheld) else {
                    return Err(error).context(failed(
                        "Failed to create deployment with deployment group token",
                    ));
                };
                if !put_back.insert(input.clone()) {
                    return Err(error).context(failed(&format!(
                        "The platform asked for the answer for '{input}' again after it was put back"
                    )));
                }
                if let Some(value) = withheld
                    .remove(&input)
                    .and_then(|value| serde_json::from_value(value).ok())
                {
                    request.input_values.insert(input, value);
                }
            }
        }
    };

    store_withheld_answers(client, workspace, &response.deployment.id, &withheld).await?;
    Ok(response)
}

async fn store_withheld_answers(
    client: &alien_platform_api::Client,
    workspace: &str,
    created_id: &str,
    withheld: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    if withheld.is_empty() {
        return Ok(());
    }
    let mut ids: Vec<&str> = withheld.keys().map(String::as_str).collect();
    ids.sort_unstable();
    deployment_actions::store_created_inputs(client, workspace, created_id, withheld)
        .await
        .context(ErrorData::ApiRequestFailed {
            message: format!(
                "Deployment '{created_id}' was created, but the answers for {} were not stored. It was not deleted. Store them with `alien deployments set-inputs {created_id}` (--secret-input ID=<value> for each).",
                ids.join(", ")
            ),
            url: None,
        })
}

async fn create_standalone_deployment(
    token: &str,
    base_url: &str,
    resolved_args: &ResolvedDeployArgs,
    args: &DeployArgs,
    stack_settings: &serde_json::Value,
) -> Result<serde_json::Value> {
    let settings: alien_manager_api::types::StackSettings =
        typed_stack_settings(stack_settings, "manager")?;
    let platform: alien_manager_api::types::Platform =
        serde_json::from_value(serde_json::json!(resolved_args.platform.as_str()))
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to convert deployment platform for the manager".to_string(),
            })?;
    // The answers go to the manager URL the user gave, so it must be a TLS
    // endpoint or this machine, and a redirect must not send them again.
    let http = if resolved_args.input_values.is_empty() {
        create_platform_http_client(token)?
    } else {
        value_access::checked_manager_url(base_url)?;
        build_platform_http_client(
            token,
            crate::http_client::builder().redirect(reqwest::redirect::Policy::none()),
        )?
    };
    let client = alien_manager_api::Client::new_with_client(base_url, http);
    let response = client
        .create_deployment()
        .body_map(|body| {
            let mut body = body
                .name(resolved_args.name.clone())
                .platform(platform)
                .stack_settings(settings)
                .input_values(
                    resolved_args
                        .input_values
                        .clone()
                        .into_iter()
                        .collect::<serde_json::Map<String, serde_json::Value>>(),
                );
            if let Some(prefix) = &args.resource_prefix {
                body = body.resource_prefix(prefix.clone());
            }
            body
        })
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to create deployment with deployment group token".to_string(),
        })?
        .into_inner();
    serde_json::to_value(response)
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to serialize deployment response".to_string(),
        })
}

fn create_platform_http_client(token: &str) -> Result<reqwest::Client> {
    build_platform_http_client(token, crate::http_client::builder())
}

fn build_platform_http_client(
    token: &str,
    builder: reqwest::ClientBuilder,
) -> Result<reqwest::Client> {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {}", token))
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Invalid authorization header value".to_string(),
            })?,
    );
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static(crate::http_client::USER_AGENT),
    );

    builder
        .default_headers(headers)
        .build()
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to create HTTP client".to_string(),
        })
}

async fn parse_api_response<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
    message: &str,
) -> Result<T> {
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: format!(
                "{message} (HTTP {status}): {body}{}",
                old_platform_hint(&body)
            ),
        }));
    }

    response
        .json()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!("{message}: failed to parse response"),
        })
}

/// The platform's answer to a stack with encryption keys before it could ask the CLI to create
/// them. This CLI always says it can, so only an older platform answers this way.
const OLD_PLATFORM_KEY_REFUSAL: &str = "enter a deployment through stack import";

/// Explains a refusal that comes from a platform older than this CLI.
fn old_platform_hint(body: &str) -> &'static str {
    if body.contains("SETUP_METHOD_CANNOT_INSTALL_RESOURCES")
        && body.contains(OLD_PLATFORM_KEY_REFUSAL)
    {
        "\nThis platform cannot yet create encryption keys during a CLI setup. Use the CloudFormation or Terraform setup for this stack, or ask the platform's administrator to update it."
    } else {
        ""
    }
}

async fn parse_empty_api_response(response: reqwest::Response, message: &str) -> Result<()> {
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: format!("{message} (HTTP {status}): {body}"),
        }));
    }
    Ok(())
}

/// Main entry point for deploy command
pub async fn deploy_task(args: DeployArgs, ctx: ExecutionMode) -> Result<()> {
    let environment = std::env::vars().collect();
    deploy_task_with_environment(args, ctx, &environment).await
}

/// The protocol the manager records for a deployment. Every report about the
/// deployment must keep it, so it is never replaced by this binary's default.
pub(crate) fn recorded_protocol_version(deployment_id: &str, recorded: i32) -> Result<u32> {
    u32::try_from(recorded)
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!(
                "The manager reported an invalid protocol version {recorded} for deployment {deployment_id}"
            ),
        })
}

async fn deploy_task_with_environment(
    mut args: DeployArgs,
    ctx: ExecutionMode,
    environment: &HashMap<String, String>,
) -> Result<()> {
    args.resolve_token_file()?;

    #[cfg(not(feature = "platform"))]
    if args.channel != "production" {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: "This manager doesn't support release channels: every release goes to every deployment.".to_string(),
        }));
    }

    let mut resolved_args = resolve_deploy_args(&args)?;

    if args.validate_only {
        println!("Deployment config is valid.");
        return Ok(());
    }

    if let ExecutionMode::Dev { port } = ctx {
        return deploy_local_dev_task(resolved_args, port).await;
    }

    info!("Starting deploy command");
    if resolved_args.setup_management == alien_core::SetupManagement::Automatic {
        println!("Infrastructure management: Alien can create, change, and remove infrastructure for this installation, including resources added by future releases. New cloud permissions can require an explicit setup update.");
    }
    println!(
        "{}",
        contextual_heading(
            "Deploying",
            &resolved_args.name,
            &[("to", &resolved_args.platform)]
        )
    );
    let steps = if resolved_args.platform_enum == Platform::Machines {
        FixedSteps::new(&["Resolve deployment", "Create join command"])
    } else {
        FixedSteps::new(&[
            "Resolve deployment",
            "Connect to manager",
            "Provision resources",
            "Activate",
        ])
    };
    steps.activate(0, Some(resolved_args.name.clone()));

    let platform = resolved_args.platform_enum;

    // Validate runner-local provider configuration before creating any durable
    // deployment record or token. Machines does not use a local cloud client.
    let client_config = if platform == Platform::Machines {
        None
    } else {
        Some(
            ClientConfig::from_env(platform, environment)
                .await
                .context(ErrorData::ConfigurationError {
                    message: format!("Failed to build client config for platform {:?}", platform),
                })?,
        )
    };

    let base_url = ctx.base_url();

    // Step 1: Load or register the deployment (via platform API)
    let mut tracker = DeploymentTracker::new()?;
    // Only the platform API is asked whether a stored key is still live; in dev and
    // standalone mode `base_url` is a manager, whose deployments it cannot speak for.
    let existing_deployment = if ctx.is_platform() {
        tracker
            .resolve_live_deployment(&resolved_args.name, &base_url)
            .await?
    } else {
        tracker.get_deployment(&resolved_args.name).cloned()
    };
    // A deployment group token passed for an existing deployment, with its group.
    let mut supplied_group_token: Option<(String, String)> = None;
    let resuming_existing = existing_deployment.is_some();
    let tracked_deployment = match existing_deployment {
        Some(deployment) => {
            info!("Found tracked deployment '{}'", resolved_args.name);
            match args.token.as_ref() {
                Some(provided_token) if deployment.api_key != *provided_token => {
                    match validate_token(provided_token, &base_url).await? {
                        DeploymentToken::Deployment {
                            deployment_id,
                            project_id,
                            workspace_id,
                        } => {
                            info!(
                                "Updating stored API key for deployment '{}'",
                                resolved_args.name
                            );
                            tracker.track(
                                resolved_args.name.clone(),
                                provided_token.clone(),
                                ValidatedDeploymentInfo {
                                    deployment_id,
                                    workspace_id,
                                    project_id,
                                },
                            )?
                        }
                        // A group token authorizes creating deployments and running
                        // setup, not re-keying one that already exists: keep the
                        // stored deployment key and hold the group token as setup
                        // authority.
                        DeploymentToken::DeploymentGroup {
                            deployment_group_id,
                            ..
                        } => {
                            supplied_group_token =
                                Some((deployment_group_id, provided_token.clone()));
                            deployment
                        }
                    }
                }
                _ => deployment,
            }
        }
        None => {
            info!(
                "Deployment '{}' not tracked yet, registering...",
                resolved_args.name
            );

            if let Some(token) = args.token.as_ref() {
                let token_info = validate_token(token, &base_url).await?;

                match token_info {
                    DeploymentToken::Deployment { .. } => {
                        info!("   Using deployment token");
                        tracker
                            .add_deployment(resolved_args.name.clone(), token.clone(), &base_url)
                            .await
                            .context(ErrorData::ConfigurationError {
                                message: "Failed to register deployment".to_string(),
                            })?
                    }
                    DeploymentToken::DeploymentGroup {
                        deployment_group_id,
                        deployment_group_name,
                        workspace_name,
                        project_id,
                        ..
                    } => {
                        supplied_group_token = Some((deployment_group_id, token.clone()));
                        info!(
                            "   Using deployment group token for group '{}'",
                            deployment_group_name
                        );
                        info!("   Creating new deployment '{}'...", resolved_args.name);

                        let sdk_client = create_platform_client(token, &base_url)?;

                        let stack_settings = deployment_stack_settings_json(&resolved_args, &args)?;

                        let parsed_setup_item = match args.setup_item {
                            Some(item) => Some(
                                serde_json::from_value(serde_json::Value::String(
                                    item.api_name().to_string(),
                                ))
                                .into_alien_error()
                                .context(
                                    ErrorData::ValidationError {
                                        field: "setup-item".to_string(),
                                        message: format!(
                                            "The API does not accept setup item '{}'",
                                            item.cli_name()
                                        ),
                                    },
                                )?,
                            ),
                            None => None,
                        };

                        let gate_inputs = if ctx.is_platform() {
                            setup_validation::validate_before_creation(
                                &base_url,
                                token,
                                &resolved_args,
                                &args,
                            )
                            .await?
                        } else {
                            Default::default()
                        };

                        let response_json = if ctx.is_platform() {
                            let mut request = alien_platform_api::types::NewDeploymentRequest {
                                deployment_group_external_id: None,
                                installation: None,
        base_platform: None,
                                setup_capabilities: Vec::new(),
                                setup_item: parsed_setup_item,
                                name: resolved_args
                                    .name
                                    .clone()
                                    .try_into()
                                    .into_alien_error()
                                    .context(ErrorData::ValidationError {
                                        field: "name".to_string(),
                                        message: "Invalid deployment name".to_string(),
                                    })?,
                                platform: resolved_args
                                    .platform
                                    .as_str()
                                    .try_into()
                                    .into_alien_error()
                                    .context(ErrorData::ValidationError {
                                        field: "platform".to_string(),
                                        message: "Invalid platform value".to_string(),
                                    })?,
                                project: project_id.clone().try_into().into_alien_error().context(
                                    ErrorData::ValidationError {
                                        field: "project".to_string(),
                                        message: "Invalid project".to_string(),
                                    },
                                )?,
                                stack_settings: Some(typed_stack_settings(
                                    &stack_settings,
                                    "Platform API",
                                )?),
                                resource_prefix: args
                                    .resource_prefix
                                    .clone()
                                    .map(TryInto::try_into)
                                    .transpose()
                                    .into_alien_error()
                                    .context(ErrorData::ValidationError {
                                        field: "resource_prefix".to_string(),
                                        message: "Invalid resource prefix".to_string(),
                                    })?,
                                manager_id: None,
                                operator_permission: None,
                                operator_scope: None,
                                pinned_release_id: None,
                                release_channel: args.channel.clone().try_into().into_alien_error().context(
                                    ErrorData::ValidationError {
                                        field: "channel".to_string(),
                                        message: "Channel names must start with a letter and contain only lowercase letters, numbers, and hyphens.".to_string(),
                                    },
                                )?,
                                environment_variables: None,
                                deployment_group_id: None,
                                environment_info: None,
                                input_values: to_sdk_stack_input_values(
                                    &resolved_args.input_values,
                                )?,
                                held_env_names: Vec::new(),
                                public_subdomain: None,
                                initial_desired_release: alien_platform_api::types::NewDeploymentRequestInitialDesiredRelease::Active,
                                setup_method: None,
                                setup_metadata: None,
                                setup_handoff: ::std::default::Default::default(),
                                cloud_account_id: None,
                                region: None,
                                dedicated_account: None,
                            };
                            let create_response = create_deployment_with_answers(
                                &sdk_client,
                                &workspace_name,
                                &mut request,
                                &resolved_args.input_values,
                                &gate_inputs,
                            )
                            .await?;

                            serde_json::to_value(&create_response)
                                .into_alien_error()
                                .context(ErrorData::ConfigurationError {
                                    message: "Failed to serialize response".to_string(),
                                })?
                        } else {
                            create_standalone_deployment(
                                token,
                                &base_url,
                                &resolved_args,
                                &args,
                                &stack_settings,
                            )
                            .await?
                        };

                        let deployment_id = response_json
                            .get("deployment")
                            .and_then(|d| d.get("id"))
                            .and_then(|id| id.as_str())
                            .ok_or_else(|| {
                                AlienError::new(ErrorData::ConfigurationError {
                                    message: "Failed to extract deployment ID from response"
                                        .to_string(),
                                })
                            })?
                            .to_string();

                        let deployment_token = response_json
                            .get("token")
                            .and_then(|t| t.as_str())
                            .ok_or_else(|| {
                                AlienError::new(ErrorData::ConfigurationError {
                                    message: "Server did not return deployment token".to_string(),
                                })
                            })?
                            .to_string();

                        info!("   Deployment created: {}", deployment_id);

                        tracker
                            .add_deployment(resolved_args.name.clone(), deployment_token, &base_url)
                            .await
                            .context(ErrorData::ConfigurationError {
                                message: "Failed to track newly created deployment".to_string(),
                            })?
                    }
                }
            } else {
                create_self_deployment(&ctx, &mut tracker, &resolved_args, &args).await?
            }
        }
    };

    if resuming_existing {
        if let Some(requested) = resolved_args.public_subdomain.as_deref() {
            if !ctx.is_platform() {
                return Err(AlienError::new(ErrorData::ValidationError {
                    field: "public-subdomain".to_string(),
                    message: "An existing standalone deployment cannot change its public subdomain. Omit --public-subdomain when resuming it.".to_string(),
                }));
            }
            let existing = create_platform_client(&tracked_deployment.api_key, &base_url)?
                .get_deployment()
                .id(&tracked_deployment.deployment_id)
                .send()
                .await
                .into_sdk_error()
                .context(ErrorData::ApiRequestFailed {
                    message: format!("reading deployment {}", tracked_deployment.deployment_id),
                    url: None,
                })?
                .into_inner();
            validate_existing_public_subdomain(
                requested,
                existing
                    .public_subdomain
                    .as_ref()
                    .map(|value| value.as_str()),
            )?;
        }
    }

    steps.complete(
        0,
        Some(format!(
            "{} ({})",
            resolved_args.name, tracked_deployment.deployment_id
        )),
    );

    if platform == Platform::Machines {
        steps.activate(1, Some("Rotating join token".to_string()));
        let join_command = create_machines_join_command(
            &base_url,
            &tracked_deployment.api_key,
            &tracked_deployment.deployment_id,
            resolved_args.platform_enum,
        )
        .await?;
        steps.complete(1, Some("Join command ready".to_string()));
        drop(steps);
        println!(
            "{}",
            success_line("Machines deployment is ready to join hosts.")
        );
        println!();
        println!("{}", command(&join_command));
        return Ok(());
    }

    // Step 2: Resolve manager
    steps.activate(1, Some("Discovering manager...".to_string()));

    let manager_ctx = ctx
        .resolve_manager(&tracked_deployment.project_id, &resolved_args.platform)
        .await?;
    // Provisioning calls the manager's sync endpoints, which require
    // deployment-scoped authorization. Manager discovery may use a user or
    // project credential, but that credential must never leak into setup.
    let manager_http_client = deployment_manager_http_client(
        &tracked_deployment.api_key,
        manager_ctx.workspace.as_deref(),
    )?;
    let manager_client =
        alien_manager_api::Client::new_with_client(&manager_ctx.manager_url, manager_http_client);

    steps.complete(1, Some(format!("Manager: {}", manager_ctx.manager_url)));

    // Step 3: Initialize with manager and run deployment
    steps.activate(2, Some(tracked_deployment.deployment_id.clone()));

    // Get deployment state from manager
    let mut deployment = manager_client
        .get_deployment()
        .id(&tracked_deployment.deployment_id)
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!(
                "Failed to get deployment '{}' from manager.",
                tracked_deployment.deployment_id
            ),
        })?
        .into_inner();

    let status: DeploymentStatus =
        serde_json::from_value(serde_json::Value::String(deployment.status.clone()))
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: format!("Unknown deployment status: {}", deployment.status),
            })?;
    let installed_stack_state: Option<alien_core::StackState> = deployment
        .stack_state
        .take()
        .map(serde_json::from_value)
        .transpose()
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to deserialize stack_state".to_string(),
        })?;
    // The config file cannot see growth made through a compute update, so a
    // smaller volume size there keeps the deployment's size instead of asking
    // for a shrink or a compute change.
    if let Some(compute) = resolved_args.compute_settings.as_mut() {
        let current: Option<alien_core::StackSettings> = deployment
            .stack_settings
            .clone()
            .map(serde_json::from_value)
            .transpose()
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to deserialize stack_settings".to_string(),
            })?;
        for kept in alien_core::container_resources::keep_volume_sizes_over_setup_source(
            compute,
            installed_stack_state.as_ref(),
            current
                .as_ref()
                .and_then(|settings| settings.compute.as_ref()),
        ) {
            steps.println(&dim_label(&format!(
                "Keeping {}'s {} GiB volume; the config asks for {} GiB. Set volumeSizeGib = {} to match.",
                kept.container_id, kept.kept_gib, kept.requested_gib, kept.kept_gib
            )));
        }
    }

    let requested_overrides = (args.clear_quota_warning_overrides
        || !args.quota_warning_overrides.is_empty())
    .then_some(&args.quota_warning_overrides);
    if let Some(overrides) = requested_overrides {
        let saved: alien_core::StackSettings = deployment
            .stack_settings
            .clone()
            .map(serde_json::from_value)
            .transpose()
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to deserialize saved quota warning overrides".into(),
            })?
            .unwrap_or_default();
        // Validate the complete request before saving any part of it.
        if !ctx.is_platform()
            && resolved_args
                .compute_settings
                .as_ref()
                .is_some_and(|compute| saved.compute.as_ref() != Some(compute))
        {
            validate_resume_compute(&ResumeCompute {
                status: &status,
                has_installed_release: deployment.current_release_id.is_some(),
                platform_mode: false,
                current: saved.compute.as_ref(),
                requested: resolved_args.compute_settings.as_ref(),
            })?;
        }
        if *overrides != saved.quota_warning_overrides {
            let patch = if ctx.is_platform() {
                let patch = resume_override_patch(
                    &saved,
                    resolved_args.compute_settings.as_ref(),
                    overrides,
                    &status,
                    deployment.current_release_id.is_some(),
                )?;
                let url = api_url(
                    &base_url,
                    &format!(
                        "/v1/deployments/{}/compute",
                        urlencoding::encode(&tracked_deployment.deployment_id)
                    ),
                    None,
                )?;
                let response = create_platform_http_client(&tracked_deployment.api_key)?
                    .patch(url)
                    .json(&patch)
                    .send()
                    .await
                    .into_alien_error()
                    .context(ErrorData::ApiRequestFailed {
                        message: "saving quota warning overrides before deployment".into(),
                        url: None,
                    })?;
                parse_api_response::<serde_json::Value>(
                    response,
                    "Failed to save quota warning overrides",
                )
                .await?;
                patch
            } else {
                manager_client
                    .set_quota_warning_overrides()
                    .id(&tracked_deployment.deployment_id)
                    .body(alien_manager_api::types::SetQuotaWarningOverridesRequest {
                        quota_warning_overrides: overrides.clone(),
                    })
                    .send()
                    .await
                    .into_sdk_error()
                    .await
                    .context(ErrorData::ApiRequestFailed {
                        message: "saving quota warning overrides before deployment".into(),
                        url: None,
                    })?;
                serde_json::json!({ "quotaWarningOverrides": overrides })
            };
            let mut updated = saved;
            updated.quota_warning_overrides = overrides.clone();
            if patch.get("compute").is_some() {
                updated.compute = resolved_args.compute_settings.clone();
            }
            deployment.stack_settings =
                Some(serde_json::to_value(updated).into_alien_error().context(
                    ErrorData::ConfigurationError {
                        message: "Failed to serialize saved deployment settings".into(),
                    },
                )?);
            if status == DeploymentStatus::Running {
                steps.complete(2, Some("Settings update accepted".to_string()));
                steps.skip(3, Some("Settings saved".to_string()));
                drop(steps);
                if ctx.is_platform() {
                    println!(
                        "Quota warning overrides saved; deployment reconciliation was requested."
                    );
                } else {
                    println!("Quota warning overrides saved. Use `alien deployments redeploy` to apply them to a running deployment.");
                }
                return Ok(());
            }
        }
    }

    let client_config = client_config.expect("non-Machines deploys validate client config");

    // An installed deployment with nothing pending has nothing to deploy, and
    // one whose update waits for setup needs setup authority this run must
    // bring: say so now instead of waiting for a lock nobody grants.
    let has_installed_release = deployment.current_release_id.is_some();
    // Read through the typed record, as the rest of this command does: a renamed field fails to
    // compile instead of silently reading as "not a direct setup".
    let typed_metadata: Option<alien_core::RuntimeMetadata> = match deployment
        .runtime_metadata
        .as_ref()
    {
        None => None,
        Some(metadata) => match serde_json::to_value(metadata)
            .and_then(serde_json::from_value::<alien_core::RuntimeMetadata>)
        {
            Ok(metadata) => Some(metadata),
            Err(error) => {
                // Treated as "not a direct setup", but said out loud: a record this CLI cannot
                // read would otherwise send a direct install down the wrong path in silence.
                tracing::warn!(error = %error, "could not read the deployment's runtime metadata; treating it as not a direct setup");
                None
            }
        },
    };
    let direct_setup = typed_metadata.as_ref().is_some_and(|metadata| {
        metadata.initial_setup_authority == alien_core::InitialSetupAuthority::DirectSetup
    });
    // What a setup run would still change on a running install. Recommended, never required.
    let setup_drift = if status == DeploymentStatus::Running && has_installed_release {
        installed_setup_drift(
            typed_metadata.as_ref(),
            installed_stack_state.as_ref(),
            platform,
            aws_boundary_inputs(&client_config, deployment.stack_settings.as_ref()),
        )?
    } else {
        Vec::new()
    };
    let initial_setup = existing_deployment_plan(
        &status,
        None,
        ctx.is_platform(),
        has_installed_release,
        direct_setup,
        false,
    ) == ExistingDeploymentPlan::InitialSetup;
    let initial_automatic_setup = initial_setup
        && deployment.stack_settings.as_ref().is_some_and(|settings| {
            settings
                .get("setupManagement")
                .and_then(serde_json::Value::as_str)
                == Some("automatic")
        });
    let (deployment_group_id, active_update) =
        if ctx.is_platform() && (!initial_setup || initial_automatic_setup) {
            let (group, active_update) = platform_deployment_progress(
                &base_url,
                &tracked_deployment.api_key,
                &tracked_deployment.deployment_id,
            )
            .await?;
            (Some(group), active_update)
        } else {
            (None, None)
        };
    let plan = existing_deployment_plan(
        &status,
        active_update,
        ctx.is_platform(),
        has_installed_release,
        direct_setup,
        !setup_drift.is_empty(),
    );
    // A running deployment whose setup is behind and has no update waiting: the setup update is
    // offered here instead of "Nothing to do".
    let drift_offered = !setup_drift.is_empty()
        && status == DeploymentStatus::Running
        && active_update.is_none()
        && plan == (ExistingDeploymentPlan::SetupUpdate { retry: false });
    if plan == ExistingDeploymentPlan::WaitForManager {
        return Err(AlienError::new(ErrorData::DeploymentFailed {
            message: format!(
                "Deployment '{}' is {status:?} with an update waiting for setup. Setup can run once the manager returns it to running; check `alien deployments get {}`.",
                resolved_args.name, tracked_deployment.deployment_id
            ),
        }));
    }
    if plan == ExistingDeploymentPlan::NothingToDo {
        steps.complete(2, Some("Nothing to deploy".to_string()));
        steps.skip(3, Some("Already running".to_string()));
        drop(steps);
        println!(
            "{}",
            success_line("Deployment is running with no pending update. Nothing to do.")
        );
        if !direct_setup && !setup_drift.is_empty() {
            println!(
                "{}\n{}",
                dim_label("Setup is behind, and this deployment's setup is owned by its CloudFormation or Terraform template:"),
                describe_setup_drift(&setup_drift)
            );
            println!(
                "{}",
                dim_label("Re-run your template to bring it up to date. `alien deploy` does not change resources the template owns.")
            );
        } else {
            println!("{}", dim_label(&setup_current_note(direct_setup)));
            for line in earlier_denials_note(installed_stack_state.as_ref()) {
                println!("{}", dim_label(&line));
            }
        }
        println!(
            "{} {}",
            dim_label("Next"),
            command(&format!(
                "alien deployments redeploy {}",
                tracked_deployment.deployment_id
            ))
        );
        return Ok(());
    }

    // Hand-added policies that go silent under the permissions boundary: listed before a
    // drift-offered update asks, and on a retry of an interrupted setup update (which has no
    // drift list but installs the same boundary).
    let mut boundary_note: Option<String> = None;
    if direct_setup
        && platform == Platform::Aws
        && matches!(plan, ExistingDeploymentPlan::SetupUpdate { .. })
    {
        if let (Some(aws), Some(state), Some(stack)) = (
            client_config.aws_config(),
            installed_stack_state.as_ref(),
            typed_metadata
                .as_ref()
                .and_then(|metadata| metadata.prepared_stack.as_ref()),
        ) {
            boundary_note = hand_added_policy_note(aws, stack, state).await;
        }
    }
    if drift_offered {
        steps.println(&format!(
            "Setup is behind the current release:\n{}",
            describe_setup_drift(&setup_drift)
        ));
    }
    if let Some(note) = boundary_note.as_deref() {
        steps.println(note);
    }
    if drift_offered {
        if !args.yes {
            crate::interaction::InteractionMode::current(false).require_prompt(
                "Setup is behind. Pass --yes to run the setup update without asking.",
            )?;
            if !crate::output::prompt_confirm("Run the setup update now?", true)? {
                drop(steps);
                println!("{}", dim_label("Nothing changed."));
                return Ok(());
            }
        }
    }

    // Deployment records intentionally omit the release stack. Resolve it
    // before entering the step loop; a missing or incompatible target is a
    // configuration error, not an observe-only deployment.
    let deployment_token = tracked_deployment.api_key.as_str();
    let manager_ctx_ref = &manager_ctx;
    let (target_release, current_release) = load_run_releases(
        deployment.desired_release_id.as_deref(),
        deployment.current_release_id.as_deref(),
        matches!(plan, ExistingDeploymentPlan::SetupUpdate { .. }),
        move |release_id: String| async move {
            load_release(manager_ctx_ref, deployment_token, &release_id, platform).await
        },
    )
    .await?;

    // Setup runs with setup authority for the deployment group; the
    // deployment token keeps configuring the runtime.
    let (setup_client, setup_token) = match plan {
        ExistingDeploymentPlan::SetupUpdate { .. } | ExistingDeploymentPlan::InitialSetup
            if ctx.is_platform()
                && (initial_automatic_setup
                    || matches!(plan, ExistingDeploymentPlan::SetupUpdate { .. })) =>
        {
            let deployment_group_id = deployment_group_id.as_deref().ok_or_else(|| {
                AlienError::new(ErrorData::ConfigurationError {
                    message: "A setup update needs the deployment's group from the platform"
                        .to_string(),
                })
            })?;
            let supplied_group_token = match supplied_group_token.as_ref() {
                Some((group, _)) if group != deployment_group_id => {
                    return Err(AlienError::new(ErrorData::ValidationError {
                        field: "token".to_string(),
                        message: format!(
                            "The deployment group token is for group {group}, but deployment '{}' belongs to group {deployment_group_id}.",
                            resolved_args.name
                        ),
                    }));
                }
                Some((_, token)) => Some(token.as_str()),
                None => None,
            };
            let setup_token = setup_authority_token(
                supplied_group_token,
                || async {
                    let auth = ctx.auth_http().await?;
                    let workspace = ctx.resolve_platform_workspace_context(true).await?;
                    Ok(LoginSession {
                        client: auth.client,
                        workspace: workspace.query,
                    })
                },
                &base_url,
                deployment_group_id,
                &resolved_args.name,
                &if drift_offered {
                    "has setup behind the current release".to_string()
                } else {
                    plan.setup_reason(&status)
                },
            )
            .await?;
            if drift_offered {
                // The platform opens the operation for the installed release, so the setup run
                // hands off to an operation the manager completes (no stranded `provisioning`).
                open_setup_update_operation(
                    &base_url,
                    &setup_token,
                    &tracked_deployment.deployment_id,
                )
                .await?;
            }
            let client = alien_manager_api::Client::new_with_client(
                &manager_ctx.manager_url,
                deployment_manager_http_client(&setup_token, manager_ctx.workspace.as_deref())?,
            );
            (Some(client), Some(setup_token))
        }
        ExistingDeploymentPlan::InitialSetup if initial_automatic_setup => (
            Some(manager_ctx.client.clone()),
            manager_ctx.auth_token.clone(),
        ),
        _ => (None, None),
    };
    // The client that holds the lock: setup authority for a setup update.
    let lock_client = setup_client.as_ref().unwrap_or(&manager_client);

    // Build deployment state
    let mut current = DeploymentState {
        status,
        platform,
        current_release,
        target_release,
        stack_state: installed_stack_state,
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
        protocol_version: recorded_protocol_version(
            &deployment.id,
            deployment.deployment_protocol_version,
        )?,
    };

    // Running deploy on a failed deployment is an implicit retry request
    if current.status.is_failed() {
        info!(
            "Deployment is in {:?} state, setting retry_requested to proceed",
            current.status
        );
        current.retry_requested = true;
    }

    // Build minimal deployment config
    let mut stack_settings: alien_core::StackSettings = deployment
        .stack_settings
        .map(serde_json::from_value)
        .transpose()
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to deserialize stack_settings".to_string(),
        })?
        .unwrap_or_default();

    if let Some(overrides) = requested_overrides {
        stack_settings.quota_warning_overrides = overrides.clone();
    }

    if let Some(compute) = reconcile_resume_compute(
        ResumeCompute {
            status: &current.status,
            has_installed_release,
            platform_mode: ctx.is_platform(),
            current: stack_settings.compute.as_ref(),
            requested: resolved_args.compute_settings.as_ref(),
        },
        &base_url,
        deployment_token,
        &tracked_deployment.deployment_id,
    )
    .await?
    {
        stack_settings.compute = Some(compute);
    }

    if let Some(requested_domains) = resolved_args.domain_settings.as_ref() {
        if stack_settings.domains.as_ref() != Some(requested_domains) {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "domains".to_string(),
                message: "Domain settings differ from the existing deployment. Update its stack settings before resuming setup.".to_string(),
            }));
        }
    }

    let mut config: alien_core::DeploymentConfig = serde_json::from_value(serde_json::json!({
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

    // The manager persists bindings in stack settings, but the executor and preflights
    // read them off the deployment config. Losing them here presents every adopted
    // resource as unbound, which reads as a release that dropped its bindings.
    if let Some(external_bindings) = stack_settings.external_bindings.clone() {
        config.external_bindings = external_bindings;
    }

    let setup_owned_status = matches!(
        plan,
        ExistingDeploymentPlan::InitialSetup | ExistingDeploymentPlan::SetupUpdate { .. }
    );

    // A local retry flag does not make a failed deployment claimable.
    // Validate the resume configuration first, then requeue with the same
    // authority that will acquire execution. The API rejects a live contender.
    if matches!(
        current.status,
        DeploymentStatus::PreflightsFailed
            | DeploymentStatus::InitialSetupFailed
            | DeploymentStatus::ProvisioningFailed
            | DeploymentStatus::UpdateFailed
            | DeploymentStatus::RefreshFailed
    ) {
        if ctx.is_platform() {
            request_deployment_retry(
                &base_url,
                setup_token.as_deref().unwrap_or(deployment_token),
                &tracked_deployment.deployment_id,
            )
            .await?;
        } else {
            lock_client
                .retry_deployment()
                .id(&tracked_deployment.deployment_id)
                .send()
                .await
                .into_sdk_error()
                .await
                .context(ErrorData::ApiRequestFailed {
                    message: "retrying deployment before resuming setup".to_string(),
                    url: None,
                })?;
        }
    }
    steps.activate(2, Some("Waiting for execution ownership".to_string()));

    // Acquire → step loop → reconcile → release (all via manager)
    let session = format!("cli-deploy-{}", Uuid::new_v4());
    let acquisition = if setup_owned_status {
        acquire_setup_run_deployment(
            lock_client,
            &tracked_deployment.deployment_id,
            &session,
            stack_settings.deployment_model,
        )
        .await
    } else {
        acquire_deployment_with_payload(
            &manager_client,
            &tracked_deployment.deployment_id,
            &session,
            stack_settings.deployment_model,
        )
        .await
    };
    let acquired_deployment = match acquisition {
        Ok(deployment) => deployment,
        Err(error) => {
            if ctx.is_platform()
                && completed_after_acquisition_miss(
                    &error,
                    &base_url,
                    deployment_token,
                    &tracked_deployment.deployment_id,
                )
                .await?
            {
                steps.complete(2, Some("Completed by manager".to_string()));
                steps.skip(3, Some("Already running".to_string()));
                drop(steps);
                println!(
                    "{}",
                    success_line("Deployment completed while waiting for execution ownership.")
                );
                return Ok(());
            }
            return Err(error).context(ErrorData::ConfigurationError {
                message: if setup_owned_status {
                    "Failed to acquire setup deployment lock"
                } else {
                    "Failed to acquire deployment lock"
                }
                .to_string(),
            });
        }
    };

    if let Some(acquired_config) = acquired_deployment
        .deployment
        .get("deploymentConfig")
        .cloned()
    {
        config = serde_json::from_value(acquired_config)
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to deserialize deploymentConfig from acquired deployment"
                    .to_string(),
            })?;
    } else if manager_ctx.workspace.is_some() {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: "Setup acquisition did not return deploymentConfig".to_string(),
        }));
    } else if let Some(input_values) = acquired_deployment.deployment.get("inputValues") {
        // Standalone acquisition returns stored inputs on the record rather than
        // a full config. Use that locked snapshot, including on resumes where
        // the deployer does not repeat the original input flags.
        config.input_values = serde_json::from_value(input_values.clone())
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to deserialize stored deployment inputs".to_string(),
            })?;
    }
    config.setup_run = setup_owned_status;
    config.setup_run_id = setup_owned_status.then(|| uuid::Uuid::new_v4().to_string());
    config.manager_url = Some(manager_ctx.manager_url.clone());
    config.deployment_token = Some(tracked_deployment.api_key.clone());

    // Re-fetch under lock (manager may have advanced the state)
    let deployment = manager_client
        .get_deployment()
        .id(&tracked_deployment.deployment_id)
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to re-fetch deployment under lock".to_string(),
        })?
        .into_inner();

    current.status = serde_json::from_value(serde_json::Value::String(deployment.status.clone()))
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
    current.runtime_metadata = deployment
        .runtime_metadata
        .map(|rm| serde_json::to_value(rm).and_then(serde_json::from_value))
        .transpose()
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to deserialize runtime_metadata".to_string(),
        })?;

    let transport = ManagerApiTransport::with_execution_claim(
        lock_client.clone(),
        session.clone(),
        acquired_deployment.execution_claim.clone(),
    );
    // The checksums saved in the deployment must match the next run too.
    alien_deployment::persisted_digest_key::use_user_secrets_digest_key();

    let policy = RunnerPolicy {
        max_steps: 400,
        operation: if setup_owned_status {
            LoopOperation::InitialSetup
        } else {
            LoopOperation::Deploy
        },
        delay_strategy: alien_deployment::runner::DelayStrategy::Inline,
    };

    // A setup update that removes data-holding resources says so, first, and asks before it
    // runs: the preflight refusal that sent the customer here has long scrolled away. The check
    // prepares the target with the acquired deployment config, the one setup itself uses (it
    // carries monitoring, which decides whether a Worker needs the secrets vault), so it can only
    // run once the lock is held. Declining releases it without checkpointing, like a refusal.
    if matches!(plan, ExistingDeploymentPlan::SetupUpdate { .. }) {
        if let (Some(installed), Some(target)) = (
            current.current_release.as_ref(),
            current.target_release.as_ref(),
        ) {
            if let Some(warning) = setup_update_data_warning(
                current
                    .runtime_metadata
                    .as_ref()
                    .and_then(|metadata| metadata.prepared_stack.as_ref()),
                &installed.stack,
                &target.stack,
                current.stack_state.as_ref(),
                &config,
            )
            .await
            {
                steps.println(&warning);
                let stop = match data_loss_decision(
                    args.yes,
                    crate::interaction::InteractionMode::current(false).is_machine(),
                ) {
                    DataLossDecision::Proceed => None,
                    DataLossDecision::Refuse => Some(Err(AlienError::new(
                        ErrorData::ConfigurationError {
                            message: format!(
                                "{warning}\nThis setup update removes data. Pass --yes to run it anyway."
                            ),
                        },
                    ))),
                    DataLossDecision::Ask => {
                        match crate::output::prompt_confirm(
                            "Run the setup update and remove these resources?",
                            false,
                        ) {
                            Ok(true) => None,
                            Ok(false) => Some(Ok(())),
                            Err(error) => Some(Err(error)),
                        }
                    }
                };
                if let Some(outcome) = stop {
                    let released = release_deployment(
                        lock_client,
                        &tracked_deployment.deployment_id,
                        &session,
                        acquired_deployment.execution_claim.as_ref(),
                    )
                    .await;
                    combine_operation_and_finalization(outcome, released).context(
                        ErrorData::GenericError {
                            message: "setup update stopped".to_string(),
                        },
                    )?;
                    drop(steps);
                    println!("{}", dim_label("Nothing changed."));
                    return Ok(());
                }
            }
        }
    }

    // A setup update re-runs setup on an installed deployment: prepare the
    // target release's setup-owned resources, then hand off like initial setup.
    // Preparation has not applied changes; on refusal, release without checkpointing.
    if matches!(plan, ExistingDeploymentPlan::SetupUpdate { .. }) {
        current = prepare_setup_update_with_lease()
            .current(&current)
            .config(&config)
            .client_config(&client_config)
            .lock_client(lock_client)
            .deployment_id(&tracked_deployment.deployment_id)
            .session(&session)
            .maybe_execution_claim(acquired_deployment.execution_claim.as_ref())
            .call()
            .await?;
    }

    steps.activate(2, Some(tracked_deployment.deployment_id.clone()));
    let progress_steps = steps.clone();
    let on_progress: alien_deployment::runner::ProgressCallback = Box::new(move |progress| {
        if let Some(retry) = &progress.checkpoint_retry {
            progress_steps.warn(&retry.notice());
            return;
        }
        if let Some(stack_state) = progress.stack_state {
            progress_steps.sync_deployment_resources(&stack_state.resources, progress.status);
        }
    });
    let runner_result = alien_deployment::runner::run_step_loop(
        &mut current,
        &mut config,
        &client_config,
        &tracked_deployment.deployment_id,
        &policy,
        &transport,
        None,
        Some(&on_progress),
    )
    .await;
    drop(on_progress);
    let semantic_failure_status = runner_result.as_ref().ok().and_then(|result| {
        (result.loop_result.outcome == LoopOutcome::Failure)
            .then(|| result.loop_result.final_status.clone())
    });

    let runner_result = finalize_step_loop(
        lock_client,
        &tracked_deployment.deployment_id,
        &session,
        acquired_deployment.execution_claim.as_ref(),
        &current,
        runner_result,
    )
    .await;

    // Semantic failures are checkpointed as a successful runner return. Mark
    // the visible step failed after finalization, but before converting that
    // outcome back into the detailed operation error returned to the caller.
    if let Some(status) = semantic_failure_status {
        steps.fail(2, Some(format!("{status:?}")));
    }

    let RunnerResult {
        loop_result,
        steps_executed,
        ..
    } = runner_result.context(ErrorData::GenericError {
        message: "deployment step loop failed".to_string(),
    })?;

    info!(
        steps_executed = steps_executed,
        stop_reason = ?loop_result.stop_reason,
        outcome = ?loop_result.outcome,
        final_status = ?loop_result.final_status,
        "Deployment loop finished"
    );

    // Handle runner outcome. `handed_off` means this run finished setup and the
    // manager now provisions the deployment, so it is not running yet.
    let handed_off = match loop_result.outcome {
        LoopOutcome::Success => {
            steps.complete(2, Some("Resources ready".to_string()));
            steps.complete(3, Some("Running".to_string()));
            false
        }
        LoopOutcome::Failure => {
            steps.fail(2, Some(format!("{:?}", loop_result.final_status)));
            let failed = ErrorData::DeploymentFailed {
                message: format!(
                    "{} failed",
                    describe_failed_status(&loop_result.final_status)
                ),
            };
            // The final state's headline error names each failed resource and its cause.
            return Err(
                match alien_deployment::deployment_headline_error_from_state(&current) {
                    Some(cause) => cause.context(failed),
                    None => AlienError::new(failed),
                },
            );
        }
        LoopOutcome::Neutral if loop_result.stop_reason == LoopStopReason::Handoff => {
            // Provisioning can still block after the handoff (for example on a
            // deployer secret that is not written yet), so do not report running.
            steps.complete(2, Some("Handed off to the manager".to_string()));
            steps.activate(3, Some("Waiting for the manager".to_string()));
            true
        }
        LoopOutcome::Neutral => {
            steps.fail(2, Some(format!("{:?}", loop_result.final_status)));
            return Err(AlienError::new(ErrorData::DeploymentFailed {
                message: format!(
                    "deployment loop ended without resolution (stop_reason: {:?}, status: {:?})",
                    loop_result.stop_reason, loop_result.final_status
                ),
            }));
        }
    };

    if handed_off {
        // Setup only gets the deployment to the handoff. Report what the manager
        // makes of it: running, failed, or blocked on the deployer.
        steps.println(&dim_label(
            "Setup complete. Waiting for the manager to provision the deployment...",
        ));
        let deployment_id = tracked_deployment.deployment_id.clone();
        let activation = wait_for_handed_off_deployment(
            || async {
                let observed = observe_deployment(&manager_client, &deployment_id).await?;
                if let Some(stack_state) = &observed.stack_state {
                    steps.sync_deployment_resources(&stack_state.resources, observed.status);
                }
                Ok(observed)
            },
            HANDOFF_POLL_INTERVAL,
            HANDOFF_TIMEOUT,
            |observed| {
                if matches!(
                    observed.status,
                    DeploymentStatus::WaitingForSecrets | DeploymentStatus::WaitingForMachines
                ) {
                    steps.println(&format!(
                        "{} {}",
                        dim_label("Blocked:"),
                        observed
                            .error_message
                            .as_deref()
                            .unwrap_or(describe_waiting_status(&observed.status))
                    ));
                }
            },
        )
        .await;
        if let Err(error) = activation {
            steps.fail(3, Some(error.message.clone()));
            return Err(error);
        }
        steps.complete(3, Some("Running".to_string()));
    }

    drop(steps);
    println!("{}", success_line("Deployment is running."));
    if let Some(note) = boundary_note.as_deref() {
        println!("{}", dim_label(note));
    }
    println!(
        "{} {} ({})",
        dim_label("Deployment"),
        resolved_args.name,
        tracked_deployment.deployment_id
    );
    println!(
        "{} {}",
        dim_label("Next"),
        command(&format!(
            "alien deployments get {}",
            tracked_deployment.deployment_id
        ))
    );

    Ok(())
}

/// How often `alien deploy` polls the deployment after handing it to the manager.
const HANDOFF_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
/// How long `alien deploy` waits for the manager after the handoff. A deployment
/// waiting for a deployer secret stays blocked until someone writes it.
const HANDOFF_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// A deployment's status and headline error, as observed after the handoff.
#[derive(Debug, Clone)]
struct ObservedDeployment {
    status: DeploymentStatus,
    error_message: Option<String>,
    stack_state: Option<alien_core::StackState>,
}

async fn observe_deployment(
    manager_client: &alien_manager_api::Client,
    deployment_id: &str,
) -> Result<ObservedDeployment> {
    let deployment = manager_client
        .get_deployment()
        .id(deployment_id)
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!("Failed to read deployment '{deployment_id}' after setup"),
        })?
        .into_inner();
    let status = serde_json::from_value(serde_json::Value::String(deployment.status.clone()))
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!("Unknown deployment status: {}", deployment.status),
        })?;
    let error_message = deployment
        .error
        .map(serde_json::from_value::<AlienError>)
        .transpose()
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!("Failed to decode the error of deployment '{deployment_id}'"),
        })?
        .map(|error| error.message);
    let stack_state = deployment
        .stack_state
        .map(serde_json::from_value)
        .transpose()
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!("Failed to decode the resource state of deployment '{deployment_id}'"),
        })?;
    Ok(ObservedDeployment {
        status,
        error_message,
        stack_state,
    })
}

/// Wait until the manager reports a handed-off deployment running.
///
/// A failed or deleted deployment, or the timeout, is an error, so `alien deploy`
/// never exits successfully for a deployment that is not running. `on_change`
/// sees each newly observed status and error, for example to say what a blocked
/// deployment needs from the deployer.
async fn wait_for_handed_off_deployment<F, Fut>(
    mut observe: F,
    interval: std::time::Duration,
    timeout: std::time::Duration,
    mut on_change: impl FnMut(&ObservedDeployment),
) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<ObservedDeployment>>,
{
    let started = tokio::time::Instant::now();
    let mut last: Option<(DeploymentStatus, Option<String>)> = None;
    loop {
        let observed = observe().await?;
        let key = (observed.status, observed.error_message.clone());
        if last.as_ref() != Some(&key) {
            on_change(&observed);
            last = Some(key);
        }

        if observed.status == DeploymentStatus::Running {
            return Ok(());
        }
        if observed.status.is_failed()
            || matches!(
                observed.status,
                DeploymentStatus::DeletePending
                    | DeploymentStatus::Deleting
                    | DeploymentStatus::Deleted
                    | DeploymentStatus::TeardownRequired
                    | DeploymentStatus::Error
            )
        {
            let phase = describe_failed_status(&observed.status);
            return Err(AlienError::new(ErrorData::DeploymentFailed {
                message: match observed.error_message {
                    Some(cause) => format!("{phase} failed ({:?}): {cause}", observed.status),
                    None => format!("{phase} failed ({:?})", observed.status),
                },
            }));
        }
        if started.elapsed() >= timeout {
            let state = match observed.error_message {
                Some(cause) => format!("{:?}: {cause}", observed.status),
                None => format!("{:?}", observed.status),
            };
            return Err(AlienError::new(ErrorData::DeploymentFailed {
                message: format!(
                    "the deployment is still not running after {}s ({state})",
                    timeout.as_secs()
                ),
            }));
        }
        tokio::time::sleep(interval).await;
    }
}

fn describe_waiting_status(status: &DeploymentStatus) -> &'static str {
    match status {
        DeploymentStatus::WaitingForSecrets => "waiting for deployer secrets",
        DeploymentStatus::WaitingForMachines => "waiting for machines to join",
        _ => "waiting",
    }
}

/// Validate a deployment file without constructing an authenticated execution context.
///
/// This is deliberately separate from [`deploy_task`]: callers of `--validate-only`
/// must not need manager credentials, a platform session, or network access merely to
/// parse and validate a local file.
pub fn validate_deploy_config(args: &DeployArgs) -> Result<()> {
    let mut args = args.clone();
    args.resolve_token_file()?;
    #[cfg(not(feature = "platform"))]
    if args.channel != "production" {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: "This manager doesn't support release channels: every release goes to every deployment.".to_string(),
        }));
    }

    resolve_deploy_args(&args)?;
    println!("Deployment config is valid.");
    Ok(())
}

fn describe_failed_status(status: &alien_deployment::DeploymentStatus) -> &'static str {
    match status {
        alien_deployment::DeploymentStatus::PreflightsFailed => "preflights",
        alien_deployment::DeploymentStatus::InitialSetupFailed => "initial setup",
        alien_deployment::DeploymentStatus::ProvisioningFailed => "provisioning",
        alien_deployment::DeploymentStatus::UpdateFailed => "update",
        alien_deployment::DeploymentStatus::DeleteFailed => "deletion",
        alien_deployment::DeploymentStatus::TeardownFailed => "setup teardown",
        alien_deployment::DeploymentStatus::RefreshFailed => "refresh",
        _ => "deployment",
    }
}

async fn deploy_local_dev_task(args: ResolvedDeployArgs, port: u16) -> Result<()> {
    if args.platform != "local" {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "platform".to_string(),
            message: "alien dev deploy only supports --platform local".to_string(),
        }));
    }

    println!(
        "{}",
        contextual_heading("Creating local deployment", &args.name, &[])
    );

    let steps = FixedSteps::new(&["Prepare deployment", "Wait for deployment"]);
    steps.activate(0, Some(args.name.clone()));
    let deployment_id =
        create_initial_deployment(&args.name, port, None, args.input_values.clone()).await?;
    steps.complete(0, Some(format!("{} ({})", args.name, deployment_id)));

    steps.activate(1, Some(format!("{} ({})", args.name, "queued")));
    let snapshot = wait_for_dev_deployment_ready_with_progress(port, &args.name, None, |status| {
        steps.activate(
            1,
            Some(format!(
                "{} ({})",
                args.name,
                crate::ui::format_deployment_status(status).to_ascii_lowercase()
            )),
        );
    })
    .await?;
    steps.complete(1, Some(format!("{} ready", args.name)));
    drop(steps);

    println!("{}", success_line("Deployment ready."));
    println!(
        "{} {} ({})",
        dim_label("Deployment"),
        snapshot.deployment_name,
        snapshot.deployment_id
    );
    let live_state = fetch_dev_deployment_live_state(port, &snapshot.deployment_name).await?;
    let stack_state = live_state
        .as_ref()
        .and_then(|state| state.stack_state.as_ref());
    if snapshot.resources.is_empty() && stack_state.is_none() {
        println!("{}", dim_label("No resources were reported yet."));
    } else {
        println!("{}", dim_label("Resources"));
        let mut resource_names = std::collections::BTreeSet::new();
        resource_names.extend(snapshot.resources.keys().cloned());
        if let Some(stack_state) = stack_state {
            resource_names.extend(stack_state.resources.keys().cloned());
        }

        for name in resource_names {
            let public_resource = snapshot.resources.get(&name);
            let stack_resource = stack_state.and_then(|state| state.resources.get(&name));
            let rendered_value =
                format_local_dev_resource_value(&name, public_resource, stack_resource);
            let resource_type = public_resource
                .and_then(|resource| resource.resource_type.as_ref().map(|value| value.as_str()))
                .or_else(|| stack_resource.map(|resource| resource.resource_type.as_str()));
            println!(
                "  - {}{}{}",
                name,
                resource_type
                    .map(|resource_type| format!(" ({resource_type})"))
                    .unwrap_or_default(),
                format!(": {}", rendered_value)
            );
        }
    }
    println!(
        "{} inspect it with {}",
        dim_label("Next"),
        command(&format!(
            "alien dev deployments get {}",
            snapshot.deployment_name
        ))
    );

    Ok(())
}

fn format_local_dev_resource_value(
    name: &str,
    public_resource: Option<&alien_core::DevResourceInfo>,
    stack_resource: Option<&alien_core::StackResourceState>,
) -> String {
    if let Some(public_resource) = public_resource {
        if is_local_private_url(&public_resource.url) {
            if name == "worker"
                || public_resource
                    .resource_type
                    .as_deref()
                    .is_some_and(|resource_type| resource_type.eq_ignore_ascii_case("worker"))
            {
                return "running (private)".to_string();
            }
            if public_resource
                .resource_type
                .as_deref()
                .is_some_and(|resource_type| resource_type.eq_ignore_ascii_case("storage"))
            {
                return "local filesystem".to_string();
            }
        }
        return public_resource.url.clone();
    }

    let Some(stack_resource) = stack_resource else {
        return "running".to_string();
    };

    match stack_resource.status {
        alien_core::ResourceStatus::Running
            if stack_resource.resource_type.eq_ignore_ascii_case("storage") =>
        {
            "local filesystem".to_string()
        }
        alien_core::ResourceStatus::Running => "running (private)".to_string(),
        _ => crate::ui::format_resource_status(stack_resource.status)
            .to_ascii_lowercase()
            .replace(' ', "-"),
    }
}

fn is_local_private_url(url: &str) -> bool {
    url.starts_with("http://localhost:")
        || url.starts_with("https://localhost:")
        || url.starts_with("http://127.0.0.1:")
        || url.starts_with("https://127.0.0.1:")
}

/// Loads a release's stack from the manager with the deployment token.
async fn load_release(
    manager_ctx: &crate::execution_context::ManagerContext,
    deployment_token: &str,
    release_id: &str,
    platform: Platform,
) -> Result<alien_core::ReleaseInfo> {
    let url = format!("{}/v1/releases/{}", manager_ctx.manager_url, release_id);
    let response = manager_ctx
        .http_client
        .get(&url)
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {deployment_token}"),
        )
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!("loading release '{release_id}'"),
            url: Some(url.clone()),
        })?;
    let response =
        response
            .error_for_status()
            .into_alien_error()
            .context(ErrorData::ApiRequestFailed {
                message: format!("loading release '{release_id}'"),
                url: Some(url),
            })?;
    let release_json = response
        .json::<serde_json::Value>()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!("Failed to decode release '{release_id}'"),
        })?;
    target_release_from_json(release_id, platform, release_json)
}

/// Loads the target and installed releases a run starts from. The target is
/// the desired release. Every run also needs the installed release: it
/// reconciles state with the manager at every step, and without the installed
/// release that would clear it. A failed refresh has no update in flight, so
/// the deployment has no desired release; its setup retry applies the
/// installed release again.
async fn load_run_releases<L, LF>(
    desired_release_id: Option<&str>,
    current_release_id: Option<&str>,
    setup_update: bool,
    load: L,
) -> Result<(
    Option<alien_core::ReleaseInfo>,
    Option<alien_core::ReleaseInfo>,
)>
where
    L: Fn(String) -> LF,
    LF: std::future::Future<Output = Result<alien_core::ReleaseInfo>>,
{
    let target = match desired_release_id {
        Some(release_id) => Some(load(release_id.to_string()).await?),
        None => None,
    };
    // Every run reports the installed release with its state. A run that left it out would
    // clear the deployment's installed release when it reported a failed update, and a
    // later `alien deploy` could no longer tell that an installed deployment needs a setup
    // update rather than a runtime run.
    let installed = match current_release_id {
        Some(release_id) => Some(load(release_id.to_string()).await?),
        None => None,
    };
    let target = if setup_update {
        target.or_else(|| installed.clone())
    } else {
        target
    };
    Ok((target, installed))
}

fn target_release_from_json(
    release_id: &str,
    platform: Platform,
    release_json: serde_json::Value,
) -> Result<alien_core::ReleaseInfo> {
    let stack_json = release_json
        .get("stack")
        .and_then(|stacks| stacks.get(platform.as_str()))
        .cloned()
        .ok_or_else(|| {
            AlienError::new(ErrorData::ConfigurationError {
                message: format!(
                    "Target release '{release_id}' does not contain a stack for {platform}"
                ),
            })
        })?;
    let stack = serde_json::from_value(stack_json)
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!("Target release '{release_id}' contains an invalid {platform} stack"),
        })?;

    Ok(alien_core::ReleaseInfo {
        release_id: Some(release_id.to_string()),
        version: None,
        description: None,
        stack,
        signed: None,
        signer_lists: Vec::new(),
    })
}

/// The deployment's active update, as far as taking a lock is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveUpdate {
    /// Queued or applying: a runtime lock picks it up.
    Pending,
    /// Blocked until setup runs again.
    WaitingForSetup,
}

impl ActiveUpdate {
    fn from_status(status: DeploymentUpdateOperationStatus) -> Option<Self> {
        match status {
            DeploymentUpdateOperationStatus::Queued | DeploymentUpdateOperationStatus::Applying => {
                Some(Self::Pending)
            }
            DeploymentUpdateOperationStatus::Blocked => Some(Self::WaitingForSetup),
            DeploymentUpdateOperationStatus::Succeeded
            | DeploymentUpdateOperationStatus::Failed
            | DeploymentUpdateOperationStatus::Superseded => None,
        }
    }
}

/// How `alien deploy` continues an existing deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExistingDeploymentPlan {
    /// Setup has not handed the deployment off yet; its deployment token runs setup.
    InitialSetup,
    /// Pending work the deployment token's runtime lock picks up.
    Runtime,
    /// Installed deployment whose update waits for setup, or whose last update
    /// or refresh failed. Running setup again needs setup authority for the
    /// deployment group; `retry` first moves the failed operation back to ready.
    SetupUpdate { retry: bool },
    /// Running with nothing pending.
    NothingToDo,
    /// An update waits for setup while the deployment is in a status the
    /// setup lock does not accept; the manager has to move it first.
    WaitForManager,
}

impl ExistingDeploymentPlan {
    /// What the deployment is waiting for, for a person.
    fn setup_reason(self, status: &DeploymentStatus) -> String {
        match self {
            Self::SetupUpdate { retry: true } => {
                format!("had its last {} fail", describe_failed_status(status))
            }
            _ => "has an update waiting for setup".to_string(),
        }
    }
}

/// What a setup update does to data, in the engine's words, or `None` when it removes none.
///
/// Setup applies PREPARED stacks, so the comparison is the engine's: the installed side is the
/// prepared stack the deployment recorded (generated resources included) and the target side is
/// the release stack after the same mutations. Comparing raw release stacks would miss generated
/// frozen resources, such as the secrets vault that goes with the last Worker. Without the
/// recorded prepared stack or state, or if preparing fails, the raw release stacks are compared.
async fn setup_update_data_warning(
    installed_prepared: Option<&alien_core::Stack>,
    installed_release: &alien_core::Stack,
    target_release: &alien_core::Stack,
    stack_state: Option<&alien_core::StackState>,
    config: &alien_core::DeploymentConfig,
) -> Option<String> {
    let installed = installed_prepared.unwrap_or(installed_release);
    let prepared_target = match (installed_prepared, stack_state) {
        (Some(_), Some(state)) => {
            match alien_preflights::runner::PreflightRunner::new()
                .apply_mutations(target_release.clone(), state, config)
                .await
            {
                Ok(prepared) => Some(prepared),
                Err(error) => {
                    tracing::warn!(error = %error, "could not prepare the target to check what the setup update removes; comparing the release stacks");
                    None
                }
            }
        }
        _ => None,
    };
    let installed = if prepared_target.is_some() {
        installed
    } else {
        installed_release
    };
    let target = prepared_target.as_ref().unwrap_or(target_release);
    let changes = alien_preflights::compatibility::frozen_data_changes(installed, target);
    if changes.is_empty() {
        return None;
    }
    Some(
        alien_preflights::compatibility::data_warning_text(&changes)
            .trim_end()
            .to_string(),
    )
}

#[derive(Debug, PartialEq, Eq)]
enum DataLossDecision {
    /// `--yes`: run it; the warning was printed.
    Proceed,
    /// No prompt is possible and no `--yes`: refuse.
    Refuse,
    /// Ask, default no.
    Ask,
}

fn data_loss_decision(yes: bool, machine_mode: bool) -> DataLossDecision {
    if yes {
        DataLossDecision::Proceed
    } else if machine_mode {
        DataLossDecision::Refuse
    } else {
        DataLossDecision::Ask
    }
}

/// Decides how to continue an existing deployment. `active_update` comes from
/// the platform; a standalone manager has no blocked updates, so a running
/// deployment there has nothing pending.
fn existing_deployment_plan(
    status: &DeploymentStatus,
    active_update: Option<ActiveUpdate>,
    platform_mode: bool,
    has_installed_release: bool,
    direct_setup: bool,
    setup_drift: bool,
) -> ExistingDeploymentPlan {
    // Setup can fail after a release is installed. Status alone cannot grant
    // the deployment token authority to resume setup on that installation.
    if platform_mode && has_installed_release {
        match status {
            DeploymentStatus::InitialSetup => {
                return ExistingDeploymentPlan::SetupUpdate { retry: false };
            }
            DeploymentStatus::InitialSetupFailed => {
                return ExistingDeploymentPlan::SetupUpdate { retry: true };
            }
            _ => {}
        }
    }
    // A setup update this CLI ran on a direct setup that stopped part way leaves an installed
    // deployment in an initial-setup status. It has no target release, so a first install would
    // fail with "Target release required" and strand it: re-run the setup update.
    if !platform_mode
        && direct_setup
        && has_installed_release
        && matches!(
            status,
            DeploymentStatus::InitialSetup | DeploymentStatus::InitialSetupFailed
        )
    {
        return ExistingDeploymentPlan::SetupUpdate { retry: true };
    }
    if matches!(
        status,
        DeploymentStatus::Pending
            | DeploymentStatus::PreflightsFailed
            | DeploymentStatus::InitialSetup
            | DeploymentStatus::InitialSetupFailed
    ) {
        return ExistingDeploymentPlan::InitialSetup;
    }
    // A deployment this CLI set up directly has no setup package and no platform to grant setup
    // authority: running `alien deploy` again is its setup update. A runtime run would repeat
    // the refusal that asked for setup, so a failed installed deployment re-runs setup instead.
    if !platform_mode
        && direct_setup
        && has_installed_release
        && matches!(
            status,
            DeploymentStatus::UpdateFailed
                | DeploymentStatus::RefreshFailed
                | DeploymentStatus::ProvisioningFailed
        )
    {
        return ExistingDeploymentPlan::SetupUpdate { retry: true };
    }
    if platform_mode {
        if matches!(
            status,
            DeploymentStatus::UpdateFailed | DeploymentStatus::RefreshFailed
        ) {
            return ExistingDeploymentPlan::SetupUpdate { retry: true };
        }
        if active_update == Some(ActiveUpdate::WaitingForSetup) {
            // The setup lock takes an installed deployment only while it
            // runs or after a failed provisioning, update or refresh.
            return if matches!(
                status,
                DeploymentStatus::Running | DeploymentStatus::ProvisioningFailed
            ) {
                ExistingDeploymentPlan::SetupUpdate { retry: false }
            } else {
                ExistingDeploymentPlan::WaitForManager
            };
        }
    }
    if *status == DeploymentStatus::Running && active_update.is_none() {
        // Setup is behind what a setup run would install. A standalone manager drives the
        // hand-off to `provisioning` itself; the platform opens an operation first.
        // Only a direct setup may be updated by this CLI. An install whose template engine owns
        // the resources keeps its setup authority: the reasons are reported, never acted on.
        if setup_drift && has_installed_release && direct_setup {
            return ExistingDeploymentPlan::SetupUpdate { retry: false };
        }
        return ExistingDeploymentPlan::NothingToDo;
    }
    ExistingDeploymentPlan::Runtime
}

/// The AWS account, region and signing pin the permissions boundary is rendered with. `None`
/// when the target is not AWS or the settings cannot be read: the boundary's content is then
/// not compared (its presence still is).
fn aws_boundary_inputs(
    client_config: &alien_core::ClientConfig,
    stack_settings: Option<&serde_json::Value>,
) -> Option<alien_infra::AwsBoundaryInputs> {
    let aws = client_config.aws_config()?;
    let settings: alien_core::StackSettings =
        serde_json::from_value(stack_settings?.clone()).ok()?;
    Some(alien_infra::AwsBoundaryInputs {
        account_id: aws.account_id.clone(),
        region: aws.region.clone(),
        signing_protected: settings.signing.is_some(),
    })
}

/// What a setup run would still change on an installed deployment, from its recorded state alone.
fn installed_setup_drift(
    metadata: Option<&alien_core::RuntimeMetadata>,
    stack_state: Option<&alien_core::StackState>,
    platform: Platform,
    boundary_inputs: Option<alien_infra::AwsBoundaryInputs>,
) -> Result<Vec<alien_core::SetupDriftReason>> {
    let (Some(metadata), Some(stack_state)) = (metadata, stack_state) else {
        return Ok(Vec::new());
    };
    // Without the installed stack there is nothing to compare against; say nothing.
    let Some(installed_stack) = metadata.prepared_stack.as_ref() else {
        return Ok(Vec::new());
    };
    alien_infra::setup_drift(
        installed_stack,
        stack_state,
        platform,
        metadata.initial_setup_authority,
        boundary_inputs.as_ref(),
    )
    .into_alien_error()
    .context(ErrorData::ConfigurationError {
        message: "Failed to check whether the deployment's setup is behind".to_string(),
    })
}

/// Names the hand-added policies on roles that this setup update puts under the permissions
/// boundary, read with the credentials the setup run already uses. `None` when there are none.
/// A denied read is said in one line and never blocks the update.
async fn hand_added_policy_note(
    aws: &alien_aws_clients::AwsClientConfig,
    stack: &alien_core::Stack,
    state: &alien_core::StackState,
) -> Option<String> {
    let credentials = match alien_aws_clients::AwsCredentialProvider::from_config(aws.clone()).await
    {
        Ok(credentials) => credentials,
        Err(error) => {
            return Some(format!(
                "Could not check the service-account roles for hand-added policies: {error}"
            ))
        }
    };
    let iam = alien_aws_clients::iam::IamClient::new(reqwest::Client::new(), credentials);
    match alien_infra::hand_added_policies_under_new_boundary(&iam, stack, state).await {
        Err(reason) => Some(format!(
            "Could not check the service-account roles for hand-added policies ({reason}); continuing."
        )),
        Ok(found) if found.is_empty() => None,
        Ok(found) => {
            let mut roles: Vec<(String, Vec<String>)> = Vec::new();
            for item in found {
                match roles.iter_mut().find(|(role, _)| *role == item.role) {
                    Some((_, policies)) => policies.push(item.policy),
                    None => roles.push((item.role, vec![item.policy])),
                }
            }
            let list = roles
                .iter()
                .map(|(role, policies)| format!("{role}: {}", policies.join(", ")))
                .collect::<Vec<_>>()
                .join("; ");
            Some(format!(
                "These roles get a permissions boundary. Hand-added policies on them will stop granting anything outside it: {list}"
            ))
        }
    }
}

/// One line per reason.
fn describe_setup_drift(reasons: &[alien_core::SetupDriftReason]) -> String {
    reasons
        .iter()
        .map(|reason| format!("  - {}", reason.summary()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Why a deployment with nothing to do is current.
fn setup_current_note(direct_setup: bool) -> String {
    if direct_setup {
        "Setup is current: the recorded management permissions match this CLI and no flow log is recorded as missing. Changes made by hand in the cloud account are not checked."
            .to_string()
    } else {
        "Setup is current as far as this CLI can tell: no denied grant is recorded.".to_string()
    }
}

/// Denials a resource recorded earlier with the grants already current: the grant exists, so
/// setup would change nothing, and the next update of that resource asks again.
fn earlier_denials_note(stack_state: Option<&alien_core::StackState>) -> Vec<String> {
    let Some(stack_state) = stack_state else {
        return Vec::new();
    };
    alien_infra::recorded_denials(stack_state)
        .into_iter()
        .map(|reason| {
            format!(
                "{} It will be retried on the next update.",
                reason.summary()
            )
        })
        .collect()
}

/// Asks the platform to open a setup-update operation for the installed release, so a setup run
/// on a running deployment hands off to an operation the manager completes.
async fn open_setup_update_operation(
    base_url: &str,
    setup_token: &str,
    deployment_id: &str,
) -> Result<()> {
    let url = api_url(
        base_url,
        &format!(
            "/v1/deployments/{}/setup-update",
            urlencoding::encode(deployment_id)
        ),
        None,
    )?;
    let response = create_platform_http_client(setup_token)?
        .post(url)
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!("opening a setup update for deployment {deployment_id}"),
            url: None,
        })?;
    if response.status() == reqwest::StatusCode::CONFLICT {
        let body = response.text().await.unwrap_or_default();
        if setup_update_busy(&body) {
            return Err(AlienError::new(ErrorData::ConfigurationError {
                message: setup_update_busy_message(&body),
            }));
        }
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: format!("Failed to open the setup update (HTTP 409): {body}"),
        }));
    }
    parse_api_response::<serde_json::Value>(response, "Failed to open the setup update").await?;
    Ok(())
}

const SETUP_UPDATE_BUSY_MESSAGE: &str =
    "Another update is in the way; run `alien deploy` again when it finishes.";

/// The platform's own explanation of what blocks the setup update (a failed update says to
/// retry or fix it), else a generic line.
fn setup_update_busy_message(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("message")
                .and_then(|m| m.as_str().map(str::to_owned))
        })
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| SETUP_UPDATE_BUSY_MESSAGE.to_string())
}

/// True when the platform refused to open a setup update because another update is active.
fn setup_update_busy(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("code")
                .and_then(|code| code.as_str().map(str::to_owned))
        })
        .is_some_and(|code| code == "SETUP_UPDATE_BUSY")
}

/// A platform user session able to mint a first-party deployment group
/// session: its HTTP client and workspace query.
struct LoginSession {
    client: reqwest::Client,
    workspace: Option<String>,
}

/// Returns a token with setup authority for the deployment group: the group
/// token passed with `--token`, else a first-party session minted from the
/// user's login. The deployment token never has it; it keeps configuring the
/// runtime.
async fn setup_authority_token<L, LF>(
    supplied_group_token: Option<&str>,
    login: L,
    base_url: &str,
    deployment_group_id: &str,
    deployment_name: &str,
    reason: &str,
) -> Result<String>
where
    L: FnOnce() -> LF,
    LF: std::future::Future<Output = Result<LoginSession>>,
{
    if let Some(token) = supplied_group_token {
        return Ok(token.to_string());
    }
    let login = login().await.map_err(|error| {
        if error.code == "LOGIN_REQUIRED" {
            AlienError::new(ErrorData::DeploymentSetupAuthorityRequired {
                deployment: deployment_name.to_string(),
                reason: reason.to_string(),
            })
        } else {
            error
        }
    })?;
    let session = create_first_party_deployment_session(
        &login.client,
        base_url,
        login.workspace.as_deref(),
        deployment_group_id,
    )
    .await?;
    Ok(session.token)
}

fn validate_existing_public_subdomain(requested: &str, existing: Option<&str>) -> Result<()> {
    if existing == Some(requested) {
        return Ok(());
    }
    Err(AlienError::new(ErrorData::ValidationError {
        field: "public-subdomain".to_string(),
        message: match existing {
            Some(existing) => format!(
                "This deployment already uses public subdomain '{existing}'. It cannot be changed by alien deploy; retry with --public-subdomain {existing} or omit the flag."
            ),
            None => "This deployment has no public subdomain. Omit --public-subdomain when resuming it; alien deploy cannot change an existing deployment's routing.".to_string(),
        },
    }))
}

/// The deployment's group and active update, read from the platform with the
/// deployment token.
async fn platform_deployment_progress(
    base_url: &str,
    deployment_token: &str,
    deployment_id: &str,
) -> Result<(String, Option<ActiveUpdate>)> {
    let deployment = create_platform_client(deployment_token, base_url)?
        .get_deployment()
        .id(deployment_id)
        .send()
        .await
        .into_sdk_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!("reading deployment {deployment_id}"),
            url: None,
        })?
        .into_inner();
    let active_update = deployment
        .update_state
        .as_ref()
        .and_then(|update_state| update_state.active.0.as_ref())
        .and_then(|operation| ActiveUpdate::from_status(operation.status));
    Ok((deployment.deployment_group_id.to_string(), active_update))
}

/// A status rejection can mean the manager completed between our read and
/// acquisition. Confirm convergence from one authoritative snapshot. Other
/// rejection reasons and transport errors must retain their original failure.
async fn completed_after_acquisition_miss(
    error: &AlienError,
    base_url: &str,
    deployment_token: &str,
    deployment_id: &str,
) -> Result<bool> {
    let Some(error) = std::iter::successors(Some(error), |error| error.source.as_deref())
        .find(|error| error.code == "DEPLOYMENT_ACQUIRE_UNAVAILABLE")
    else {
        return Ok(false);
    };
    let reason = error
        .context
        .as_ref()
        .and_then(|context| context["reason"].as_str());
    if !matches!(reason, Some("statusMismatch" | "acquireModeMismatch")) {
        return Ok(false);
    }
    let deployment = create_platform_client(deployment_token, base_url)?
        .get_deployment()
        .id(deployment_id)
        .send()
        .await
        .into_sdk_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!(
                "checking whether deployment {deployment_id} completed during acquisition"
            ),
            url: None,
        })?
        .into_inner();
    Ok(
        deployment.status == alien_platform_api::types::DeploymentDetailResponseStatus::Running
            && deployment.current_release_id.is_some()
            && deployment.desired_release_id.is_none()
            && deployment
                .update_state
                .as_ref()
                .is_some_and(|state| state.active.0.is_none() && state.next.0.is_none()),
    )
}

/// Preparation owns no cloud progress; only a successful result enters setup.
#[bon::builder]
async fn prepare_setup_update_with_lease<'a>(
    current: &'a DeploymentState,
    config: &'a alien_core::DeploymentConfig,
    client_config: &'a ClientConfig,
    lock_client: &'a alien_manager_api::Client,
    deployment_id: &'a str,
    session: &'a str,
    execution_claim: Option<&'a alien_deployment::manager_api_transport::ExecutionClaim>,
) -> Result<DeploymentState> {
    let mut prepared = current.clone();
    if let Err(error) = prepare_setup_update(&mut prepared, config, client_config).await {
        let finalized =
            release_deployment(lock_client, deployment_id, session, execution_claim).await;
        return combine_operation_and_finalization(Err::<DeploymentState, _>(error), finalized)
            .context(ErrorData::GenericError {
                message: "setup update failed".to_string(),
            });
    }
    Ok(prepared)
}

/// Prepares an installed deployment for a setup run: the target release's
/// setup-owned (frozen) resources become the prepared stack, failed frozen
/// resources are retried, and the deployment re-enters initial setup, which
/// hands it back to the manager once setup is applied.
async fn prepare_setup_update(
    current: &mut DeploymentState,
    config: &alien_core::DeploymentConfig,
    client_config: &ClientConfig,
) -> Result<()> {
    if !matches!(
        current.status,
        DeploymentStatus::Running
            | DeploymentStatus::UpdatePending
            | DeploymentStatus::UpdateFailed
            | DeploymentStatus::RefreshFailed
            | DeploymentStatus::ProvisioningFailed
    ) {
        return Ok(());
    }
    let target_stack = current
        .target_release
        .as_ref()
        .map(|release| release.stack.clone())
        .ok_or_else(|| {
            AlienError::new(ErrorData::ConfigurationError {
                message: "A setup update requires the deployment's desired release".to_string(),
            })
        })?;
    let stack_state = current.stack_state.as_mut().ok_or_else(|| {
        AlienError::new(ErrorData::ConfigurationError {
            message: "A setup update requires the deployment's stack state".to_string(),
        })
    })?;
    let existing_metadata = current.runtime_metadata.as_ref().ok_or_else(|| {
        AlienError::new(ErrorData::ConfigurationError {
            message: "An installed deployment has no prepared setup metadata".to_string(),
        })
    })?;
    let runtime_metadata = alien_deployment::prepare_direct_setup_update(
        target_stack,
        stack_state,
        config,
        client_config,
        existing_metadata,
    )
    .await
    .context(ErrorData::ConfigurationError {
        message: "Failed to prepare the setup update".to_string(),
    })?;
    alien_deployment::retry_failed_setup_resources(stack_state, &runtime_metadata, config)
        .context(ErrorData::ConfigurationError {
            message: "Failed to retry failed setup-owned resources".to_string(),
        })?;
    current.runtime_metadata = Some(runtime_metadata);
    current.status = DeploymentStatus::InitialSetup;
    Ok(())
}

/// Save an override and any eligible compute correction in one write. Validate
/// compute first so an override-only early return cannot discard that request.
fn resume_override_patch(
    saved: &alien_core::StackSettings,
    requested_compute: Option<&ComputeSettings>,
    overrides: &[String],
    status: &DeploymentStatus,
    has_installed_release: bool,
) -> Result<serde_json::Value> {
    let mut patch = serde_json::json!({ "quotaWarningOverrides": overrides });
    if let Some(requested) = requested_compute {
        if saved.compute.as_ref() != Some(requested) {
            validate_resume_compute(&ResumeCompute {
                status,
                has_installed_release,
                platform_mode: true,
                current: saved.compute.as_ref(),
                requested: Some(requested),
            })?;
            patch["compute"] = serde_json::json!(requested);
        }
    }
    Ok(patch)
}

/// What `alien deploy` knows about compute when it resumes a deployment.
struct ResumeCompute<'a> {
    status: &'a DeploymentStatus,
    has_installed_release: bool,
    platform_mode: bool,
    current: Option<&'a ComputeSettings>,
    requested: Option<&'a ComputeSettings>,
}

fn validate_resume_compute(resume: &ResumeCompute<'_>) -> Result<()> {
    let never_installed =
        *resume.status == DeploymentStatus::PreflightsFailed && !resume.has_installed_release;
    if !(resume.platform_mode && never_installed) {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "compute".to_string(),
            message: format!(
                "Compute settings cannot be changed while resuming a deployment that is {status:?}. Retry with the deployment's current compute settings, or change compute with the deployment's compute update or setup flow.",
                status = resume.status
            ),
        }));
    }

    Ok(())
}

/// Applies requested compute to a resumed deployment, or refuses it.
///
/// A resume must never drop requested compute silently. A deployment whose
/// preflights failed before anything was installed can still take new
/// compute: the platform saves it on the deployment's next apply, and the
/// retry runs preflights against it. Anything installed keeps its compute
/// until a compute update or setup changes it. Returns the compute to run
/// with when it changed.
async fn reconcile_resume_compute(
    resume: ResumeCompute<'_>,
    base_url: &str,
    deployment_token: &str,
    deployment_id: &str,
) -> Result<Option<ComputeSettings>> {
    let Some(requested) = resume.requested else {
        return Ok(None);
    };
    if resume.current == Some(requested) {
        return Ok(None);
    }
    validate_resume_compute(&resume)?;

    let url = api_url(
        base_url,
        &format!(
            "/v1/deployments/{}/compute",
            urlencoding::encode(deployment_id)
        ),
        None,
    )?;
    let response = create_platform_http_client(deployment_token)?
        .patch(url)
        .json(&serde_json::json!({ "compute": requested }))
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!("saving compute settings for deployment {deployment_id}"),
            url: None,
        })?;
    parse_api_response::<serde_json::Value>(
        response,
        "Failed to save the corrected compute settings before retrying preflights",
    )
    .await?;
    info!("Saved corrected compute settings for deployment {deployment_id}");
    Ok(Some(requested.clone()))
}

/// Moves a failed deployment's operation back to ready so setup can take it.
async fn request_deployment_retry(
    base_url: &str,
    setup_token: &str,
    deployment_id: &str,
) -> Result<()> {
    create_platform_client(setup_token, base_url)?
        .retry_deployment()
        .id(deployment_id)
        .send()
        .await
        .into_sdk_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!("requesting a retry of deployment {deployment_id}"),
            url: None,
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_later_flag_wins_for_the_same_input() {
        let values = collect_raw_input_values(
            None,
            &["region=eu".to_string(), "token=plain-now".to_string()],
            &[
                "api_key=s3cret".to_string(),
                "token=s3cret-later".to_string(),
            ],
        )
        .expect("inputs parse");
        assert_eq!(values["region"], serde_json::json!("eu"));
        assert_eq!(values["api_key"], serde_json::json!("s3cret"));
        assert_eq!(values["token"], serde_json::json!("s3cret-later"));
    }

    #[test]
    fn machines_join_token_response_preserves_capacity_requirements() {
        let response = serde_json::from_value(serde_json::json!({
            "joinToken": "hj_secret",
            "controlPlaneUrl": "https://horizon.example.com",
            "clusterId": "cluster-123",
            "capacityGroups": {"general": {
                "cpu": "500m", "memoryBytes": 1024, "ephemeralStorageBytes": 2048,
                "dataDisk": {"sizeBytes": 4096}
            }}
        }))
        .expect("response should parse");
        let token = normalize_machines_join_token_response(response).expect("wrap token");
        let payload = URL_SAFE_NO_PAD
            .decode(token.trim_start_matches("aj1_"))
            .expect("decode token");
        let payload: serde_json::Value = serde_json::from_slice(&payload).expect("parse token");
        assert_eq!(payload["capacityGroups"]["general"]["cpu"], "500m");
        assert_eq!(
            payload["capacityGroups"]["general"]["dataDisk"]["sizeBytes"],
            4096
        );
    }

    use super::*;
    use httpmock::{
        Method::{GET, POST},
        MockServer,
    };
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time::{timeout, Duration};

    #[test]
    fn quota_warning_overrides_validate_and_survive_both_creation_contracts() {
        let args = DeployArgs::try_parse_from([
            "deploy",
            "--name",
            "test",
            "--platform",
            "aws",
            "--quota-warning-override",
            "L-1216C47A",
            "--quota-warning-override",
            "L-F678F1CE",
        ])
        .unwrap();
        let resolved = resolve_deploy_args(&args).unwrap();
        let wire = deployment_stack_settings_json(&resolved, &args).unwrap();
        assert_eq!(
            wire["quotaWarningOverrides"],
            serde_json::json!(["L-1216C47A", "L-F678F1CE"])
        );
        let sdk: alien_platform_api::types::NewDeploymentRequestStackSettings =
            serde_json::from_value(wire).unwrap();
        let core: alien_core::StackSettings =
            serde_json::from_value(serde_json::to_value(sdk).unwrap()).unwrap();
        assert_eq!(core.quota_warning_overrides, args.quota_warning_overrides);
        let clear = DeployArgs::try_parse_from([
            "deploy",
            "--name",
            "test",
            "--platform",
            "aws",
            "--clear-quota-warning-overrides",
        ])
        .unwrap();
        let wire =
            deployment_stack_settings_json(&resolve_deploy_args(&clear).unwrap(), &clear).unwrap();
        assert_eq!(wire["quotaWarningOverrides"], serde_json::json!([]));
        let invalid = DeployArgs::try_parse_from([
            "deploy",
            "--name",
            "test",
            "--platform",
            "aws",
            "--quota-warning-override",
            "L-TYPO",
        ])
        .unwrap();
        assert!(resolve_deploy_args(&invalid).is_err());
        assert!(DeployArgs::try_parse_from([
            "deploy",
            "--clear-quota-warning-overrides",
            "--quota-warning-override",
            "L-1216C47A",
        ])
        .is_err());
    }

    fn acquisition_miss(reason: &str) -> AlienError {
        serde_json::from_value(serde_json::json!({
            "code": "DEPLOYMENT_ACQUIRE_UNAVAILABLE",
            "message": "The deployment cannot be acquired",
            "context": {"reason": reason},
            "retryable": false,
            "internal": false,
        }))
        .expect("wire acquisition error")
    }

    fn completed_deployment_response() -> serde_json::Value {
        serde_json::json!({
            "id": format!("dep_{}", "a".repeat(28)),
            "name": "test-deployment",
            "status": "running",
            "projectId": format!("prj_{}", "a".repeat(28)),
            "platform": "aws",
            "deploymentProtocolVersion": 1,
            "deploymentGroupId": format!("dg_{}", "a".repeat(28)),
            "purpose": "application",
            "stackSettings": {},
            "releaseChannel": "production",
            "retryRequested": false,
            "protected": false,
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z",
            "managerId": format!("mgr_{}", "a".repeat(28)),
            "workspaceId": format!("ws_{}", "a".repeat(24)),
            "currentReleaseId": format!("rel_{}", "a".repeat(28)),
            "desiredReleaseId": null,
            "updateState": {"active": null, "next": null, "latest": null},
        })
    }

    #[cfg(feature = "platform")]
    #[tokio::test]
    async fn hosted_override_command_saves_before_return_and_stops_on_refusal() {
        for (status, change_compute) in [
            ("running", false),
            ("running", true),
            ("preflights-failed", true),
        ] {
            let server = MockServer::start_async().await;
            let id = format!("dep_{}", "a".repeat(28));
            let project = format!("prj_{}", "a".repeat(24));
            let workspace = format!("ws_{}", "a".repeat(24));
            let whoami = server
                .mock_async(|when, then| {
                    when.method(GET).path("/v1/whoami");
                    then.status(200).json_body(serde_json::json!({
                        "kind": "serviceAccount", "id": "sa_test", "workspaceId": workspace,
                        "role": "deployment.manager",
                        "scope": {"type": "deployment", "deploymentId": id, "projectId": project},
                    }));
                })
                .await;
            let resolve = server
                .mock_async(|when, then| {
                    when.method(GET).path("/v1/resolve");
                    then.status(200).json_body(serde_json::json!({
                        "managerUrl": server.base_url(), "projectId": project,
                    }));
                })
                .await;
            let repo = server
                .mock_async(|when, then| {
                    when.method(GET)
                        .path(format!("/v1/artifact-registry/repositories/{project}"));
                    then.status(200)
                        .json_body(serde_json::json!({"name": "test-artifacts"}));
                })
                .await;
            let deployment = server
                .mock_async(|when, then| {
                    when.method(GET).path(format!("/v1/deployments/{id}"));
                    let mut body = completed_deployment_response();
                    body["platform"] = serde_json::json!("aws");
                    body["status"] = serde_json::json!(status);
                    body["stackSettings"] = serde_json::json!({"compute": compute("fixed", 1)});
                    if status == "preflights-failed" {
                        body["currentReleaseId"] = serde_json::Value::Null;
                    }
                    then.status(200).json_body(body);
                })
                .await;
            let mut expected = serde_json::json!({"quotaWarningOverrides": ["L-1216C47A"]});
            if change_compute {
                expected["compute"] = serde_json::json!(compute("fixed", 2));
            }
            let save = server
                .mock_async(|when, then| {
                    when.method(httpmock::Method::PATCH)
                        .path(format!("/v1/deployments/{id}/compute"))
                        .header("authorization", "Bearer test-override-token")
                        .json_body(expected);
                    if status == "preflights-failed" {
                        then.status(409).json_body(serde_json::json!({
                        "code": "DEPLOYMENT_NOT_READY_FOR_OPERATION", "message": "settings refused",
                    }));
                    } else {
                        then.status(200).json_body(
                            serde_json::json!({"outcome": "accepted", "operation": null}),
                        );
                    }
                })
                .await;
            let acquire = server
                .mock_async(|when, then| {
                    when.method(POST).path("/v1/sync/acquire");
                    then.status(500);
                })
                .await;
            let retry = server
                .mock_async(|when, then| {
                    when.method(POST)
                        .path(format!("/v1/deployments/{id}/retry"));
                    then.status(500);
                })
                .await;
            let name = format!("override-command-{}", Uuid::new_v4());
            let mut tracker = DeploymentTracker::new().unwrap();
            tracker
                .track(
                    name.clone(),
                    "test-override-token".into(),
                    ValidatedDeploymentInfo {
                        deployment_id: id,
                        workspace_id: workspace,
                        project_id: project,
                    },
                )
                .unwrap();
            let mut args = DeployArgs::try_parse_from([
                "deploy",
                "--name",
                &name,
                "--platform",
                "aws",
                "--quota-warning-override",
                "L-1216C47A",
            ])
            .unwrap();
            let config = tempfile::NamedTempFile::new().unwrap();
            if change_compute {
                std::fs::write(config.path(), "[compute.pools.general]\nmode = \"fixed\"\nmachines = 2\nmachine = \"t4g.small\"\n").unwrap();
                args.config = Some(config.path().to_path_buf());
            }
            let environment = HashMap::from([
                ("AWS_REGION".into(), "us-east-1".into()),
                ("AWS_ACCOUNT_ID".into(), "000000000000".into()),
                ("AWS_ACCESS_KEY_ID".into(), "test-access-key".into()),
                ("AWS_SECRET_ACCESS_KEY".into(), "test-secret-key".into()),
            ]);
            let result = timeout(
                Duration::from_secs(10),
                deploy_task_with_environment(
                    args,
                    ExecutionMode::Platform {
                        base_url: server.base_url(),
                        api_key: Some("test-override-token".into()),
                        no_browser: true,
                        workspace: None,
                        project: None,
                    },
                    &environment,
                ),
            )
            .await;
            tracker.remove_deployment(&name).unwrap();
            let result = result.expect("command must finish without provisioning");
            if status == "running" && !change_compute {
                result.expect("override save should finish");
                save.assert_async().await;
            } else {
                let error =
                    result.expect_err("compute validation or API refusal must stop command");
                if status == "running" {
                    assert_eq!(error.code, "VALIDATION_ERROR", "{error:?}");
                    save.assert_hits_async(0).await;
                } else {
                    assert!(error.message.contains("settings refused"), "{error:?}");
                    save.assert_async().await;
                }
            }
            whoami.assert_async().await;
            resolve.assert_async().await;
            repo.assert_async().await;
            deployment.assert_async().await;
            acquire.assert_hits_async(0).await;
            retry.assert_hits_async(0).await;
        }
    }

    #[tokio::test]
    async fn standalone_override_command_saves_clears_and_stops_on_refusal() {
        for (clear, response_status, change_compute, failed, same) in [
            (false, 204, false, false, false),
            (true, 204, false, false, false),
            (false, 409, false, false, false),
            (false, 403, false, false, false),
            (false, 404, false, false, false),
            (false, 204, true, false, false),
            (false, 204, false, true, false),
            (false, 409, false, true, false),
            (false, 204, false, false, true),
            (false, 204, false, true, true),
            (false, 204, true, false, true),
        ] {
            let server = httpmock::MockServer::start_async().await;
            let name = format!("standalone-override-{}", uuid::Uuid::new_v4());
            let id = "dep_demo";
            let mut body = completed_deployment_response();
            body["id"] = serde_json::json!(id);
            body["platform"] = serde_json::json!("aws");
            body["status"] = serde_json::json!(if failed {
                "preflights-failed"
            } else {
                "running"
            });
            if failed {
                body["currentReleaseId"] = serde_json::Value::Null;
                body["desiredReleaseId"] = serde_json::json!("rel_demo");
            }
            body["stackSettings"] = serde_json::json!({"compute": {
                "pools": {"general": {"mode": "fixed", "machines": 1, "machine": "t4g.small"}}
            }, "quotaWarningOverrides": if clear || same { vec!["L-1216C47A"] } else { vec![] }});
            let deployment = server
                .mock_async(|when, then| {
                    when.method(httpmock::Method::GET)
                        .path(format!("/v1/deployments/{id}"));
                    then.status(200).json_body(body);
                })
                .await;
            let overrides: Vec<&str> = if clear { vec![] } else { vec!["L-1216C47A"] };
            let save = server
                .mock_async(|when, then| {
                    when.method(httpmock::Method::PATCH)
                        .path(format!("/v1/deployments/{id}/quota-warning-overrides"))
                        .header("authorization", "Bearer test-override-token")
                        .json_body(serde_json::json!({"quotaWarningOverrides": overrides}));
                    if response_status == 204 {
                        then.status(204);
                    } else {
                        then.status(response_status).json_body(serde_json::json!({
                            "code": "QUOTA_OVERRIDES_NOT_SAVED", "message": "settings refused", "retryable": false, "internal": false
                        }));
                    }
                })
                .await;
            let acquire = server
                .mock_async(|when, then| {
                    when.method(httpmock::Method::POST).path("/v1/sync/acquire");
                    then.status(500);
                })
                .await;
            let retry = server
                .mock_async(|when, then| {
                    when.method(httpmock::Method::POST)
                        .path(format!("/v1/deployments/{id}/retry"));
                    then.status(409).json_body(serde_json::json!({
                        "code": "RETRY_REFUSED", "message": "retry refused after save", "retryable": false, "internal": false
                    }));
                })
                .await;
            let release = server
                .mock_async(|when, then| {
                    when.method(httpmock::Method::GET)
                        .path("/v1/releases/rel_demo");
                    then.status(200).json_body(
                        serde_json::json!({"stack": {"aws": {"id": "override", "resources": {}}}}),
                    );
                })
                .await;
            let mut argv = vec!["deploy", "--name", &name, "--platform", "aws"];
            if clear {
                argv.push("--clear-quota-warning-overrides");
            } else {
                argv.extend(["--quota-warning-override", "L-1216C47A"]);
            }
            let config = tempfile::NamedTempFile::new().unwrap();
            if change_compute {
                std::fs::write(config.path(), "[compute.pools.general]\nmode = \"fixed\"\nmachines = 2\nmachine = \"t4g.small\"\n").unwrap();
                argv.extend(["--config", config.path().to_str().unwrap()]);
            }
            let mut tracker = DeploymentTracker::new().unwrap();
            tracker
                .track(
                    name.clone(),
                    "test-override-token".into(),
                    ValidatedDeploymentInfo {
                        deployment_id: id.into(),
                        workspace_id: "default".into(),
                        project_id: "default".into(),
                    },
                )
                .unwrap();
            let environment = HashMap::from([
                ("AWS_REGION".into(), "us-east-1".into()),
                ("AWS_ACCOUNT_ID".into(), "000000000000".into()),
                ("AWS_ACCESS_KEY_ID".into(), "test-access-key".into()),
                ("AWS_SECRET_ACCESS_KEY".into(), "test-secret-key".into()),
            ]);
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                deploy_task_with_environment(
                    DeployArgs::try_parse_from(argv).unwrap(),
                    ExecutionMode::Standalone {
                        server_url: server.base_url(),
                        api_key: "test-override-token".into(),
                    },
                    &environment,
                ),
            )
            .await
            .expect("command finishes");
            tracker.remove_deployment(&name).unwrap();
            if same && !change_compute {
                if failed {
                    let error = result
                        .expect_err("explicit deploy retries even an unchanged saved override");
                    assert!(
                        error.to_string().contains("retry refused after save"),
                        "{error:?}"
                    );
                } else {
                    result.expect("same saved list succeeds without a write");
                }
                save.assert_hits_async(0).await;
            } else if change_compute {
                let error = result.expect_err("compute change must stop before save");
                assert_eq!(error.code, "VALIDATION_ERROR", "{error:?}");
                save.assert_hits_async(0).await;
            } else {
                if response_status == 204 && !failed {
                    result.expect("save or clear succeeds");
                } else {
                    let error = result.expect_err("refusal must stop command");
                    assert!(
                        error
                            .to_string()
                            .contains(if failed && response_status == 204 {
                                "retry refused after save"
                            } else {
                                "settings refused"
                            }),
                        "{error:?}"
                    );
                }
                save.assert_async().await;
            }
            deployment.assert_async().await;
            acquire.assert_hits_async(0).await;
            retry
                .assert_hits_async(usize::from(failed && response_status == 204))
                .await;
            release
                .assert_hits_async(usize::from(failed && response_status == 204))
                .await;
        }
    }

    #[tokio::test]
    async fn standalone_failed_resume_retries_before_acquiring_and_rejects_invalid_settings() {
        for invalid_settings in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let captured = requests.clone();
            let server = tokio::spawn(async move {
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut bytes = Vec::new();
                    let mut buffer = [0u8; 4096];
                    loop {
                        let size = stream.read(&mut buffer).await.unwrap();
                        assert!(size > 0);
                        bytes.extend_from_slice(&buffer[..size]);
                        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                            let header = String::from_utf8_lossy(&bytes[..end]);
                            let length = header
                                .lines()
                                .find_map(|line| {
                                    let (key, value) = line.split_once(':')?;
                                    key.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse::<usize>().unwrap())
                                })
                                .unwrap_or(0);
                            if bytes.len() >= end + 4 + length {
                                break;
                            }
                        }
                    }
                    let request = String::from_utf8(bytes).unwrap();
                    let path = request
                        .lines()
                        .next()
                        .unwrap()
                        .split_whitespace()
                        .nth(1)
                        .unwrap();
                    assert!(request
                        .to_ascii_lowercase()
                        .contains("authorization: bearer test-retry-token"));
                    captured.lock().unwrap().push(path.to_string());
                    let (status, body) = if path.ends_with("/retry") {
                        ("200 OK", serde_json::json!({"success": true}).to_string())
                    } else if path == "/v1/sync/acquire" {
                        assert!(
                            captured
                                .lock()
                                .unwrap()
                                .iter()
                                .any(|path| path.ends_with("/retry")),
                            "retry must precede acquire"
                        );
                        (
                            "409 Conflict",
                            serde_json::to_string(&acquisition_miss("statusMismatch")).unwrap(),
                        )
                    } else if path == "/v1/releases/rel_retry" {
                        ("200 OK", serde_json::json!({"stack": {"local": {"id": "retry", "resources": {}}}}).to_string())
                    } else {
                        assert_eq!(path, "/v1/deployments/dep_retry");
                        let mut deployment = completed_deployment_response();
                        deployment["id"] = serde_json::json!("dep_retry");
                        deployment["platform"] = serde_json::json!("local");
                        deployment["status"] = serde_json::json!("preflights-failed");
                        deployment["currentReleaseId"] = serde_json::Value::Null;
                        deployment["desiredReleaseId"] = serde_json::json!("rel_retry");
                        deployment["stackSettings"] =
                            serde_json::json!({"deploymentModel": "push"});
                        ("200 OK", deployment.to_string())
                    };
                    let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            });
            let name = format!("retry-regression-{}", Uuid::new_v4());
            let mut tracker = DeploymentTracker::new().unwrap();
            tracker
                .track(
                    name.clone(),
                    "test-retry-token".to_string(),
                    ValidatedDeploymentInfo {
                        deployment_id: "dep_retry".to_string(),
                        workspace_id: "default".to_string(),
                        project_id: "default".to_string(),
                    },
                )
                .unwrap();
            let mut args = vec!["deploy", "--name", name.as_str(), "--platform", "local"];
            if invalid_settings {
                args.extend(["--public-subdomain", "changed"]);
            }
            let result = timeout(
                Duration::from_secs(10),
                deploy_task_with_environment(
                    DeployArgs::try_parse_from(args).unwrap(),
                    ExecutionMode::Standalone {
                        server_url: base_url,
                        api_key: "test-retry-token".to_string(),
                    },
                    &HashMap::new(),
                ),
            )
            .await;
            tracker.remove_deployment(&name).unwrap();
            server.abort();
            let error = result
                .expect("resume should finish")
                .expect_err("injected refusal or invalid settings");
            let requests = requests.lock().unwrap();
            if invalid_settings {
                assert_eq!(error.code, "VALIDATION_ERROR");
                assert!(
                    requests.is_empty(),
                    "invalid resume settings must not send retry or acquire"
                );
            } else {
                assert_eq!(
                    error.code, "CONFIGURATION_ERROR",
                    "{error:?}; requests={requests:?}"
                );
                assert!(error.message.contains("setup deployment lock"), "{error:?}");
                assert_eq!(
                    requests.as_slice(),
                    [
                        "/v1/deployments/dep_retry",
                        "/v1/releases/rel_retry",
                        "/v1/deployments/dep_retry/retry",
                        "/v1/sync/acquire"
                    ]
                );
            }
        }
    }

    #[tokio::test]
    async fn acquisition_miss_confirms_completion_through_acquisition_helpers() {
        for (setup, structured_response) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let server = MockServer::start_async().await;
            let acquisition = server
                .mock_async(|when, then| {
                    when.method(POST).path("/v1/sync/acquire");
                    let reason = if setup {
                        "acquireModeMismatch"
                    } else {
                        "statusMismatch"
                    };
                    if structured_response {
                        then.status(200).json_body(serde_json::json!({
                            "deployments": [],
                            "notAcquired": [{
                                "deploymentId": "dep_aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                                "reason": reason,
                            }],
                        }));
                    } else {
                        then.status(409)
                            .json_body(serde_json::to_value(acquisition_miss(reason)).unwrap());
                    }
                })
                .await;
            let completion = server
                .mock_async(|when, then| {
                    when.method(GET)
                        .path("/v1/deployments/dep_aaaaaaaaaaaaaaaaaaaaaaaaaaaa");
                    then.status(200).json_body(completed_deployment_response());
                })
                .await;
            let client = alien_manager_api::Client::new(&server.base_url());
            let id = "dep_aaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            let error = if setup {
                acquire_setup_run_deployment(
                    &client,
                    id,
                    "test-session",
                    alien_core::DeploymentModel::Push,
                )
                .await
            } else {
                acquire_deployment_with_payload(
                    &client,
                    id,
                    "test-session",
                    alien_core::DeploymentModel::Push,
                )
                .await
            }
            .expect_err("manager rejects acquisition after completion");
            assert_eq!(
                error.code == "DEPLOYMENT_ACQUIRE_UNAVAILABLE",
                structured_response
            );
            assert!(
                completed_after_acquisition_miss(&error, &server.base_url(), "test-token", id)
                    .await
                    .unwrap(),
                "setup={setup}, structured_response={structured_response}: {error:?}"
            );
            acquisition.assert_hits_async(1).await;
            completion.assert_hits_async(1).await;
        }
    }

    #[tokio::test]
    async fn acquisition_miss_confirms_completion_without_hiding_pending_work() {
        let operation = serde_json::json!({
            "id": format!("duop_{}", "a".repeat(28)),
            "status": "queued",
            "reasons": [],
            "targetReleaseId": format!("rel_{}", "b".repeat(28)),
            "changedKeys": [],
            "requestedAt": "2026-01-01T00:00:00Z",
        });
        let mut cases = vec![("completed", completed_deployment_response(), true)];
        for status in ["updating", "update-failed", "deleted"] {
            let mut body = completed_deployment_response();
            body["status"] = serde_json::json!(status);
            cases.push((status, body, false));
        }
        for field in ["active", "next"] {
            let mut body = completed_deployment_response();
            body["updateState"][field] = operation.clone();
            cases.push((field, body, false));
        }
        let mut desired = completed_deployment_response();
        desired["desiredReleaseId"] = serde_json::json!(format!("rel_{}", "b".repeat(28)));
        cases.push(("desired release", desired, false));
        let mut uninstalled = completed_deployment_response();
        uninstalled["currentReleaseId"] = serde_json::Value::Null;
        cases.push(("uninstalled", uninstalled, false));
        let mut incomplete = completed_deployment_response();
        incomplete.as_object_mut().unwrap().remove("updateState");
        cases.push(("old response without update state", incomplete, false));
        for reason in ["statusMismatch", "acquireModeMismatch"] {
            for (label, body, expected) in &cases {
                let server = MockServer::start_async().await;
                let response = server
                    .mock_async(|when, then| {
                        when.method(GET)
                            .path("/v1/deployments/dep_aaaaaaaaaaaaaaaaaaaaaaaaaaaa");
                        then.status(200).json_body(body.clone());
                    })
                    .await;
                let completed = completed_after_acquisition_miss(
                    &acquisition_miss(reason),
                    &server.base_url(),
                    "test-token",
                    "dep_aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                )
                .await
                .expect("authoritative completion read");
                assert_eq!(completed, *expected, "{reason}: {label}");
                response.assert_hits_async(1).await;
            }
        }
    }

    #[tokio::test]
    async fn acquisition_miss_preserves_other_rejections_and_transport_errors() {
        let server = MockServer::start_async().await;
        let response = server
            .mock_async(|when, then| {
                when.method(GET);
                then.status(200).json_body(completed_deployment_response());
            })
            .await;
        for reason in ["notFound", "platformMismatch", "contended", "deferred"] {
            assert!(!completed_after_acquisition_miss(
                &acquisition_miss(reason),
                &server.base_url(),
                "test-token",
                "dep_aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            )
            .await
            .unwrap());
        }
        let mut transport = acquisition_miss("statusMismatch");
        transport.code = "HTTP_RESPONSE_ERROR".to_string();
        assert!(!completed_after_acquisition_miss(
            &transport,
            &server.base_url(),
            "test-token",
            "dep_aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .await
        .unwrap());
        response.assert_hits_async(0).await;
    }

    #[tokio::test]
    async fn acquisition_miss_requires_a_successful_completion_read() {
        let server = MockServer::start_async().await;
        let response = server
            .mock_async(|when, then| {
                when.method(GET);
                then.status(503);
            })
            .await;
        completed_after_acquisition_miss(
            &acquisition_miss("statusMismatch"),
            &server.base_url(),
            "test-token",
            "dep_aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .await
        .expect_err("failed read cannot establish successful deployment");
        response.assert_hits_async(1).await;
    }

    #[test]
    fn an_existing_public_subdomain_can_be_repeated_but_not_changed() {
        validate_existing_public_subdomain("release", Some("release")).unwrap();
        let changed = validate_existing_public_subdomain("other", Some("release")).unwrap_err();
        assert_eq!(changed.code, "VALIDATION_ERROR");
        assert!(changed.message.contains("--public-subdomain release"));
        let absent = validate_existing_public_subdomain("release", None).unwrap_err();
        assert!(absent.message.contains("Omit --public-subdomain"));
    }

    #[test]
    fn token_file_uses_the_existing_token_path_and_trims_whitespace() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("token");
        std::fs::write(&path, "  ax_test\n").expect("write token fixture");
        let mut args =
            DeployArgs::try_parse_from(["deploy", "--token-file", path.to_str().expect("path")])
                .expect("file argument");
        args.resolve_token_file().expect("read token");
        assert_eq!(args.token.as_deref(), Some("ax_test"));

        let mut inline = DeployArgs::try_parse_from(["deploy", "--token", "ax_inline"])
            .expect("inline argument");
        inline
            .resolve_token_file()
            .expect("inline token remains supported");
        assert_eq!(inline.token.as_deref(), Some("ax_inline"));
    }

    #[test]
    fn token_file_rejects_conflicting_authentication_selectors() {
        for selector in ["--token", "--deployment-group"] {
            let error = DeployArgs::try_parse_from([
                "deploy",
                "--token-file",
                "token.txt",
                selector,
                "value",
            ])
            .expect_err("conflicting selector");
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[tokio::test]
    async fn token_file_errors_fail_before_deployment_resolution() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("token");
        for contents in [None, Some(" \n\t")] {
            if let Some(contents) = contents {
                std::fs::write(&path, contents).expect("write empty fixture");
            }
            let args = DeployArgs::try_parse_from([
                "deploy",
                "--token-file",
                path.to_str().expect("path"),
            ])
            .expect("file argument");
            let error = deploy_task_with_environment(
                args,
                ExecutionMode::Standalone {
                    server_url: "http://127.0.0.1:1".to_string(),
                    api_key: "unused".to_string(),
                },
                &HashMap::new(),
            )
            .await
            .expect_err("file must fail before deployment resolution");
            assert_eq!(
                error.code,
                if contents.is_some() {
                    "VALIDATION_ERROR"
                } else {
                    "CONFIGURATION_ERROR"
                }
            );
            assert!(error.message.contains("token file") || error.message.contains("Token file"));
        }
    }

    /// A registered direct deployment whose update or refresh failed, for example with
    /// DEPLOYMENT_SETUP_REQUIRED, is re-run through setup by `alien deploy`; before, only a
    /// platform deployment was, so the runtime run repeated the refusal until destroy.
    #[test]
    fn a_failed_direct_deployment_without_a_platform_reruns_setup() {
        for status in [
            DeploymentStatus::UpdateFailed,
            DeploymentStatus::RefreshFailed,
            DeploymentStatus::ProvisioningFailed,
        ] {
            assert_eq!(
                existing_deployment_plan(&status, None, false, true, true, false),
                ExistingDeploymentPlan::SetupUpdate { retry: true },
                "{status:?}"
            );
            // Not a direct install, or nothing installed yet: unchanged.
            assert_eq!(
                existing_deployment_plan(&status, None, false, true, false, false),
                ExistingDeploymentPlan::Runtime,
                "{status:?}"
            );
            assert_ne!(
                existing_deployment_plan(&status, None, false, false, true, false),
                ExistingDeploymentPlan::SetupUpdate { retry: true },
                "{status:?}"
            );
        }
        assert_eq!(
            existing_deployment_plan(&DeploymentStatus::Running, None, false, true, true, false),
            ExistingDeploymentPlan::NothingToDo
        );
    }

    /// An install whose template engine owns the resources keeps its setup authority: drift on it
    /// is reported, and the plan never becomes a setup update (which would hand the resources
    /// to a direct setup).
    #[test]
    fn imported_deployment_with_setup_drift_is_never_offered_a_setup_update() {
        for platform_mode in [false, true] {
            assert_eq!(
                existing_deployment_plan(
                    &DeploymentStatus::Running,
                    None,
                    platform_mode,
                    true,
                    false,
                    true
                ),
                ExistingDeploymentPlan::NothingToDo,
                "platform_mode={platform_mode}"
            );
        }
    }

    #[test]
    fn a_busy_refusal_is_recognised_by_its_code_only() {
        assert!(setup_update_busy(
            r#"{"code":"SETUP_UPDATE_BUSY","message":"Another update is in progress."}"#
        ));
        assert!(!setup_update_busy(r#"{"code":"OTHER"}"#));
        assert!(!setup_update_busy("not json"));
    }

    #[test]
    fn a_busy_refusal_shows_the_platforms_explanation() {
        let body = r#"{"code":"SETUP_UPDATE_BUSY","message":"Another update is in the way. The last update failed (X); retry it or fix it first."}"#;
        assert!(setup_update_busy_message(body).contains("retry it or fix it first"));
        assert_eq!(
            setup_update_busy_message("not json"),
            SETUP_UPDATE_BUSY_MESSAGE
        );
    }

    /// A running deployment whose setup is behind is offered the setup update, on the platform
    /// and on a standalone manager; with nothing behind, "Nothing to do" stays. Anything that
    /// is not running, or has an update waiting, is unchanged by drift.
    #[test]
    fn a_running_deployment_with_setup_drift_is_offered_a_setup_update() {
        use ExistingDeploymentPlan::*;
        for platform_mode in [false, true] {
            assert_eq!(
                existing_deployment_plan(
                    &DeploymentStatus::Running,
                    None,
                    platform_mode,
                    true,
                    true,
                    true
                ),
                SetupUpdate { retry: false },
                "platform_mode={platform_mode}"
            );
            assert_eq!(
                existing_deployment_plan(
                    &DeploymentStatus::Running,
                    None,
                    platform_mode,
                    true,
                    true,
                    false
                ),
                NothingToDo,
                "platform_mode={platform_mode}"
            );
            // No installed release: nothing to run setup against.
            assert_eq!(
                existing_deployment_plan(
                    &DeploymentStatus::Running,
                    None,
                    platform_mode,
                    false,
                    true,
                    true
                ),
                NothingToDo
            );
        }
        // An update that waits for setup keeps its plan and is not re-opened.
        assert_eq!(
            existing_deployment_plan(
                &DeploymentStatus::Running,
                Some(ActiveUpdate::Pending),
                true,
                true,
                true,
                true
            ),
            Runtime
        );
    }

    #[test]
    fn a_direct_setup_update_that_stopped_part_way_is_retried_as_a_setup_update() {
        use ExistingDeploymentPlan::*;
        for status in [
            DeploymentStatus::InitialSetup,
            DeploymentStatus::InitialSetupFailed,
        ] {
            // Installed (has a release): setup update, not a first install without a target.
            assert_eq!(
                existing_deployment_plan(&status, None, false, true, true, false),
                SetupUpdate { retry: true },
                "{status:?}"
            );
            // Never installed: still a first install.
            assert_eq!(
                existing_deployment_plan(&status, None, false, false, true, false),
                InitialSetup,
                "{status:?}"
            );
        }
    }

    #[test]
    fn existing_deployment_plan_routes_each_state_to_the_lock_that_can_take_it() {
        use ExistingDeploymentPlan::*;

        for status in [
            DeploymentStatus::Pending,
            DeploymentStatus::PreflightsFailed,
            DeploymentStatus::InitialSetup,
            DeploymentStatus::InitialSetupFailed,
        ] {
            for platform_mode in [true, false] {
                assert_eq!(
                    existing_deployment_plan(&status, None, platform_mode, false, false, false),
                    InitialSetup,
                    "{status:?} is still in initial setup"
                );
            }
        }

        let cases = [
            // Platform: installed deployments.
            (DeploymentStatus::Running, None, true, NothingToDo),
            (
                DeploymentStatus::Running,
                Some(ActiveUpdate::Pending),
                true,
                Runtime,
            ),
            (
                DeploymentStatus::Running,
                Some(ActiveUpdate::WaitingForSetup),
                true,
                SetupUpdate { retry: false },
            ),
            (
                DeploymentStatus::UpdatePending,
                Some(ActiveUpdate::WaitingForSetup),
                true,
                WaitForManager,
            ),
            (
                DeploymentStatus::ProvisioningFailed,
                Some(ActiveUpdate::WaitingForSetup),
                true,
                SetupUpdate { retry: false },
            ),
            (
                DeploymentStatus::UpdatePending,
                Some(ActiveUpdate::Pending),
                true,
                Runtime,
            ),
            (
                DeploymentStatus::UpdateFailed,
                None,
                true,
                SetupUpdate { retry: true },
            ),
            (
                DeploymentStatus::RefreshFailed,
                None,
                true,
                SetupUpdate { retry: true },
            ),
            (DeploymentStatus::Provisioning, None, true, Runtime),
            (DeploymentStatus::WaitingForSecrets, None, true, Runtime),
            // A standalone manager has no blocked updates or setup authority.
            (DeploymentStatus::Running, None, false, NothingToDo),
            (DeploymentStatus::UpdateFailed, None, false, Runtime),
            (DeploymentStatus::UpdatePending, None, false, Runtime),
        ];
        for (status, active_update, platform_mode, expected) in cases {
            assert_eq!(
                existing_deployment_plan(&status, active_update, platform_mode, true, false, false),
                expected,
                "{status:?} with {active_update:?} (platform: {platform_mode})"
            );
        }
    }

    #[test]
    fn installed_setup_resume_uses_setup_authority_and_retries_failed_operations() {
        for active in [
            None,
            Some(ActiveUpdate::WaitingForSetup),
            Some(ActiveUpdate::Pending),
        ] {
            for (status, expected) in [
                (
                    DeploymentStatus::InitialSetup,
                    ExistingDeploymentPlan::SetupUpdate { retry: false },
                ),
                (
                    DeploymentStatus::InitialSetupFailed,
                    ExistingDeploymentPlan::SetupUpdate { retry: true },
                ),
            ] {
                assert_eq!(
                    existing_deployment_plan(&status, active, true, true, false, false),
                    expected
                );
                assert_eq!(
                    existing_deployment_plan(&status, active, true, false, false, false),
                    ExistingDeploymentPlan::InitialSetup
                );
                assert_eq!(
                    existing_deployment_plan(&status, active, false, true, false, false),
                    ExistingDeploymentPlan::InitialSetup
                );
            }
        }
    }

    #[test]
    fn only_queued_applying_and_blocked_updates_are_active() {
        assert_eq!(
            ActiveUpdate::from_status(DeploymentUpdateOperationStatus::Blocked),
            Some(ActiveUpdate::WaitingForSetup)
        );
        for status in [
            DeploymentUpdateOperationStatus::Queued,
            DeploymentUpdateOperationStatus::Applying,
        ] {
            assert_eq!(
                ActiveUpdate::from_status(status),
                Some(ActiveUpdate::Pending)
            );
        }
        for status in [
            DeploymentUpdateOperationStatus::Succeeded,
            DeploymentUpdateOperationStatus::Failed,
            DeploymentUpdateOperationStatus::Superseded,
        ] {
            assert_eq!(ActiveUpdate::from_status(status), None);
        }
    }

    /// A platform API that mints first-party sessions and records who asked.
    async fn first_party_session_api() -> (String, Arc<std::sync::Mutex<Vec<(String, String)>>>) {
        use axum::{extract::State, http::HeaderMap as AxumHeaders, routing::post, Json, Router};

        type Calls = Arc<std::sync::Mutex<Vec<(String, String)>>>;
        async fn mint(
            State(calls): State<Calls>,
            axum::extract::Path(group): axum::extract::Path<String>,
            headers: AxumHeaders,
        ) -> Json<serde_json::Value> {
            let authorization = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            calls.lock().unwrap().push((group, authorization));
            Json(serde_json::json!({ "token": "minted-group-session" }))
        }

        let calls: Calls = Arc::default();
        let app = Router::new()
            .route(
                "/v1/deployment-groups/{group}/first-party-session",
                post(mint),
            )
            .with_state(calls.clone());
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        (format!("http://{addr}"), calls)
    }

    #[tokio::test]
    async fn setup_authority_prefers_the_supplied_group_token() {
        let (base_url, calls) = first_party_session_api().await;

        let token = setup_authority_token(
            Some("group-token"),
            || async { panic!("a supplied group token must not need a login") },
            &base_url,
            "dg_1",
            "production",
            "has an update waiting for setup",
        )
        .await
        .expect("supplied token");

        assert_eq!(token, "group-token");
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn setup_authority_mints_a_group_session_from_the_login() {
        let (base_url, calls) = first_party_session_api().await;

        let token = setup_authority_token(
            None,
            || async {
                Ok(LoginSession {
                    client: crate::auth::client_with_header("Bearer user-session")?,
                    workspace: Some("acme".to_string()),
                })
            },
            &base_url,
            "dg_1",
            "production",
            "has an update waiting for setup",
        )
        .await
        .expect("session token");

        assert_eq!(token, "minted-group-session");
        assert_eq!(
            *calls.lock().unwrap(),
            vec![("dg_1".to_string(), "Bearer user-session".to_string())],
            "the session is minted for the deployment's group with the user's login"
        );
    }

    #[tokio::test]
    async fn setup_authority_without_login_or_token_names_both_ways_to_get_it() {
        let (base_url, calls) = first_party_session_api().await;

        let error = setup_authority_token(
            None,
            || async {
                Err(AlienError::new(ErrorData::LoginRequired {
                    reason: "no usable login session on this machine".to_string(),
                }))
            },
            &base_url,
            "dg_1",
            "production",
            "has an update waiting for setup",
        )
        .await
        .expect_err("no setup authority");

        assert_eq!(error.code, "DEPLOYMENT_SETUP_AUTHORITY_REQUIRED");
        assert!(error
            .message
            .contains("'production' has an update waiting for setup"));
        let hint = error.hint.as_deref().unwrap_or_default();
        assert!(
            hint.contains("alien login") && hint.contains("--token"),
            "{hint}"
        );
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn deployment_group_selector_is_available_without_a_token() {
        let args = DeployArgs::try_parse_from([
            "deploy",
            "--deployment-group",
            "customer_123",
            "--name",
            "production",
            "--platform",
            "aws",
        ])
        .expect("authenticated deployment-group selection should parse");

        assert_eq!(args.deployment_group.as_deref(), Some("customer_123"));
    }

    #[test]
    fn deployment_group_selector_cannot_override_token_scope() {
        DeployArgs::try_parse_from([
            "deploy",
            "--deployment-group",
            "customer_123",
            "--token",
            "ax_test",
            "--name",
            "production",
            "--platform",
            "aws",
        ])
        .expect_err("deployment-group selector and scoped token must conflict");
    }

    #[tokio::test]
    async fn invalid_provider_config_fails_before_any_deployment_api_request() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test API listener");
        let server_url = format!(
            "http://{}",
            listener.local_addr().expect("read listener address")
        );
        let args = DeployArgs::try_parse_from([
            "deploy",
            "--name",
            "must-not-be-created",
            "--platform",
            "azure",
            "--token",
            "deployment-token-must-not-be-sent",
        ])
        .expect("valid deploy arguments");

        let error = deploy_task_with_environment(
            args,
            ExecutionMode::Standalone {
                server_url,
                api_key: "deployment-token-must-not-be-sent".to_string(),
            },
            &HashMap::new(),
        )
        .await
        .expect_err("unsupported provider configuration must fail preflight");

        assert_eq!(error.code, "CONFIGURATION_ERROR");
        assert!(
            error.message.contains("Azure"),
            "unexpected provider error: {error:?}"
        );
        assert!(
            timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "provider preflight failure must not contact the deployment API"
        );
    }

    #[test]
    fn validate_only_requires_a_config_file() {
        DeployArgs::try_parse_from([
            "deploy",
            "--name",
            "production",
            "--platform",
            "aws",
            "--validate-only",
        ])
        .expect_err("validation must name the config being validated");
    }

    #[test]
    fn missing_relative_config_error_shows_resolved_path_rule() {
        let path = Path::new("definitely-missing/deployment.toml");
        let error = read_deploy_config(path).expect_err("missing config should fail");
        assert!(error.message.contains("current working directory"));
        assert!(error.message.contains("definitely-missing/deployment.toml"));
        assert!(error.message.contains(
            &std::env::current_dir()
                .expect("current directory")
                .display()
                .to_string()
        ));
    }

    fn frozen_stack_with<T: alien_core::ResourceDefinition + 'static>(
        resources: Vec<T>,
    ) -> alien_core::Stack {
        use alien_core::{Resource, ResourceEntry, ResourceLifecycle, Stack};
        let mut stack = Stack::new("app".to_string()).build();
        for resource in resources {
            stack.resources.insert(
                resource.id().to_string(),
                ResourceEntry {
                    config: Resource::new(resource),
                    lifecycle: ResourceLifecycle::Frozen,
                    dependencies: Vec::new(),
                    remote_access: false,
                    enabled_when: None,
                    description: None,
                    display_name: None,
                },
            );
        }
        stack
    }

    fn data_check_state_and_config() -> (alien_core::StackState, alien_core::DeploymentConfig) {
        let config = alien_core::DeploymentConfig::builder()
            .stack_settings(alien_core::StackSettings::default())
            .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                variables: vec![],
                hash: String::new(),
                created_at: String::new(),
            })
            .external_bindings(alien_core::ExternalBindings::default())
            .allow_frozen_changes(false)
            .build();
        (alien_core::StackState::new(Platform::Aws), config)
    }

    #[tokio::test]
    async fn a_setup_update_that_removes_data_warns_and_one_that_does_not_is_silent() {
        use alien_core::Postgres;
        let stack_with = |ids: &[&str]| {
            frozen_stack_with(
                ids.iter()
                    .map(|id| Postgres::new(id.to_string()).build())
                    .collect(),
            )
        };
        let (state, config) = data_check_state_and_config();
        let (db, renamed, grown) = (
            stack_with(&["db"]),
            stack_with(&["postgres"]),
            stack_with(&["db", "more"]),
        );
        let warning = setup_update_data_warning(Some(&db), &db, &renamed, Some(&state), &config)
            .await
            .unwrap();
        assert!(warning.starts_with("This update removes data resources:\n- Database 'db'"));
        assert!(warning.contains("'db' → 'postgres'"));
        assert_eq!(
            setup_update_data_warning(Some(&db), &db, &grown, Some(&state), &config).await,
            None
        );
    }

    /// Setup applies prepared stacks: a generated frozen vault that the installed deployment has
    /// and the target no longer needs (the last Worker went) is removed data the raw release
    /// stacks do not show.
    #[tokio::test]
    async fn a_generated_frozen_vault_that_the_target_drops_is_reported() {
        use alien_core::Vault;
        let (state, config) = data_check_state_and_config();
        let installed_release = frozen_stack_with::<Vault>(Vec::new());
        let installed_prepared = frozen_stack_with(vec![Vault::new("secrets".to_string()).build()]);
        let target_release = frozen_stack_with::<Vault>(Vec::new());
        let warning = setup_update_data_warning(
            Some(&installed_prepared),
            &installed_release,
            &target_release,
            Some(&state),
            &config,
        )
        .await
        .expect("the secrets vault is reported");
        assert!(warning.contains("Vault 'secrets'"), "{warning}");
        // Without the recorded prepared stack the raw release stacks are all there is.
        assert_eq!(
            setup_update_data_warning(
                None,
                &installed_release,
                &target_release,
                Some(&state),
                &config
            )
            .await,
            None
        );
    }

    /// An installed, monitored Kubernetes Worker keeps its generated secrets vault. With the
    /// deployment's own config (monitoring set) an unchanged target reports nothing; a config
    /// without monitoring would drop the vault and report it as removed.
    #[tokio::test]
    async fn an_unchanged_target_for_a_monitored_kubernetes_worker_reports_nothing() {
        use alien_core::{
            ManagementPermissions, PermissionProfile, PermissionsConfig, RemoteStackManagement,
            ResourceEntry, ResourceLifecycle, Stack, Worker, WorkerCode,
        };
        let worker = Worker::new("app-worker".to_string())
            .code(WorkerCode::Image {
                image: "app:latest".to_string(),
            })
            .permissions("app-profile".to_string())
            .build();
        let entry = |config: alien_core::Resource, lifecycle| ResourceEntry {
            config,
            lifecycle,
            dependencies: Vec::new(),
            remote_access: false,
            enabled_when: None,
            description: None,
            display_name: None,
        };
        let mut release = Stack::new("app".to_string()).build();
        release.resources.insert(
            "app-worker".to_string(),
            entry(alien_core::Resource::new(worker), ResourceLifecycle::Live),
        );
        release.resources.insert(
            "management".to_string(),
            entry(
                alien_core::Resource::new(
                    RemoteStackManagement::new("management".to_string()).build(),
                ),
                ResourceLifecycle::Frozen,
            ),
        );
        release.permissions = PermissionsConfig {
            profiles: [("app-profile".to_string(), PermissionProfile::new())].into(),
            management: ManagementPermissions::Auto,
        };
        let (_, mut config) = data_check_state_and_config();
        config.monitoring = Some(alien_core::OtlpConfig {
            logs_endpoint: "https://example.com/v1/logs".to_string(),
            logs_auth_header: "authorization=Bearer test".to_string(),
            metrics_endpoint: None,
            metrics_auth_header: None,
            resource_attributes: Default::default(),
        });
        let state = alien_core::StackState::new(Platform::Kubernetes);
        let installed_prepared = alien_preflights::runner::PreflightRunner::new()
            .apply_mutations(release.clone(), &state, &config)
            .await
            .expect("prepare the installed stack");
        assert!(
            installed_prepared.resources.contains_key("secrets"),
            "a monitored Kubernetes Worker is installed with the secrets vault"
        );
        assert_eq!(
            setup_update_data_warning(
                Some(&installed_prepared),
                &release,
                &release,
                Some(&state),
                &config
            )
            .await,
            None
        );
        // The stand-in config the check used to build has no monitoring: it drops the vault.
        let (_, unmonitored) = data_check_state_and_config();
        let wrong = setup_update_data_warning(
            Some(&installed_prepared),
            &release,
            &release,
            Some(&state),
            &unmonitored,
        )
        .await
        .expect("without monitoring the vault would be reported");
        assert!(wrong.contains("Vault 'secrets'"), "{wrong}");
    }

    #[test]
    fn a_data_removing_setup_update_asks_refuses_or_proceeds() {
        assert_eq!(data_loss_decision(false, false), DataLossDecision::Ask);
        assert_eq!(data_loss_decision(false, true), DataLossDecision::Refuse);
        assert_eq!(data_loss_decision(true, true), DataLossDecision::Proceed);
        assert_eq!(data_loss_decision(true, false), DataLossDecision::Proceed);
    }

    #[test]
    fn target_release_requires_a_stack_for_the_deployment_platform() {
        let error = target_release_from_json(
            "rel_test",
            Platform::Aws,
            serde_json::json!({ "stack": { "gcp": {} } }),
        )
        .expect_err("an AWS deployment must not continue without an AWS stack");

        assert_eq!(error.code, "CONFIGURATION_ERROR");
        assert!(error.message.contains("rel_test"));
        assert!(error.message.contains("aws"));
    }

    /// Runs `load_run_releases` with a loader that records each release id it
    /// is asked for and returns a release whose stack is named after it.
    async fn run_releases(
        desired: Option<&str>,
        installed: Option<&str>,
        setup_update: bool,
    ) -> (Option<String>, Option<String>, Vec<String>) {
        let loaded = std::sync::Mutex::new(Vec::new());
        let (target, current) =
            load_run_releases(desired, installed, setup_update, |release_id: String| {
                loaded
                    .lock()
                    .expect("loader log lock")
                    .push(release_id.clone());
                let release: Result<alien_core::ReleaseInfo> = Ok(alien_core::ReleaseInfo {
                    stack: alien_core::Stack::new(format!("stack-{release_id}")).build(),
                    release_id: Some(release_id),
                    version: None,
                    description: None,
                    signed: None,
                    signer_lists: Vec::new(),
                });
                async move { release }
            })
            .await
            .expect("releases load");
        for release in target.iter().chain(current.iter()) {
            let release_id = release.release_id.as_deref().expect("release id");
            assert_eq!(release.stack.id, format!("stack-{release_id}"));
        }
        let id = |release: Option<alien_core::ReleaseInfo>| release.and_then(|r| r.release_id);
        (
            id(target),
            id(current),
            loaded.into_inner().expect("loader log"),
        )
    }

    #[tokio::test]
    async fn refresh_retry_without_a_desired_release_reapplies_the_installed_release() {
        // A failed refresh has no update in flight, so the deployment carries
        // only its installed release.
        let (target, current, loaded) = run_releases(None, Some("rel_installed"), true).await;
        assert_eq!(target.as_deref(), Some("rel_installed"));
        assert_eq!(current.as_deref(), Some("rel_installed"));
        assert_eq!(loaded, ["rel_installed"]);
    }

    #[tokio::test]
    async fn setup_update_targets_the_desired_release_over_the_installed_one() {
        let (target, current, loaded) =
            run_releases(Some("rel_new"), Some("rel_installed"), true).await;
        assert_eq!(target.as_deref(), Some("rel_new"));
        assert_eq!(current.as_deref(), Some("rel_installed"));
        assert_eq!(loaded, ["rel_new", "rel_installed"]);
    }

    #[tokio::test]
    async fn runtime_runs_keep_the_installed_release_and_target_only_the_desired_one() {
        let (target, current, loaded) =
            run_releases(Some("rel_new"), Some("rel_installed"), false).await;
        assert_eq!(target.as_deref(), Some("rel_new"));
        assert_eq!(current.as_deref(), Some("rel_installed"));
        assert_eq!(loaded, ["rel_new", "rel_installed"]);

        // No desired release: a runtime run has no target, but still reports what is installed.
        let (target, current, loaded) = run_releases(None, Some("rel_installed"), false).await;
        assert_eq!((target, current.as_deref()), (None, Some("rel_installed")));
        assert_eq!(loaded, ["rel_installed"]);
    }

    fn compute(mode: &str, machines: u32) -> ComputeSettings {
        serde_json::from_value(serde_json::json!({
            "pools": {
                "general": if mode == "fixed" {
                    serde_json::json!({ "mode": "fixed", "machines": machines, "machine": "t4g.small" })
                } else {
                    serde_json::json!({ "mode": "autoscale", "min": 1, "max": machines, "machine": "t4g.small" })
                }
            }
        }))
        .expect("compute settings should parse")
    }

    #[test]
    fn override_save_keeps_compute_corrections_atomic_and_rejects_unsupported_changes() {
        let current = compute("fixed", 1);
        let requested = compute("autoscale", 2);
        let saved = alien_core::StackSettings {
            compute: Some(current.clone()),
            ..Default::default()
        };
        let overrides = vec!["L-1216C47A".to_string()];
        let patch = resume_override_patch(
            &saved,
            Some(&requested),
            &overrides,
            &DeploymentStatus::PreflightsFailed,
            false,
        )
        .unwrap();
        assert_eq!(
            patch,
            serde_json::json!({
                "compute": requested, "quotaWarningOverrides": overrides,
            })
        );
        for requested_compute in [None, Some(&current)] {
            let patch = resume_override_patch(
                &saved,
                requested_compute,
                &[],
                &DeploymentStatus::Running,
                true,
            )
            .unwrap();
            assert_eq!(patch, serde_json::json!({ "quotaWarningOverrides": [] }));
        }
        for (status, installed) in [
            (DeploymentStatus::Running, true),
            (DeploymentStatus::PreflightsFailed, true),
            (DeploymentStatus::InitialSetupFailed, false),
        ] {
            let error =
                resume_override_patch(&saved, Some(&requested), &overrides, &status, installed)
                    .expect_err("must reject compute before saving overrides");
            assert_eq!(error.code, "VALIDATION_ERROR");
            assert!(error.message.contains("cannot be changed while resuming"));
        }
    }

    #[tokio::test]
    async fn resuming_a_failed_preflight_saves_corrected_compute_before_retrying() {
        let server = MockServer::start_async().await;
        let current = compute("fixed", 1);
        let requested = compute("autoscale", 2);
        let saved = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PATCH)
                    .path("/v1/deployments/dep_retry/compute")
                    .header("authorization", "Bearer ax_dep_token")
                    .json_body(serde_json::json!({ "compute": requested }));
                then.status(200)
                    .json_body(serde_json::json!({ "outcome": "accepted", "operation": null }));
            })
            .await;

        let applied = reconcile_resume_compute(
            ResumeCompute {
                status: &DeploymentStatus::PreflightsFailed,
                has_installed_release: false,
                platform_mode: true,
                current: Some(&current),
                requested: Some(&requested),
            },
            &server.base_url(),
            "ax_dep_token",
            "dep_retry",
        )
        .await
        .expect("a never-installed deployment should accept corrected compute");

        assert_eq!(applied, Some(requested));
        saved.assert_async().await;
    }

    #[tokio::test]
    async fn resume_keeps_compute_of_anything_installed_or_already_matching() {
        let server = MockServer::start_async().await;
        let any_patch = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PATCH);
                then.status(200).json_body(serde_json::json!({}));
            })
            .await;
        let current = compute("fixed", 1);
        let requested = compute("autoscale", 2);

        let unchanged = reconcile_resume_compute(
            ResumeCompute {
                status: &DeploymentStatus::PreflightsFailed,
                has_installed_release: false,
                platform_mode: true,
                current: Some(&current),
                requested: Some(&current),
            },
            &server.base_url(),
            "ax_dep_token",
            "dep_retry",
        )
        .await
        .expect("matching compute needs no change");
        assert_eq!(unchanged, None);

        for (status, has_installed_release, platform_mode) in [
            (DeploymentStatus::ProvisioningFailed, false, true),
            (DeploymentStatus::InitialSetupFailed, false, true),
            (DeploymentStatus::PreflightsFailed, true, true),
            (DeploymentStatus::PreflightsFailed, false, false),
        ] {
            let error = reconcile_resume_compute(
                ResumeCompute {
                    status: &status,
                    has_installed_release,
                    platform_mode,
                    current: Some(&current),
                    requested: Some(&requested),
                },
                &server.base_url(),
                "ax_dep_token",
                "dep_retry",
            )
            .await
            .expect_err("installed or standalone deployments keep their compute");
            assert_eq!(error.code, "VALIDATION_ERROR", "{status:?}");
            assert!(
                error.message.contains("cannot be changed while resuming"),
                "{status:?}: {}",
                error.message
            );
        }
        any_patch.assert_hits_async(0).await;
    }

    #[tokio::test]
    async fn resume_surfaces_a_platform_refusal_to_change_compute() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(httpmock::Method::PATCH)
                    .path("/v1/deployments/dep_retry/compute");
                then.status(400).json_body(serde_json::json!({
                    "code": "DEPLOYMENT_NOT_READY_FOR_OPERATION",
                    "message": "Deployment is not ready for update-compute"
                }));
            })
            .await;

        let error = reconcile_resume_compute(
            ResumeCompute {
                status: &DeploymentStatus::PreflightsFailed,
                has_installed_release: false,
                platform_mode: true,
                current: None,
                requested: Some(&compute("fixed", 1)),
            },
            &server.base_url(),
            "ax_dep_token",
            "dep_retry",
        )
        .await
        .expect_err("a refused save must stop the resume");
        assert!(
            error.message.contains("DEPLOYMENT_NOT_READY_FOR_OPERATION"),
            "{}",
            error.message
        );
    }

    #[test]
    fn deployment_models_match_platform_delivery() {
        for platform in [
            Platform::Aws,
            Platform::Gcp,
            Platform::Azure,
            Platform::Machines,
            Platform::Test,
        ] {
            assert!(uses_push_deployment_model(platform));
        }

        assert!(!uses_push_deployment_model(Platform::Kubernetes));
        assert!(!uses_push_deployment_model(Platform::Local));
    }

    #[tokio::test]
    async fn new_deployment_creation_fails_closed_on_invalid_preparation() {
        for (status, body, should_create) in [
            (200, serde_json::json!({}), false),
            (
                403,
                serde_json::json!({"code":"FORBIDDEN", "message":"Not authorized"}),
                false,
            ),
            (
                503,
                serde_json::json!({"code":"UNAVAILABLE", "message":"Preparation unavailable"}),
                false,
            ),
            (
                200,
                serde_json::json!({
                    "platform":"aws", "stack":{"id":"test", "resources":{}},
                    "setup":{"target":"aws/us-east-2", "fingerprint":"test", "version":1}
                }),
                true,
            ),
        ] {
            let server = httpmock::MockServer::start_async().await;
            let preparation = server
                .mock_async(|when, then| {
                    when.method(httpmock::Method::POST)
                        .path("/v1/deployment-info/prepare-stack")
                        .header("authorization", "Bearer test-group-token")
                        // Preparation must check the Release of the channel the
                        // deployment will follow, not the default channel.
                        .json_body_partial(r#"{"setupItem":"bucket","releaseChannel":"preview"}"#);
                    then.status(status).json_body(body);
                })
                .await;
            let plan = server
                .mock_async(|when, then| {
                    when.method(httpmock::Method::POST)
                        .path("/v1/deployment-info/compute-plan")
                        .json_body_partial(r#"{"releaseChannel":"preview"}"#);
                    then.status(503)
                        .json_body(serde_json::json!({"message":"Planner unavailable"}));
                })
                .await;
            let create = server.mock_async(|when, then| {
                when.method(httpmock::Method::POST).path("/v1/deployments")
                    .json_body_partial(r#"{"setupItem":"bucket","releaseChannel":"preview"}"#);
                // The deliberately rejected creation proves validation let a valid
                // empty stack proceed without fabricating a deployment response.
                then.status(409).json_body(serde_json::json!({"code":"CONFLICT", "message":"Synthetic creation rejection"}));
            }).await;
            let resolved = ResolvedDeployArgs {
                name: "test".to_string(),
                platform: "aws".to_string(),
                platform_enum: Platform::Aws,
                setup_management: alien_core::SetupManagement::Manual,
                network_settings: None,
                compute_settings: None,
                domain_settings: None,
                input_values: HashMap::new(),
                public_subdomain: None,
            };
            let args = DeployArgs::try_parse_from([
                "deploy",
                "--name",
                "test",
                "--platform",
                "aws",
                // The documented name; the API calls this item `bucket`.
                "--setup-item",
                "storage",
                "--channel",
                "preview",
            ])
            .expect("deploy args");
            send_group_session_create(
                &server.base_url(),
                "test-group-token",
                &resolved,
                &args,
                "test-project",
            )
            .await
            .and_then(|answer| answer.map_err(|error| group_session_create_failed(&error)))
            .expect_err("preparation or synthetic creation must reject this request");
            create.assert_hits_async(usize::from(should_create)).await;
            preparation.assert_hits_async(1).await;
            plan.assert_hits_async(usize::from(status != 200)).await;
        }
    }

    #[test]
    fn deploy_config_accepts_and_serializes_compute_selection() {
        let config: DeployConfigFile = toml::from_str(
            r#"
name = "production"
platform = "aws"

[compute.pools.preview]
mode = "fixed"
machines = 1
machine = "m8i.2xlarge"
"#,
        )
        .expect("compute selection should be part of the public deploy config");
        validate_compute_settings(config.compute.as_ref()).expect("selection should be valid");

        let resolved = ResolvedDeployArgs {
            name: config.name.expect("name"),
            platform: config.platform.expect("platform"),
            platform_enum: Platform::Aws,
            setup_management: alien_core::SetupManagement::Manual,
            network_settings: None,
            compute_settings: config.compute,
            domain_settings: config.domains,
            input_values: HashMap::new(),
            public_subdomain: None,
        };
        let args =
            DeployArgs::try_parse_from(["deploy", "--name", "production", "--platform", "aws"])
                .expect("minimal deploy args should parse");
        let settings = deployment_stack_settings_json(&resolved, &args)
            .expect("compute settings should serialize");

        assert_eq!(
            settings["compute"]["pools"]["preview"],
            serde_json::json!({
                "mode": "fixed",
                "machines": 1,
                "machine": "m8i.2xlarge"
            })
        );
    }

    #[test]
    fn deploy_config_preserves_custom_domains_in_both_creation_payloads() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("deploy.toml");
        std::fs::write(
            &path,
            r#"
name = "staging"
platform = "aws"
[domains.customDomains.gateway]
domain = "api.example.com"
[domains.customDomains.gateway.certificate.aws]
certificateArn = "arn:aws:acm:us-west-2:123456789012:certificate/customer"
"#,
        )
        .expect("write config");
        let args = DeployArgs::try_parse_from(["deploy", "--config", path.to_str().expect("path")])
            .expect("parse deploy arguments");
        let resolved = resolve_deploy_args(&args).expect("resolve custom domain config");
        let settings =
            deployment_stack_settings_json(&resolved, &args).expect("group creation payload");
        let expected = serde_json::json!({ "customDomains": { "gateway": {
            "domain": "api.example.com",
            "certificate": { "aws": { "certificateArn": "arn:aws:acm:us-west-2:123456789012:certificate/customer" }}
        }}});
        assert_eq!(settings["domains"], expected);
        let sdk_settings: alien_platform_api::types::NewDeploymentRequestStackSettings =
            serde_json::from_value(settings)
                .expect("normal creation SDK accepts the same settings");
        assert_eq!(
            serde_json::to_value(sdk_settings).expect("SDK serialization")["domains"],
            expected
        );
    }

    #[test]
    fn invalid_compute_bounds_fail_before_deployment_creation() {
        let config: DeployConfigFile = toml::from_str(
            r#"
[compute.pools.workers]
mode = "autoscale"
min = 3
max = 1
"#,
        )
        .expect("compute syntax should parse");

        let error = validate_compute_settings(config.compute.as_ref())
            .expect_err("invalid bounds must fail locally");
        assert_eq!(error.code, "VALIDATION_ERROR");
        assert!(error.message.contains("minimum"));
    }

    #[tokio::test]
    async fn standalone_creation_forwards_resolved_inputs() {
        let server = httpmock::MockServer::start_async().await;
        let values = HashMap::from([
            ("plain".to_string(), serde_json::json!("configured-value")),
            (
                "secret".to_string(),
                serde_json::json!("synthetic-test-secret"),
            ),
            ("count".to_string(), serde_json::json!(3)),
            ("enabled".to_string(), serde_json::json!(false)),
            ("labels".to_string(), serde_json::json!(["one", "two"])),
        ]);
        let create = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path("/v1/deployments")
                    .header("authorization", "Bearer test-group-token")
                    .json_body_partial(serde_json::json!({"inputValues": values}).to_string());
                then.status(409)
                    .json_body(serde_json::json!({"message":"Synthetic creation rejection"}));
            })
            .await;
        let resolved = ResolvedDeployArgs {
            name: "test".to_string(),
            platform: "aws".to_string(),
            platform_enum: Platform::Aws,
            setup_management: alien_core::SetupManagement::Manual,
            network_settings: None,
            compute_settings: None,
            domain_settings: None,
            input_values: values,
            public_subdomain: None,
        };
        let args = DeployArgs::try_parse_from(["deploy", "--name", "test", "--platform", "aws"])
            .expect("valid standalone arguments");
        let error = create_standalone_deployment(
            "test-group-token",
            &server.base_url(),
            &resolved,
            &args,
            &serde_json::json!({}),
        )
        .await
        .expect_err("manager rejects the correctly formed request");
        assert!(error.to_string().contains("409"), "{error}");
        create.assert_hits_async(1).await;
    }

    fn standalone_resolved(input_values: HashMap<String, serde_json::Value>) -> ResolvedDeployArgs {
        ResolvedDeployArgs {
            name: "test".to_string(),
            platform: "aws".to_string(),
            platform_enum: Platform::Aws,
            setup_management: alien_core::SetupManagement::Manual,
            network_settings: None,
            compute_settings: None,
            domain_settings: None,
            input_values,
            public_subdomain: None,
        }
    }

    #[tokio::test]
    async fn standalone_creation_sends_no_answers_to_a_plain_http_manager() {
        let resolved = standalone_resolved(HashMap::from([(
            "secret".to_string(),
            serde_json::json!("canary-standalone-http"),
        )]));
        let args = DeployArgs::try_parse_from(["deploy", "--name", "test", "--platform", "aws"])
            .expect("valid standalone arguments");

        let error = create_standalone_deployment(
            "test-group-token",
            "http://manager.example.com",
            &resolved,
            &args,
            &serde_json::json!({}),
        )
        .await
        .expect_err("answers are not sent over plain http");

        assert!(error.to_string().contains("not safe"), "{error}");
        assert!(!error.to_string().contains("canary-standalone-http"));
    }

    #[tokio::test]
    async fn standalone_creation_does_not_follow_a_redirect_with_the_answers() {
        let elsewhere = httpmock::MockServer::start_async().await;
        let target = elsewhere
            .mock_async(|when, then| {
                when.any_request();
                then.status(200).json_body(serde_json::json!({}));
            })
            .await;
        let server = httpmock::MockServer::start_async().await;
        let first = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST).path("/v1/deployments");
                then.status(307)
                    .header("location", elsewhere.url("/v1/deployments"));
            })
            .await;
        let resolved = standalone_resolved(HashMap::from([(
            "secret".to_string(),
            serde_json::json!("canary-standalone-redirect"),
        )]));
        let args = DeployArgs::try_parse_from(["deploy", "--name", "test", "--platform", "aws"])
            .expect("valid standalone arguments");

        create_standalone_deployment(
            "test-group-token",
            &server.base_url(),
            &resolved,
            &args,
            &serde_json::json!({}),
        )
        .await
        .expect_err("a redirect is an error, not a second request");

        first.assert_hits_async(1).await;
        target.assert_hits_async(0).await;
    }

    /// A deploy config's data disk choice, including 0 for no disk, must reach
    /// the manager rather than being dropped by the typed client.
    #[tokio::test]
    async fn standalone_creation_sends_the_data_disk_choice() {
        let server = httpmock::MockServer::start_async().await;
        let create = server
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST)
                    .path("/v1/deployments")
                    .json_body_partial(
                        serde_json::json!({
                            "stackSettings": {"compute": {"pools": {"general": {"dataDiskGib": 0}}}}
                        })
                        .to_string(),
                    );
                then.status(409)
                    .json_body(serde_json::json!({"message":"Synthetic creation rejection"}));
            })
            .await;
        let resolved = ResolvedDeployArgs {
            name: "test".to_string(),
            platform: "machines".to_string(),
            platform_enum: Platform::Machines,
            setup_management: alien_core::SetupManagement::Manual,
            network_settings: None,
            compute_settings: None,
            domain_settings: None,
            input_values: HashMap::new(),
            public_subdomain: None,
        };
        let args =
            DeployArgs::try_parse_from(["deploy", "--name", "test", "--platform", "machines"])
                .expect("valid standalone arguments");
        let error = create_standalone_deployment(
            "test-group-token",
            &server.base_url(),
            &resolved,
            &args,
            &serde_json::json!({
                "compute": {"pools": {"general": {"mode": "fixed", "machines": 1, "dataDiskGib": 0}}}
            }),
        )
        .await
        .expect_err("manager rejects the request after receiving it");
        assert!(error.to_string().contains("409"), "{error}");
        create.assert_hits_async(1).await;
    }

    /// Creating a platform-managed deployment sends the data disk choice, so
    /// the deployment starts at the chosen size instead of the release default.
    #[test]
    fn platform_creation_sends_the_data_disk_choice() {
        let settings = typed_stack_settings::<alien_platform_api::types::NewDeploymentRequestStackSettings>(
            &serde_json::json!({
                "compute": {"pools": {"general": {"mode": "fixed", "machines": 1, "dataDiskGib": 0}}}
            }),
            "Platform API",
        )
        .expect("the typed request keeps the choice");
        let sent = serde_json::to_value(&settings).unwrap();
        assert_eq!(sent["compute"]["pools"]["general"]["dataDiskGib"], 0);
        assert_eq!(sent["compute"]["pools"]["general"]["machines"], 1);

        // Fields the client knows pass through unchanged.
        let settings = typed_stack_settings::<alien_platform_api::types::NewDeploymentRequestStackSettings>(
            &serde_json::json!({
                "compute": {"pools": {"general": {"mode": "fixed", "machines": 2, "machine": "m8i.large"}}}
            }),
            "Platform API",
        )
        .expect("known pool fields are kept");
        let sent = serde_json::to_value(&settings).unwrap();
        assert_eq!(sent["compute"]["pools"]["general"]["machines"], 2);
        assert_eq!(sent["compute"]["pools"]["general"]["machine"], "m8i.large");
    }

    #[test]
    fn raw_stack_input_values_accept_json_string_lists() {
        assert_eq!(
            parse_raw_stack_input_value(r#"["one.example","two.example"]"#),
            serde_json::json!(["one.example", "two.example"])
        );
        assert_eq!(
            parse_raw_stack_input_value("one.example,two.example"),
            serde_json::json!("one.example,two.example")
        );
        assert_eq!(
            parse_raw_stack_input_value("true"),
            serde_json::json!("true")
        );
    }

    #[test]
    fn resolved_stack_input_values_reach_platform_request_types() {
        let values = HashMap::from([
            ("domain".to_string(), serde_json::json!("mail.example")),
            (
                "domains".to_string(),
                serde_json::json!(["a.example", "b.example"]),
            ),
            ("enabled".to_string(), serde_json::json!(true)),
            ("replicas".to_string(), serde_json::json!(2)),
        ]);

        let converted = to_sdk_stack_input_values(&values).expect("valid inputs should convert");
        assert!(matches!(
            converted.get("domain"),
            Some(alien_platform_api::types::StackInputValueRequest::Variant0(value))
                if value == "mail.example"
        ));
        assert!(matches!(
            converted.get("domains"),
            Some(alien_platform_api::types::StackInputValueRequest::Variant3(values))
                if values == &["a.example".to_string(), "b.example".to_string()]
        ));
        assert!(matches!(
            converted.get("enabled"),
            Some(alien_platform_api::types::StackInputValueRequest::Variant2(
                true
            ))
        ));
        assert!(matches!(
            converted.get("replicas"),
            Some(alien_platform_api::types::StackInputValueRequest::Variant1(value))
                if (*value - 2.0).abs() < f64::EPSILON
        ));

        let invalid = HashMap::from([("nested".to_string(), serde_json::json!({ "x": 1 }))]);
        let error = to_sdk_stack_input_values(&invalid)
            .expect_err("object-valued stack inputs should be rejected");
        assert_eq!(error.code, "VALIDATION_ERROR");
    }

    #[test]
    fn first_party_creation_preserves_requested_release_channel() {
        let resolved_args = ResolvedDeployArgs {
            name: "preview".to_string(),
            platform: "aws".to_string(),
            platform_enum: Platform::Aws,
            setup_management: alien_core::SetupManagement::Manual,
            network_settings: None,
            compute_settings: None,
            domain_settings: None,
            input_values: HashMap::new(),
            public_subdomain: None,
        };
        let args = DeployArgs::try_parse_from([
            "deploy",
            "--name",
            "preview",
            "--platform",
            "aws",
            "--channel",
            "staging",
        ])
        .expect("deployment arguments should parse");

        let body = deployment_create_request_body(&resolved_args, &args, "proj_test")
            .expect("deployment request should serialize");
        assert_eq!(body["releaseChannel"], "staging");

        let input_body = first_party_inputs_request_body(
            "aws",
            &HashMap::from([("endpoint".to_string(), serde_json::json!("staging.example"))]),
            "staging",
        );
        assert_eq!(input_body["releaseChannel"], "staging");
    }

    #[tokio::test]
    async fn provisioning_always_uses_deployment_bearer_with_optional_workspace_routing() {
        for workspace in [None, Some("acme")] {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind manager test server");
            let address = listener.local_addr().expect("read manager test address");
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("accept manager request");
                let mut request = Vec::new();
                let mut buffer = [0_u8; 1024];
                loop {
                    let read = stream
                        .read(&mut buffer)
                        .await
                        .expect("read manager request");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let body = r#"{"id":"dep_test","name":"test","platform":"aws","status":"pending","deploymentGroupId":"dg_test","deploymentProtocolVersion":1,"projectId":"proj_test","workspaceId":"ws_test","retryRequested":false,"createdAt":"2026-09-17T00:00:00Z"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("write manager response");
                String::from_utf8(request).expect("manager request is HTTP text")
            });

            let http_client = deployment_manager_http_client("deployment-secret", workspace)
                .expect("manager client should build");
            let client = alien_manager_api::Client::new_with_client(
                &format!("http://{address}"),
                http_client,
            );
            client
                .get_deployment()
                .id("dep_test")
                .send()
                .await
                .expect("manager request should succeed");
            let request = server.await.expect("manager test server task");
            let request_lower = request.to_ascii_lowercase();

            assert!(request_lower.contains("authorization: bearer deployment-secret\r\n"));
            match workspace {
                Some(workspace) => {
                    assert!(request_lower.contains(&format!("x-alien-workspace: {workspace}\r\n")))
                }
                None => assert!(!request_lower.contains("x-alien-workspace:")),
            }
        }
    }

    fn scripted_observer(
        script: Vec<(DeploymentStatus, Option<&'static str>)>,
    ) -> impl FnMut() -> std::future::Ready<Result<ObservedDeployment>> {
        let mut script = script.into_iter();
        let mut last = None;
        move || {
            // Once the script runs out, the deployment stays in its last status.
            let (status, error) = script.next().or(last).expect("script is not empty");
            last = Some((status, error));
            std::future::ready(Ok(ObservedDeployment {
                status,
                error_message: error.map(str::to_string),
                stack_state: None,
            }))
        }
    }

    #[tokio::test]
    async fn handoff_wait_reports_a_blocked_deployment_once_and_succeeds_when_running() {
        let mut seen = Vec::new();
        wait_for_handed_off_deployment(
            scripted_observer(vec![
                (DeploymentStatus::Provisioning, None),
                (
                    DeploymentStatus::WaitingForSecrets,
                    Some("missing: API key"),
                ),
                (
                    DeploymentStatus::WaitingForSecrets,
                    Some("missing: API key"),
                ),
                (DeploymentStatus::Provisioning, None),
                (DeploymentStatus::Running, None),
            ]),
            Duration::from_millis(1),
            Duration::from_secs(5),
            |observed| seen.push((observed.status, observed.error_message.clone())),
        )
        .await
        .expect("a deployment that reaches running succeeds");

        assert_eq!(
            seen,
            vec![
                (DeploymentStatus::Provisioning, None),
                (
                    DeploymentStatus::WaitingForSecrets,
                    Some("missing: API key".to_string())
                ),
                (DeploymentStatus::Provisioning, None),
                (DeploymentStatus::Running, None),
            ]
        );
    }

    #[tokio::test]
    async fn handoff_wait_fails_with_the_deployment_error_after_the_handoff() {
        let error = wait_for_handed_off_deployment(
            scripted_observer(vec![
                (DeploymentStatus::Provisioning, None),
                (
                    DeploymentStatus::InitialSetupFailed,
                    Some("role trust policy rejected the manager"),
                ),
            ]),
            Duration::from_millis(1),
            Duration::from_secs(5),
            |_| {},
        )
        .await
        .expect_err("a failed deployment must not exit successfully");

        assert!(
            error
                .message
                .contains("role trust policy rejected the manager"),
            "unexpected error: {}",
            error.message
        );
        assert!(
            error.message.contains("InitialSetupFailed"),
            "unexpected error: {}",
            error.message
        );
    }

    #[tokio::test]
    async fn handoff_wait_times_out_naming_the_blocked_status() {
        let error = wait_for_handed_off_deployment(
            scripted_observer(vec![(
                DeploymentStatus::WaitingForSecrets,
                Some("missing: API key"),
            )]),
            Duration::from_millis(1),
            Duration::from_millis(20),
            |_| {},
        )
        .await
        .expect_err("a deployment still blocked at the timeout is an error");

        assert!(
            error
                .message
                .contains("WaitingForSecrets: missing: API key"),
            "unexpected error: {}",
            error.message
        );
    }
    #[tokio::test]
    async fn refused_setup_preparation_releases_exact_claim_without_checkpointing() {
        for release_status in [200, 500] {
            let server = MockServer::start_async().await;
            let reconcile = server
                .mock_async(|when, then| {
                    when.method(POST).path("/v1/sync/reconcile");
                    then.status(200)
                        .json_body(serde_json::json!({"success": true}));
                })
                .await;
            let release = server.mock_async(|when, then| {
                when.method(POST).path("/v1/sync/release")
                    .json_body(serde_json::json!({
                        "deploymentId": "deployment-1", "session": "session-1",
                        "executionClaim": {"operationId": "operation-1", "attemptId": "attempt-1"}
                    }));
                then.status(release_status).json_body(if release_status == 200 {
                    serde_json::json!({"success": true})
                } else {
                    serde_json::json!({"code": "RELEASE_FAILED", "message": "Lease release refused", "retryable": false, "internal": false})
                });
            }).await;
            let current = DeploymentState {
                status: DeploymentStatus::UpdatePending,
                platform: Platform::Aws,
                current_release: Some(alien_core::ReleaseInfo {
                    release_id: Some("installed-release".into()),
                    version: None,
                    description: None,
                    stack: serde_json::from_value(
                        serde_json::json!({"id": "installed-stack", "resources": {}}),
                    )
                    .unwrap(),
                    signed: None,
                    signer_lists: Vec::new(),
                }),
                // The real preparation refuses an installed state with no target.
                target_release: None,
                stack_state: None,
                error: None,
                environment_info: None,
                runtime_metadata: None,
                retry_requested: false,
                protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
            };
            let config = alien_core::DeploymentConfig::builder()
                .stack_settings(alien_core::StackSettings::default())
                .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                    variables: vec![],
                    hash: String::new(),
                    created_at: String::new(),
                })
                .external_bindings(alien_core::ExternalBindings::default())
                .allow_frozen_changes(false)
                .build();
            let client_config = ClientConfig::Test;
            let original = prepare_setup_update(&mut current.clone(), &config, &client_config)
                .await
                .expect_err("missing target refuses preparation before setup");
            let claim = alien_deployment::manager_api_transport::ExecutionClaim {
                operation_id: "operation-1".into(),
                attempt_id: "attempt-1".into(),
            };
            let client = alien_manager_api::Client::new(&server.base_url());
            let error = prepare_setup_update_with_lease()
                .current(&current)
                .config(&config)
                .client_config(&client_config)
                .lock_client(&client)
                .deployment_id("deployment-1")
                .session("session-1")
                .execution_claim(&claim)
                .call()
                .await
                .expect_err("preparation remains refused");
            reconcile.assert_hits_async(0).await;
            release.assert_hits_async(1).await;
            let preparation = error.source.as_ref().expect("original preparation error");
            assert_eq!(preparation.code, original.code);
            assert_eq!(preparation.message, original.message);
            if release_status == 500 {
                let secondary = preparation
                    .source
                    .as_ref()
                    .expect("release failure retained");
                assert_eq!(secondary.code, "GENERIC_ERROR");
                assert_eq!(secondary.message, "Failed to release sync lock");
            } else {
                assert!(preparation.source.is_none());
            }
            assert_eq!(current.status, DeploymentStatus::UpdatePending);
        }
    }
}
