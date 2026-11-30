//! Alien CLI library.

pub mod auth;
pub mod commands;
pub mod config;
pub mod deployment_resolver;
pub mod deployment_tracking;
pub mod error;
pub mod execution_context;
pub mod git_utils;
pub mod http_client;
pub mod interaction;
pub mod manager_profile;
pub mod output;
#[cfg(feature = "platform")]
pub mod platform_deployment_resolver;
pub mod project_link;
pub mod signing;
pub mod ui;

#[cfg(test)]
pub mod test_utils;

#[cfg(feature = "platform")]
use crate::auth::normalize_workspace_name;
#[cfg(feature = "platform")]
use crate::commands::access_requests::{access_requests_task, AccessRequestsArgs};
#[cfg(feature = "platform")]
use crate::commands::manager::{managers_task, ManagersArgs};
#[cfg(feature = "platform")]
use crate::commands::packages::{packages_task, PackagesArgs};
#[cfg(feature = "platform")]
use crate::commands::platform::{
    link_task, login_task, logout_task, project_task, unlink_task, workspace_task, PlatformCommand,
};
#[cfg(feature = "platform")]
use crate::commands::{
    api_keys_task, customers_task, domains_task, examples_task, usage_task, ApiKeysArgs,
    CustomersArgs, DomainsArgs, ExamplesArgs, UsageArgs,
};
use crate::commands::{
    approve_task, build_and_post_release_simple, build_command, build_dev_status, commands_task,
    commands_task_dev, debug_task, debug_task_dev, deploy_task, deployments_task,
    destroy_local_deployment, destroy_task, devices_task, ensure_server_running_for_dev_session,
    extensions_task, fetch_all_dev_deployment_live_states, init_task, local_operations_task,
    logs_task, onboard_task, operations_task, prepare_dev_session_deployment, release_command,
    releases_task, render_task, stack_task, status_task, upgrade_task, validate_deploy_config,
    vault_remote_task, vault_task, whoami_task, write_dev_status, ApproveArgs, BuildArgs,
    BuildSubcommand, CliEnvVar, CommandsArgs, DebugArgs, DeployArgs, DeploymentsArgs, DestroyArgs,
    DevicesArgs, ExtensionsArgs, InitArgs, LogsArgs, OnboardArgs, OperationsArgs, ReleaseArgs,
    ReleasesArgs, RenderArgs, StackArgs, StatusArgs, UpgradeArgs, WhoamiArgs,
};
use crate::error::{ErrorData, Result};
use crate::execution_context::ExecutionMode;
use crate::ui::{
    accent, command, contextual_heading, dim_label, event_bus_for_command,
    format_deployment_status, print_cli_banner, success_line, DevCardScreen, DevDeploymentCard,
    DevResourceEntry, FixedSteps, UiCommandKind,
};
use alien_core::Platform;
use alien_error::{AlienError, Context, IntoAlienError};
use alien_manager::AlienManager;
use alien_manager_api::{Client as AlienManagerClient, SdkResultExt as _};
use clap::{CommandFactory, Parser, Subcommand};
use std::collections::HashMap;
use std::env;
use std::io::IsTerminal;
use std::path::PathBuf;
use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

pub const CLI_VERSION: &str = match option_env!("ALIEN_CLI_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

#[derive(Parser)]
#[command(name = "alien", author, version = CLI_VERSION, about, long_about = None)]
#[command(propagate_version = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Run as if alien was started in <path> instead of the current working directory
    #[arg(short = 'C', long, name = "path")]
    pub dir: Option<String>,

    /// Project to manage (defaults to linked project or interactive bootstrap)
    #[arg(long, env = "ALIEN_PROJECT", global = true)]
    pub project: Option<String>,

    /// alien.dev API URL (defaults to https://api.alien.dev)
    #[arg(long, env = "ALIEN_BASE_URL", global = true, hide = true)]
    pub base_url: Option<String>,

    /// API key (for alien.dev, or with ALIEN_MANAGER_URL for a manager you run)
    #[arg(long, env = "ALIEN_API_KEY", hide_env_values = true, global = true)]
    pub api_key: Option<String>,

    /// Don't open browser for authentication
    #[arg(long, global = true)]
    pub no_browser: bool,

    /// alien.dev workspace
    #[arg(long, env = "ALIEN_WORKSPACE", global = true)]
    pub workspace: Option<String>,
}

/// Treats a blank (empty or whitespace-only) string as unset, so
/// `ALIEN_PROJECT=""` behaves the same as the variable not being set at
/// all — falling back to the linked project or interactive bootstrap —
/// instead of being treated as an explicit override for a blank project.
fn non_blank(value: String) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

impl Cli {
    pub fn wants_json_output(&self) -> bool {
        match &self.command {
            Some(Commands::Build(args)) => match &args.command {
                Some(BuildSubcommand::Plan(plan)) => plan.json,
                Some(BuildSubcommand::Merge(merge)) => merge.json,
                None => args.json,
            },
            Some(Commands::Release(args)) => args.json,
            Some(Commands::Releases(args)) => args.wants_json_output(),
            Some(Commands::Tokens(args)) => args.wants_json_output(),
            Some(Commands::Render(args)) => args.json,
            Some(Commands::Onboard(args)) => args.json,
            Some(Commands::Logs(args)) => args.json,
            Some(Commands::Whoami(args)) => args.json,
            Some(Commands::Debug(args)) => args.wants_json_output(),
            Some(Commands::Commands(args)) => args.wants_json_output(),
            Some(Commands::Deployments(args)) => args.wants_json_output(),
            Some(Commands::Status(args)) => args.wants_json_output(),
            Some(Commands::Dev(dev)) => match &dev.subcommand {
                Some(DevSubcommand::Release(args)) => args.json,
                Some(DevSubcommand::Releases(args)) => args.wants_json_output(),
                Some(DevSubcommand::Whoami(args)) => args.json,
                Some(DevSubcommand::Debug(args)) => args.wants_json_output(),
                Some(DevSubcommand::Deployments(args)) => args.wants_json_output(),
                None
                | Some(DevSubcommand::Server)
                | Some(DevSubcommand::Deploy(_))
                | Some(DevSubcommand::Destroy(_))
                | Some(DevSubcommand::Vault(_)) => false,
                Some(DevSubcommand::Commands(args)) => args.wants_json_output(),
            },
            #[cfg(feature = "platform")]
            Some(Commands::Platform(PlatformCommand::Link(args))) => args.json,
            #[cfg(feature = "platform")]
            Some(Commands::Platform(
                PlatformCommand::Login(_) | PlatformCommand::Logout(_) | PlatformCommand::Unlink(_),
            )) => false,
            #[cfg(feature = "platform")]
            Some(Commands::Platform(PlatformCommand::Workspaces(args))) => args.json,
            #[cfg(feature = "platform")]
            Some(Commands::Platform(PlatformCommand::Projects(args))) => args.json,
            #[cfg(feature = "platform")]
            Some(Commands::Managers(args)) => args.json,
            Some(Commands::Operations(args)) => args.json,
            #[cfg(feature = "platform")]
            Some(Commands::AccessRequests(args)) => args.json,
            #[cfg(feature = "platform")]
            Some(Commands::Packages(args)) => args.json,
            #[cfg(feature = "platform")]
            Some(Commands::DeploymentGroups(args)) => args.wants_json_output(),
            #[cfg(feature = "platform")]
            Some(Commands::Domains(args)) => args.json,
            #[cfg(feature = "platform")]
            Some(Commands::ApiKeys(args)) => args.wants_json_output(),
            #[cfg(feature = "platform")]
            Some(Commands::Examples(args)) => args.json,
            #[cfg(feature = "platform")]
            Some(Commands::Usage(args)) => args.wants_json_output(),
            None
            | Some(Commands::Init(_))
            | Some(Commands::Extensions(_))
            | Some(Commands::Deploy(_))
            | Some(Commands::Destroy(_))
            | Some(Commands::Vault(_))
            | Some(Commands::Serve(_))
            | Some(Commands::Stack(_))
            | Some(Commands::Upgrade(_))
            | Some(Commands::Approve(_)) => false,
            Some(Commands::Devices(args)) => args.wants_json_output(),
        }
    }
}

#[derive(Subcommand)]
pub enum Commands {
    /// Scaffold a new project from a template
    Init(InitArgs),
    /// Build the Alien application
    Build(BuildArgs),
    /// Push images and create a release
    Release(ReleaseArgs),
    /// Trust a teammate's device, or sign a change prepared in the dashboard
    Approve(ApproveArgs),
    /// The devices and CI keys trusted to sign releases
    Devices(DevicesArgs),
    /// Render setup artifacts for review
    Render(RenderArgs),
    // No doc comment: it would replace the long help defined on `ExtensionsArgs`.
    #[command(alias = "extension")]
    Extensions(ExtensionsArgs),
    /// Inspect an alien.toml stack
    Stack(StackArgs),
    /// Create a deployment group and generate a deployment link
    Onboard(OnboardArgs),
    /// Deployment commands
    #[command(alias = "deployment")]
    Deployments(DeploymentsArgs),
    /// Show deployment status for the linked project or one deployment
    Status(StatusArgs),
    /// Search deployment and manager logs
    Logs(LogsArgs),
    /// Release commands
    Releases(ReleasesArgs),
    /// Deploy to a cloud platform
    Deploy(DeployArgs),
    /// Destroy resources from a deployment
    Destroy(DestroyArgs),
    /// Manage vault secrets for a deployment
    Vault(commands::VaultRemoteArgs),
    /// Create and revoke scoped tokens on your manager
    Tokens(commands::TokensArgs),
    // No doc comment: it would replace the long help defined on `CommandsArgs`.
    #[command(alias = "command")]
    Commands(CommandsArgs),
    /// Run a local command against a deployment using manager-side credentials
    Debug(DebugArgs),
    /// Run a manager on this machine
    Serve(ServeArgs),
    /// Local development commands
    Dev(DevCommand),
    /// Show current authenticated user information
    Whoami(WhoamiArgs),
    /// Upgrade the Alien CLI to the latest stable or canary version
    #[command(visible_alias = "update")]
    Upgrade(UpgradeArgs),

    #[cfg(feature = "platform")]
    #[command(flatten)]
    Platform(PlatformCommand),

    /// Manage Private Alien Instances deployed to your cloud
    #[cfg(feature = "platform")]
    #[command(name = "instances", visible_alias = "managers", aliases = ["instance", "manager"])]
    Managers(ManagersArgs),

    // No doc comment: it would replace the long help defined on `OperationsArgs`.
    #[command(alias = "operation")]
    Operations(OperationsArgs),

    /// Request, approve, and deny time-boxed operation access
    #[cfg(feature = "platform")]
    #[command(name = "access-requests", alias = "access-request")]
    AccessRequests(AccessRequestsArgs),

    /// List, inspect, rebuild, and download project packages
    #[cfg(feature = "platform")]
    Packages(PackagesArgs),

    /// List, inspect, and change project deployment groups
    #[cfg(feature = "platform")]
    #[command(name = "deployment-groups", visible_aliases = ["customers", "customer"])]
    DeploymentGroups(CustomersArgs),

    /// Manage workspace domains
    #[cfg(feature = "platform")]
    Domains(DomainsArgs),

    /// Create, inspect, disable, and revoke API keys
    #[cfg(feature = "platform")]
    #[command(name = "api-keys", visible_alias = "apikeys")]
    ApiKeys(ApiKeysArgs),

    /// Print executable integration examples
    #[cfg(feature = "platform")]
    Examples(ExamplesArgs),

    /// Show AI and Encryption Gateway usage
    #[cfg(feature = "platform")]
    Usage(UsageArgs),
}

#[derive(Parser, Debug, Clone)]
pub struct ServeArgs {
    /// Path to TOML configuration file (default: alien-manager.toml in CWD).
    #[arg(long, short = 'c')]
    pub config: Option<PathBuf>,

    /// Write a commented alien-manager.toml to the current directory (or --config) and exit.
    #[arg(long)]
    pub init: bool,

    /// Override the HTTP server port.
    #[arg(long)]
    pub port: Option<u16>,

    /// Override the HTTP server bind address.
    #[arg(long)]
    pub host: Option<String>,
}

#[derive(Parser, Debug, Clone)]
pub struct DevCommand {
    /// Dev server port
    #[arg(long, default_value = "9090", global = true)]
    pub port: u16,

    /// Path to configuration file (default: auto-discover alien.ts in current directory)
    #[arg(long, short = 'c')]
    pub config: Option<PathBuf>,

    /// Skip the build step (use existing build artifacts)
    #[arg(long)]
    pub skip_build: bool,

    /// Path to write status file (JSON with alien_core::DevStatus)
    #[arg(long)]
    pub status_file: Option<PathBuf>,

    /// Deployment name, or an existing ID / group/name to migrate legacy local state
    #[arg(long, default_value = "default")]
    pub deployment_name: String,

    /// Plain environment variables (KEY=VALUE or KEY=VALUE:target1,target2)
    #[arg(long = "env")]
    pub env_vars: Vec<String>,

    /// Secret environment variables (KEY=VALUE or KEY=VALUE:target1,target2)
    #[arg(long = "secret")]
    pub secret_vars: Vec<String>,

    /// Secret environment variables read from files (KEY=PATH or KEY=PATH:target1,target2)
    #[arg(long = "secret-file")]
    pub secret_files: Vec<String>,

    /// Secret environment variables inherited from the CLI environment (KEY=SOURCE_ENV or KEY=SOURCE_ENV:target1,target2)
    #[arg(long = "secret-env")]
    pub secret_env_vars: Vec<String>,

    /// Stack input value for the deployment this session creates (id=value)
    #[arg(long = "input")]
    pub input_values: Vec<String>,

    /// Secret stack input value for the deployment this session creates (id=value).
    /// The value is visible in the process list; prefer --secret-input-file or
    /// --secret-input-env
    #[arg(long = "secret-input")]
    pub secret_input_values: Vec<String>,

    /// Secret stack input read from a file (ID=PATH), or from piped stdin with ID=-.
    /// The contents are used byte for byte, including any trailing newline
    #[arg(long = "secret-input-file", value_name = "ID=PATH")]
    pub secret_input_files: Vec<String>,

    /// Secret stack input inherited from the CLI environment (ID=SOURCE_ENV)
    #[arg(long = "secret-input-env", value_name = "ID=SOURCE_ENV")]
    pub secret_input_env_vars: Vec<String>,

    #[command(subcommand)]
    pub subcommand: Option<DevSubcommand>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum DevSubcommand {
    /// Start the local manager only
    Server,
    /// Deployment commands against the local manager
    #[command(alias = "deployment")]
    Deployments(DeploymentsArgs),
    /// Release commands against the local manager
    Releases(ReleasesArgs),
    /// Show local manager identity information
    Whoami(WhoamiArgs),
    /// Deploy to the local manager
    Deploy(DeployArgs),
    /// Destroy from the local manager
    Destroy(DestroyArgs),
    /// Create a release on the local manager
    Release(ReleaseArgs),
    /// Manage vault secrets for local dev deployments
    Vault(commands::VaultArgs),
    /// Invoke remote commands on local dev deployments
    #[command(alias = "command")]
    Commands(CommandsArgs),
    /// Run a local command against a local dev deployment using manager-side credentials
    Debug(DebugArgs),
}

pub fn get_current_dir() -> Result<std::path::PathBuf> {
    std::env::current_dir()
        .into_alien_error()
        .context(ErrorData::FileOperationFailed {
            operation: "get current directory".to_string(),
            file_path: ".".to_string(),
            reason: "Failed to get current directory".to_string(),
        })
}

pub fn setup_tracing() {
    let file_path = std::env::var("ALIEN_LOG_FILE").ok();
    let env_filter = std::env::var("ALIEN_LOG")
        .or_else(|_| std::env::var("RUST_LOG"))
        .ok()
        .and_then(|value| EnvFilter::try_new(value).ok())
        .unwrap_or_else(|| {
            if file_path.is_some() {
                EnvFilter::new(
                    "alien_cli=debug,alien_core=debug,alien_infra=debug,alien_build=debug,alien_manager=debug,oci_tar_builder=error",
                )
            } else {
                EnvFilter::new("off")
            }
        });

    #[cfg(feature = "otlp")]
    let otlp_layer = alien_worker_runtime::init_otlp_logging().ok().flatten();

    #[cfg(not(feature = "otlp"))]
    let _otlp_layer: Option<()> = None;

    let registry = tracing_subscriber::registry().with(env_filter);
    let stderr_layer = fmt::layer()
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr);

    match file_path {
        Some(path) => {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .expect("Failed to open ALIEN_LOG_FILE");
            let layers = registry
                .with(stderr_layer)
                .with(fmt::layer().with_ansi(false).with_writer(file));

            #[cfg(feature = "otlp")]
            if let Some(otlp) = otlp_layer {
                layers.with(otlp).init();
            } else {
                layers.init();
            }

            #[cfg(not(feature = "otlp"))]
            layers.init();
        }
        None => {
            let layers = registry.with(stderr_layer);

            #[cfg(feature = "otlp")]
            if let Some(otlp) = otlp_layer {
                layers.with(otlp).init();
            } else {
                layers.init();
            }

            #[cfg(not(feature = "otlp"))]
            layers.init();
        }
    }
}

pub(crate) fn parse_env_and_secret_vars(
    env_vars: &[String],
    secret_vars: &[String],
) -> Result<Vec<CliEnvVar>> {
    parse_dev_env_and_secret_vars(env_vars, secret_vars, &[], &[])
}

fn parse_dev_env_and_secret_vars(
    env_vars: &[String],
    secret_vars: &[String],
    secret_files: &[String],
    secret_env_vars: &[String],
) -> Result<Vec<CliEnvVar>> {
    let mut parsed = Vec::new();
    for env in env_vars {
        parsed.push(parse_single_env_var(env, false)?);
    }
    for secret in secret_vars {
        parsed.push(parse_single_env_var(secret, true)?);
    }
    for secret_file in secret_files {
        parsed.push(parse_secret_file(secret_file)?);
    }
    for secret_env_var in secret_env_vars {
        parsed.push(parse_secret_env_var(secret_env_var)?);
    }
    Ok(parsed)
}

fn parse_secret_source(input: &str, flag: &str) -> Result<(String, String, Option<Vec<String>>)> {
    let (name, source_with_targets) = input.split_once('=').ok_or_else(|| {
        AlienError::new(ErrorData::ConfigurationError {
            message: format!(
                "Invalid {flag} format. Expected KEY=SOURCE or KEY=SOURCE:target1,target2"
            ),
        })
    })?;

    if name.is_empty() || source_with_targets.is_empty() {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: format!("Invalid {flag} entry for '{name}': key and source must not be empty"),
        }));
    }

    let (source, targets) = match source_with_targets.rsplit_once(':') {
        Some((source, targets))
            if !targets.is_empty() && !targets.starts_with('/') && !targets.starts_with('\\') =>
        {
            let targets = targets
                .split(',')
                .map(str::trim)
                .filter(|target| !target.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>();
            if targets.is_empty() {
                return Err(AlienError::new(ErrorData::ConfigurationError {
                    message: format!("Invalid {flag} targets for '{name}'"),
                }));
            }
            (source, Some(targets))
        }
        _ => (source_with_targets, None),
    };

    if source.is_empty() {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: format!("Invalid {flag} entry for '{name}': key and source must not be empty"),
        }));
    }

    Ok((name.to_string(), source.to_string(), targets))
}

fn parse_secret_file(input: &str) -> Result<CliEnvVar> {
    let (name, path, target_resources) = parse_secret_source(input, "--secret-file")?;
    let mut value = std::fs::read_to_string(&path).into_alien_error().context(
        ErrorData::FileOperationFailed {
            operation: "read secret file".to_string(),
            file_path: path,
            reason: format!("could not load value for '{name}'"),
        },
    )?;
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }

    Ok(CliEnvVar {
        name,
        value,
        is_secret: true,
        target_resources,
    })
}

fn parse_secret_env_var(input: &str) -> Result<CliEnvVar> {
    parse_secret_env_var_with(input, |source| std::env::var(source))
}

fn parse_secret_env_var_with(
    input: &str,
    read_env: impl FnOnce(&str) -> std::result::Result<String, std::env::VarError>,
) -> Result<CliEnvVar> {
    let (name, source_env, target_resources) = parse_secret_source(input, "--secret-env")?;
    let value = read_env(&source_env).map_err(|_| {
        AlienError::new(ErrorData::ConfigurationError {
            message: format!(
                "Could not load value for '{name}' from environment variable '{source_env}'"
            ),
        })
    })?;

    Ok(CliEnvVar {
        name,
        value,
        is_secret: true,
        target_resources,
    })
}

/// Stack input values for the deployment an `alien dev` session creates. Secret
/// inputs can come from argv, a file or stdin, or the CLI environment. An input
/// given more than once, by any of the flags, is refused.
fn dev_session_input_values(
    dev_cmd: &DevCommand,
    read_env: impl Fn(&str) -> std::result::Result<String, std::env::VarError>,
) -> Result<HashMap<String, serde_json::Value>> {
    let mut given = Vec::new();
    for input in &dev_cmd.input_values {
        let (id, value) = commands::parse_stack_input_arg(input, "--input")?;
        given.push((id, commands::parse_raw_stack_input_value(&value)));
    }
    for input in &dev_cmd.secret_input_values {
        let (id, value) = commands::parse_stack_input_arg(input, "--secret-input")?;
        given.push((id, serde_json::Value::String(value)));
    }
    for (id, value) in commands::read_secret_input_files(&dev_cmd.secret_input_files)? {
        given.push((id, serde_json::Value::String(value)));
    }
    for input in &dev_cmd.secret_input_env_vars {
        let (id, source_env) = commands::parse_stack_input_arg(input, "--secret-input-env")?;
        let value = read_env(&source_env).map_err(|_| {
            AlienError::new(ErrorData::ConfigurationError {
                message: format!(
                    "Could not load secret input '{id}' from environment variable '{source_env}'"
                ),
            })
        })?;
        given.push((id, serde_json::Value::String(value)));
    }

    let mut values = HashMap::new();
    for (id, value) in given {
        if values.insert(id.clone(), value).is_some() {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "input".to_string(),
                message: format!("Input '{id}' was given twice."),
            }));
        }
    }
    Ok(values)
}

pub(crate) fn parse_single_env_var(input: &str, is_secret: bool) -> Result<CliEnvVar> {
    let parts: Vec<&str> = input.splitn(2, '=').collect();
    if parts.len() != 2 {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: format!(
                "Invalid {} format: '{input}'. Expected KEY=VALUE or KEY=VALUE:target1,target2",
                if is_secret { "--secret" } else { "--env" }
            ),
        }));
    }

    let name = parts[0].to_string();
    let value_with_targets = parts[1];
    let (value, target_resources) = if let Some(colon_pos) = value_with_targets.rfind(':') {
        let potential_value = &value_with_targets[..colon_pos];
        let potential_targets = &value_with_targets[colon_pos + 1..];
        let looks_like_targets = !potential_targets.is_empty()
            && !potential_targets.chars().all(|c| c.is_ascii_digit())
            && !potential_targets.starts_with('/');

        if looks_like_targets {
            let targets: Vec<String> = potential_targets
                .split(',')
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .collect();

            if targets.is_empty() {
                return Err(AlienError::new(ErrorData::ConfigurationError {
                    message: if is_secret {
                        format!("Invalid --secret targets for '{name}'")
                    } else {
                        format!("Invalid --env format: '{input}'. Targets list is empty after ':'.")
                    },
                }));
            }

            (potential_value.to_string(), Some(targets))
        } else {
            (value_with_targets.to_string(), None)
        }
    } else {
        (value_with_targets.to_string(), None)
    };

    Ok(CliEnvVar {
        name,
        value,
        is_secret,
        target_resources,
    })
}

pub(crate) fn cli_env_vars_to_core(
    cli_vars: &[CliEnvVar],
) -> Option<Vec<alien_core::EnvironmentVariable>> {
    if cli_vars.is_empty() {
        return None;
    }

    Some(
        cli_vars
            .iter()
            .map(|var| alien_core::EnvironmentVariable {
                name: var.name.clone(),
                value: var.value.clone(),
                var_type: if var.is_secret {
                    alien_core::EnvironmentVariableType::Secret
                } else {
                    alien_core::EnvironmentVariableType::Plain
                },
                target_resources: var.target_resources.clone(),
            })
            .collect(),
    )
}

#[cfg(feature = "platform")]
/// `alien login --manager`: check the key against the manager, then save it.
async fn login_to_manager(url: &str, token: Option<String>) -> Result<()> {
    let url = url.trim_end_matches('/').to_string();
    let token = match token {
        Some(token) => token,
        None if output::can_prompt() => output::prompt_text("API key", None)?,
        None => {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "token".to_string(),
                message: "Pass --token (or set ALIEN_API_KEY) when not running in a terminal."
                    .to_string(),
            }))
        }
    };
    let response = crate::http_client::client()?
        .get(format!("{url}/v1/whoami"))
        .bearer_auth(&token)
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!("Could not reach the manager at {url}"),
            url: Some(url.clone()),
        })?;
    if !response.status().is_success() {
        return Err(AlienError::new(ErrorData::ApiRequestFailed {
            message: format!(
                "The manager at {url} rejected the API key ({})",
                response.status()
            ),
            url: Some(url.clone()),
        }));
    }
    manager_profile::save(&manager_profile::ManagerProfile {
        url: url.clone(),
        api_key: token,
    })?;
    println!("{}", ui::success_line(&format!("Connected to {url}.")));
    println!(
        "{} {}",
        ui::dim_label("Next"),
        ui::command("alien release   then   alien onboard <customer>")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alien_core::EnvironmentVariableType;

    #[test]
    fn non_blank_treats_empty_and_whitespace_as_unset() {
        assert_eq!(non_blank("".to_string()), None);
        assert_eq!(non_blank("   ".to_string()), None);
    }

    #[test]
    fn non_blank_trims_non_blank_values() {
        assert_eq!(
            non_blank("  my-project  ".to_string()),
            Some("my-project".to_string())
        );
    }

    #[test]
    fn parse_single_env_var_supports_plain_value() {
        let parsed = parse_single_env_var("LOG_LEVEL=info", false).unwrap();
        assert_eq!(parsed.name, "LOG_LEVEL");
        assert_eq!(parsed.value, "info");
        assert!(!parsed.is_secret);
        assert_eq!(parsed.target_resources, None);
    }

    #[test]
    fn parse_single_env_var_preserves_urls_without_targets() {
        let parsed = parse_single_env_var("API_URL=https://example.com:8080", false).unwrap();
        assert_eq!(parsed.value, "https://example.com:8080");
        assert_eq!(parsed.target_resources, None);
    }

    #[test]
    fn parse_single_env_var_extracts_targets() {
        let parsed = parse_single_env_var("API_URL=https://example.com:api,worker", true).unwrap();
        assert_eq!(parsed.value, "https://example.com");
        assert_eq!(
            parsed.target_resources,
            Some(vec!["api".to_string(), "worker".to_string()])
        );
        assert!(parsed.is_secret);
    }

    #[test]
    fn parse_single_env_var_rejects_invalid_input() {
        let err = parse_single_env_var("MISSING_EQUALS", false).unwrap_err();
        assert!(err.to_string().contains("Invalid --env format"));
    }

    #[test]
    fn secret_file_reads_value_without_putting_it_in_the_argument() {
        let secret = "file-secret-that-must-not-appear-in-argv";
        let path = std::env::temp_dir().join(format!(
            "alien-secret-file-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::write(&path, format!("{secret}\n")).expect("secret fixture should be writable");

        let argument = format!("API_TOKEN={}:api,worker", path.display());
        assert!(!argument.contains(secret));
        let parsed = parse_secret_file(&argument).expect("secret file should be accepted");

        assert_eq!(parsed.name, "API_TOKEN");
        assert_eq!(parsed.value, secret);
        assert!(parsed.is_secret);
        assert!(!format!("{parsed:?}").contains(secret));
        assert_eq!(
            parsed.target_resources,
            Some(vec!["api".to_string(), "worker".to_string()])
        );
        std::fs::remove_file(path).expect("secret fixture should be removable");
    }

    #[test]
    fn secret_env_reads_inherited_value_and_preserves_targets() {
        let secret = "inherited-secret-that-must-not-appear-in-argv";
        let argument = "API_TOKEN=ALIEN_TEST_API_TOKEN:worker";
        assert!(!argument.contains(secret));

        let parsed = parse_secret_env_var_with(argument, |source| {
            assert_eq!(source, "ALIEN_TEST_API_TOKEN");
            Ok(secret.to_string())
        })
        .expect("inherited secret should be accepted");

        assert_eq!(parsed.name, "API_TOKEN");
        assert_eq!(parsed.value, secret);
        assert!(parsed.is_secret);
        assert!(!format!("{parsed:?}").contains(secret));
        assert_eq!(parsed.target_resources, Some(vec!["worker".to_string()]));
    }

    #[test]
    fn secret_source_errors_never_include_loaded_values() {
        let secret = "secret-that-errors-must-not-render";
        let error =
            parse_secret_env_var_with("API_TOKEN=MISSING", |_| Err(std::env::VarError::NotPresent))
                .expect_err("missing inherited variable should fail");

        assert!(!error.to_string().contains(secret));
        assert!(error.to_string().contains("API_TOKEN"));
        assert!(error.to_string().contains("MISSING"));
    }

    #[test]
    fn secret_sources_accept_numeric_resource_ids() {
        let (name, source, targets) =
            parse_secret_source("API_TOKEN=/run/secrets/token:1234", "--secret-file")
                .expect("numeric resource ID should be accepted");

        assert_eq!(name, "API_TOKEN");
        assert_eq!(source, "/run/secrets/token");
        assert_eq!(targets, Some(vec!["1234".to_string()]));
    }

    #[test]
    fn secret_sources_reject_empty_source_before_lookup() {
        let error = parse_secret_source("API_TOKEN=:api", "--secret-file")
            .expect_err("empty source should fail validation");

        assert!(error
            .to_string()
            .contains("key and source must not be empty"));
    }

    #[test]
    fn dev_cli_accepts_non_argument_secret_sources() {
        let matches = Cli::command()
            .try_get_matches_from([
                "alien",
                "dev",
                "--secret-file",
                "FILE_TOKEN=/run/secrets/token:api",
                "--secret-env",
                "ENV_TOKEN=SOURCE_TOKEN:worker",
            ])
            .expect("secure secret source flags should parse");
        let (_, dev_matches) = matches.subcommand().expect("dev subcommand should exist");

        assert_eq!(
            dev_matches
                .get_many::<String>("secret_files")
                .expect("secret file should be captured")
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["FILE_TOKEN=/run/secrets/token:api"]
        );
        assert_eq!(
            dev_matches
                .get_many::<String>("secret_env_vars")
                .expect("secret env should be captured")
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["ENV_TOKEN=SOURCE_TOKEN:worker"]
        );
    }

    #[test]
    fn cli_env_vars_to_core_maps_secret_and_targets() {
        let vars = vec![
            CliEnvVar {
                name: "LOG_LEVEL".to_string(),
                value: "debug".to_string(),
                is_secret: false,
                target_resources: None,
            },
            CliEnvVar {
                name: "API_KEY".to_string(),
                value: "shh".to_string(),
                is_secret: true,
                target_resources: Some(vec!["api".to_string()]),
            },
        ];

        let converted = cli_env_vars_to_core(&vars).unwrap();
        assert_eq!(converted.len(), 2);
        assert_eq!(converted[0].var_type, EnvironmentVariableType::Plain);
        assert_eq!(converted[1].var_type, EnvironmentVariableType::Secret);
        assert_eq!(converted[1].target_resources, Some(vec!["api".to_string()]));
    }

    /// `--deployment` may follow the subcommand, as the vault commands' own examples write it.
    #[test]
    fn vault_deployment_flag_parses_after_the_subcommand() {
        let cli = Cli::try_parse_from([
            "alien",
            "vault",
            "set",
            "--deployment",
            "my-deployment",
            "customer-secrets",
            "GITHUB_TOKEN",
            "value",
        ])
        .expect("remote vault parses");
        let Some(Commands::Vault(args)) = cli.command else {
            panic!("expected the vault command");
        };
        assert_eq!(
            args.deployment().expect("deployment given"),
            "my-deployment"
        );

        // clap can't require a global flag, so a missing one is reported by the args.
        let cli = Cli::try_parse_from(["alien", "vault", "list", "customer-secrets"])
            .expect("parses without --deployment");
        let Some(Commands::Vault(args)) = cli.command else {
            panic!("expected the vault command");
        };
        let error = args.deployment().expect_err("--deployment is required");
        assert!(
            error.message.contains("--deployment is required"),
            "{error:?}"
        );

        let cli = Cli::try_parse_from([
            "alien",
            "dev",
            "vault",
            "list",
            "--deployment",
            "my-deployment",
            "customer-secrets",
        ])
        .expect("dev vault parses");
        let Some(Commands::Dev(DevCommand {
            subcommand: Some(DevSubcommand::Vault(args)),
            ..
        })) = cli.command
        else {
            panic!("expected the dev vault command");
        };
        assert_eq!(args.deployment, "my-deployment");
    }

    #[test]
    fn release_version_flag_parses_when_root_version_is_propagated() {
        Cli::command()
            .try_get_matches_from([
                "alien",
                "release",
                "--no-stack",
                "--version",
                "1.2.3",
                "--project",
                "demo",
            ])
            .expect("release --version should parse");
    }

    /// `alien dev` creates its deployment with stack inputs, and a secret input
    /// can stay out of argv: it can come from a file or the CLI environment.
    #[test]
    fn dev_session_collects_stack_inputs_from_flags_files_and_env() {
        let dir = tempfile::tempdir().expect("temp dir");
        let password = dir.path().join("password");
        std::fs::write(&password, "from-file").expect("write secret");
        let parse = |extra: &[&str]| {
            let mut args = vec![
                "alien".to_string(),
                "dev".to_string(),
                "--input".to_string(),
                "organizationName=Example".to_string(),
                "--secret-input".to_string(),
                "apiToken=from-argv".to_string(),
                "--secret-input-file".to_string(),
                format!("adminPassword={}", password.display()),
                "--secret-input-env".to_string(),
                "signingKey=SIGNING_KEY".to_string(),
            ];
            args.extend(extra.iter().map(|arg| arg.to_string()));
            let cli = Cli::try_parse_from(args).expect("dev input flags should parse");
            let Some(Commands::Dev(dev)) = cli.command else {
                panic!("expected the dev command");
            };
            dev
        };
        let read_env = |name: &str| match name {
            "SIGNING_KEY" => Ok("from-env".to_string()),
            _ => Err(std::env::VarError::NotPresent),
        };

        let values = dev_session_input_values(&parse(&[]), read_env).expect("inputs collected");
        assert_eq!(values.len(), 4);
        assert_eq!(values["organizationName"], serde_json::json!("Example"));
        assert_eq!(values["apiToken"], serde_json::json!("from-argv"));
        assert_eq!(values["adminPassword"], serde_json::json!("from-file"));
        assert_eq!(values["signingKey"], serde_json::json!("from-env"));

        let twice = dev_session_input_values(
            &parse(&["--secret-input-env", "adminPassword=SIGNING_KEY"]),
            read_env,
        )
        .expect_err("same input from a file and the environment")
        .to_string();
        assert!(twice.contains("'adminPassword' was given twice"), "{twice}");
        let twice = dev_session_input_values(&parse(&["--input", "apiToken=plain"]), read_env)
            .expect_err("same input as plain and secret")
            .to_string();
        assert!(twice.contains("'apiToken' was given twice"), "{twice}");
        let missing = dev_session_input_values(
            &parse(&["--secret-input-env", "other=UNSET_VARIABLE"]),
            read_env,
        )
        .expect_err("unset source variable")
        .to_string();
        assert!(missing.contains("UNSET_VARIABLE"), "{missing}");
        assert!(!missing.contains("from-env"), "{missing}");
    }

    #[test]
    fn dev_release_version_flag_parses_when_root_version_is_propagated() {
        Cli::command()
            .try_get_matches_from([
                "alien",
                "dev",
                "release",
                "--no-stack",
                "--version",
                "1.2.3",
            ])
            .expect("dev release --version should parse");
    }

    #[test]
    fn update_alias_parses_as_upgrade() {
        let cli = Cli::try_parse_from(["alien", "update", "--dry-run"])
            .expect("update alias should parse");
        assert!(matches!(
            cli.command,
            Some(Commands::Upgrade(UpgradeArgs { dry_run: true, .. }))
        ));
    }

    #[cfg(feature = "platform")]
    #[test]
    fn packages_list_flags_parse() {
        Cli::command()
            .try_get_matches_from([
                "alien",
                "packages",
                "list",
                "--project",
                "demo",
                "--type",
                "cli",
                "--json",
            ])
            .expect("packages list flags should parse");
    }

    #[cfg(feature = "platform")]
    #[test]
    fn packages_download_flags_parse() {
        Cli::command()
            .try_get_matches_from([
                "alien",
                "packages",
                "download",
                "pkg_abc",
                "--artifact",
                "linux-x64",
                "--output",
                "tool",
                "--force",
            ])
            .expect("packages download flags should parse");
    }
}

async fn serve_task(args: ServeArgs) -> Result<()> {
    use alien_manager::standalone_config::ManagerTomlConfig;
    use alien_manager::traits::TokenType;

    // Handle --init: generate template and exit
    if args.init {
        let path = args
            .config
            .clone()
            .unwrap_or_else(|| PathBuf::from("alien-manager.toml"));
        if path.exists() {
            return Err(AlienError::new(ErrorData::ConfigurationError {
                message: format!("{} already exists; not overwriting it", path.display()),
            }));
        }
        std::fs::write(&path, ManagerTomlConfig::generate_template())
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: format!("Failed to write {}", path.display()),
            })?;
        println!("{}", success_line(&format!("Wrote {}.", path.display())));
        println!(
            "{} {}",
            dim_label("Next"),
            command(&format!("alien serve --config {}", path.display()))
        );
        return Ok(());
    }

    let toml_config = ManagerTomlConfig::load(args.config.as_deref()).map_err(|e| {
        AlienError::new(ErrorData::ConfigurationError {
            message: format!("Failed to load config: {}", e),
        })
    })?;

    let mut config = toml_config.to_manager_config();

    // Apply CLI overrides
    if let Some(port) = args.port {
        config.port = port;
    }
    if let Some(ref host) = args.host {
        config.host = host.clone();
    }

    let addr: std::net::SocketAddr = format!("{}:{}", config.host, config.port)
        .parse()
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!("Invalid bind address '{}:{}'", config.host, config.port),
        })?;

    let state_dir = config
        .state_dir
        .as_ref()
        .expect("the manager config always resolves a state directory");
    std::fs::create_dir_all(state_dir)
        .into_alien_error()
        .context(ErrorData::FileOperationFailed {
            operation: "create directory".to_string(),
            file_path: state_dir.display().to_string(),
            reason: "Failed to create state directory".to_string(),
        })?;

    let db_path = config
        .db_path
        .as_ref()
        .expect("the manager config always resolves a database path");

    // Create SQLite database and token store first (needed for token bootstrap)
    let db = std::sync::Arc::new(
        alien_manager::stores::sqlite::SqliteDatabase::new_with_key(
            &db_path.to_string_lossy(),
            toml_config.database.encryption_key.as_deref(),
        )
        .await
        .context(ErrorData::ServerStartFailed {
            reason: "Failed to initialize database".to_string(),
        })?,
    );
    let token_store: std::sync::Arc<dyn alien_manager::traits::TokenStore> =
        std::sync::Arc::new(alien_manager::stores::sqlite::SqliteTokenStore::new(db));

    let generated_token = match alien_manager::bootstrap::ensure_admin_token(
        token_store.as_ref(),
        state_dir,
        env::var(alien_manager::bootstrap::ADMIN_TOKEN_ENV).ok(),
    )
    .await
    .context(ErrorData::ServerStartFailed {
        reason: "Failed to set up the admin token".to_string(),
    })? {
        alien_manager::bootstrap::AdminToken::Generated(token) => Some(token),
        _ => None,
    };
    config.response_signing_key = alien_manager::bootstrap::response_signing_key(state_dir)
        .context(ErrorData::ServerStartFailed {
            reason: "Failed to set up the response signing key".to_string(),
        })?;
    let bundle_signing_key = alien_manager::bootstrap::bundle_signing_key(state_dir).context(
        ErrorData::ServerStartFailed {
            reason: "Failed to set up the bundle signing key".to_string(),
        },
    )?;

    // Re-read the admin token record for the prefix (used in subsequent-run display)
    let admin_prefix = if generated_token.is_none() {
        let tokens = token_store.list_tokens().await.unwrap_or_default();
        tokens
            .iter()
            .find(|t| t.token_type == TokenType::Admin)
            .map(|t| t.key_prefix.clone())
    } else {
        None
    };

    // Build the server
    let server = AlienManager::builder(config.clone())
        .token_store(token_store)
        .charts(
            alien_manager::routes::charts::ChartSettings::new(
                toml_config.operator.image.clone(),
                toml_config.operator.insecure_registry,
            )
            .with_update_older_operators(toml_config.operator.update_older_operators),
        )
        .bundle_signing_key(bundle_signing_key)
        .with_standalone_defaults(&toml_config)
        .await
        .context(ErrorData::ServerStartFailed {
            reason: "Failed to set up standalone defaults".to_string(),
        })?
        .build()
        .await
        .context(ErrorData::ServerStartFailed {
            reason: "Failed to build alien-manager".to_string(),
        })?;

    // Clean up stale deployment locks. Startup hook — `Subject::system()` is
    // the synthetic operator (single-tenant standalone mode).
    let deployment_store = server.deployment_store().clone();
    let startup_caller = alien_manager::auth::Subject::system();
    match deployment_store.cleanup_stale_locks(&startup_caller).await {
        Ok(0) => {}
        Ok(n) => tracing::info!(count = n, "Cleaned up stale deployment locks"),
        Err(e) => tracing::warn!(error = %e, "Failed to clean up stale deployment locks"),
    }

    let bind_url = format!("http://{}:{}", config.host, config.port);
    let manager_url = config
        .base_url
        .clone()
        .unwrap_or_else(|| format!("http://localhost:{}", config.port));

    // Print styled output
    println!(
        "{}",
        contextual_heading("Serving", "Alien Manager", &[("on", bind_url.as_str())])
    );

    if let Some(ref token) = generated_token {
        println!();
        println!(
            "{}",
            success_line("Admin token generated (save this securely):")
        );
        println!("  {}", accent(token));
    }

    println!();
    println!("  {} {}", dim_label("Manager URL"), accent(&manager_url));
    if generated_token.is_none() {
        if let Some(ref prefix) = admin_prefix {
            println!("  {} {}…", dim_label("Admin token"), accent(prefix),);
        }
    }

    println!();
    let token_hint = generated_token
        .clone()
        .unwrap_or_else(|| "<admin-token>".to_string());
    println!("  {}", dim_label("Connect the CLI (in another terminal):"));
    println!(
        "  {}",
        command(&format!(
            "alien login --manager {manager_url} --token {token_hint}"
        ))
    );
    println!();
    println!("  {} {}", dim_label("Next"), command("alien release"));
    println!("        {}", command("alien onboard <customer-name>"));
    println!();

    // Spawn server in background so we can run the deployment watch loop
    let server_handle = tokio::spawn(async move { server.start(addr).await });

    // Watch deployments until Ctrl+C or server exit
    watch_serve_deployments(deployment_store, server_handle).await
}

/// Poll deployment store and render auto-updating deployment cards.
async fn watch_serve_deployments(
    deployment_store: std::sync::Arc<dyn alien_manager::traits::DeploymentStore>,
    server_handle: tokio::task::JoinHandle<
        std::result::Result<(), alien_error::AlienError<alien_manager::error::ErrorData>>,
    >,
) -> Result<()> {
    use crate::ui::{
        render_deployment_cards, render_serve_actions_footer, supports_ansi, LiveRegion,
    };
    use alien_manager::traits::DeploymentFilter;

    let is_tty = supports_ansi();
    let live = if is_tty {
        Some(std::sync::Arc::new(LiveRegion::new()))
    } else {
        None
    };

    let mut last_printed_statuses: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(2));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    tokio::pin!(server_handle);

    loop {
        tokio::select! {
            result = &mut ctrl_c => {
                result.into_alien_error().context(ErrorData::ServerStartFailed {
                    reason: "Failed to wait for Ctrl+C".to_string(),
                })?;
                return Ok(());
            }
            result = &mut server_handle => {
                // Server exited — propagate the error
                match result {
                    Ok(Ok(())) => return Ok(()),
                    Ok(Err(e)) => return Err(AlienError::new(ErrorData::ServerStartFailed {
                        reason: format!("Server exited with error: {}", e),
                    })),
                    Err(e) => return Err(AlienError::new(ErrorData::ServerStartFailed {
                        reason: format!("Server task panicked: {}", e),
                    })),
                }
            }
            _ = interval.tick() => {
                // Standalone CLI dev loop — single-tenant, synthetic operator.
                let dev_caller = alien_manager::auth::Subject::system();
                let deployments = match deployment_store
                    .list_deployments(&dev_caller, &DeploymentFilter::default())
                    .await
                {
                    Ok(d) => d,
                    Err(_) => continue,
                };

                if deployments.is_empty() {
                    // Clear cards if there are no deployments
                    if let Some(live) = &live {
                        live.set_section("cards", vec![]);
                    }
                    continue;
                }

                // Build group_id → group_name map for card labels
                let group_names: std::collections::HashMap<String, String> =
                    match deployment_store.list_deployment_groups(&dev_caller).await {
                        Ok(groups) => groups
                            .into_iter()
                            .map(|g| (g.id, g.name))
                            .collect(),
                        Err(_) => std::collections::HashMap::new(),
                    };

                let cards: Vec<DevDeploymentCard> = deployments
                    .iter()
                    .map(|record| deployment_record_to_card(record, &group_names))
                    .collect();

                if let Some(live) = &live {
                    let cards_text = render_deployment_cards(&cards);
                    let footer_text = render_serve_actions_footer();
                    let mut lines: Vec<String> = Vec::new();
                    for line in cards_text.lines() {
                        lines.push(line.to_string());
                    }
                    for line in footer_text.lines() {
                        lines.push(line.to_string());
                    }
                    live.set_section("cards", lines);
                } else {
                    // Non-TTY: print status changes as log lines
                    for record in &deployments {
                        let prev = last_printed_statuses.get(&record.name);
                        if prev.is_none() || prev != Some(&record.status) {
                            eprintln!(
                                "{}: {}",
                                record.name,
                                record.status,
                            );
                            last_printed_statuses
                                .insert(record.name.clone(), record.status.clone());
                        }
                    }
                }
            }
        }
    }
}

/// Convert a DeploymentRecord to a DevDeploymentCard for rendering.
fn deployment_record_to_card(
    record: &alien_manager::traits::DeploymentRecord,
    group_names: &std::collections::HashMap<String, String>,
) -> DevDeploymentCard {
    let status: alien_core::DeploymentStatus =
        serde_json::from_value(serde_json::Value::String(record.status.clone()))
            .unwrap_or(alien_core::DeploymentStatus::Pending);

    let resources = record
        .stack_state
        .as_ref()
        .map(|state| {
            let mut entries: Vec<DevResourceEntry> = state
                .resources
                .iter()
                .map(|(name, res)| DevResourceEntry {
                    name: name.clone(),
                    url: Some(crate::ui::format_resource_status(res.status).to_ascii_lowercase()),
                })
                .collect();
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            entries
        })
        .unwrap_or_default();

    let error = record.error.as_ref().and_then(deployment_error_message);

    // Show group_name/deployment_name so the user knows which project a deployment belongs to
    let card_name = match group_names.get(&record.deployment_group_id) {
        Some(group_name) => format!("{}/{}", group_name, record.name),
        None => record.name.clone(),
    };

    DevDeploymentCard {
        name: card_name,
        status,
        platform: Some(record.platform),
        resources,
        error,
    }
}

async fn handle_dev_command(dev_cmd: DevCommand) -> Result<()> {
    let port = dev_cmd.port;
    let ctx = ExecutionMode::Dev { port };
    let parsed_env_vars = parse_dev_env_and_secret_vars(
        &dev_cmd.env_vars,
        &dev_cmd.secret_vars,
        &dev_cmd.secret_files,
        &dev_cmd.secret_env_vars,
    )?;

    match dev_cmd.subcommand {
        None => {
            let input_values = dev_session_input_values(&dev_cmd, |source| std::env::var(source))?;
            run_dev_session(
                port,
                dev_cmd.skip_build,
                dev_cmd.status_file,
                dev_cmd.deployment_name,
                parsed_env_vars,
                input_values,
                dev_cmd.config,
            )
            .await?;
        }
        Some(DevSubcommand::Server) => {
            run_dev_server_only(port, dev_cmd.status_file).await?;
        }
        Some(DevSubcommand::Deployments(args)) => deployments_task(args, ctx).await?,
        Some(DevSubcommand::Releases(args)) => releases_task(args, ctx).await?,
        Some(DevSubcommand::Whoami(args)) => whoami_task(args, ctx).await?,
        Some(DevSubcommand::Deploy(args)) => deploy_task(args, ctx).await?,
        Some(DevSubcommand::Destroy(args)) => {
            destroy_local_deployment(port, &args).await?;
            println!("{}", success_line("Deployment destroyed."));
        }
        Some(DevSubcommand::Release(args)) => release_command(args, ctx).await?,
        Some(DevSubcommand::Vault(args)) => vault_task(args, port).await?,
        Some(DevSubcommand::Commands(args)) => commands_task_dev(args, port).await?,
        Some(DevSubcommand::Debug(args)) => debug_task_dev(args, port).await?,
    }

    Ok(())
}

async fn run_dev_session(
    port: u16,
    skip_build: bool,
    status_file: Option<PathBuf>,
    deployment_name: String,
    user_env_vars: Vec<CliEnvVar>,
    input_values: HashMap<String, serde_json::Value>,
    config_file: Option<PathBuf>,
) -> Result<()> {
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .into_alien_error()
        .context(ErrorData::ServerStartFailed {
            reason: "Failed to listen for SIGTERM".to_string(),
        })?;
    let current_dir = get_current_dir()?;
    let core_env_vars = cli_env_vars_to_core(&user_env_vars);
    let app_name = current_dir
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("project")
        .to_string();

    println!("{}", crate::ui::heading("Local Development"));
    println!("{} {}", dim_label("Project"), accent(&app_name));
    println!();

    let steps = FixedSteps::new(&["Build local release", "Start local deployment"]);

    if let Some(status_file) = &status_file {
        write_dev_status(
            status_file,
            &build_dev_status(port, alien_core::DevStatusState::Initializing, None, None),
        )?;
    }

    let mut manager = None;
    let result = async {
        // Start local services (invisible step — fast, no user-facing progress)
        manager = Some(
            ensure_server_running_for_dev_session(
                port,
                status_file.clone(),
                user_env_vars,
                &deployment_name,
            )
            .await?,
        );

        let deployment_name = if deployment_name.starts_with("dep_") {
            AlienManagerClient::new(&format!("http://localhost:{port}"))
                .get_deployment()
                .id(&deployment_name)
                .send()
                .await
                .into_sdk_error()
                .await
                .context(ErrorData::ApiRequestFailed {
                    message: "Failed to read the migrated local deployment".to_string(),
                    url: None,
                })?
                .name
                .clone()
        } else {
            deployment_name.rsplit('/').next().unwrap().to_string()
        };

        // Step 0: Building
        let is_tty = steps.is_enabled();
        if skip_build {
            steps.skip(0, None::<String>);
        } else {
            steps.activate(0, None::<String>);
            if !is_tty {
                eprint!("Building... ");
            }
        }
        let resume = commands::wait_for_resumed_dev_deployment(port, &deployment_name);
        #[cfg(unix)]
        tokio::select! {
            result = resume => result?,
            _ = terminate.recv() => return Ok(()),
            result = tokio::signal::ctrl_c() => {
                result.into_alien_error().context(ErrorData::ServerStartFailed {
                    reason: "Failed to wait for Ctrl+C".to_string(),
                })?;
                return Ok(());
            }
        }
        #[cfg(not(unix))]
        tokio::select! {
            result = resume => result?,
            result = tokio::signal::ctrl_c() => {
                result.into_alien_error().context(ErrorData::ServerStartFailed {
                    reason: "Failed to wait for Ctrl+C".to_string(),
                })?;
                return Ok(());
            }
        }
        let release_id =
            build_and_post_release_simple(&current_dir, port, skip_build, config_file.as_ref())
                .await?;
        if !skip_build {
            steps.complete(0, None::<String>);
            if !is_tty {
                eprintln!("done");
            }
        }

        // Step 1: Deploying — completed in the watch loop when deployment reaches Running
        steps.activate(1, None::<String>);
        if !is_tty {
            eprint!("Starting... ");
        }
        prepare_dev_session_deployment(&deployment_name, port, core_env_vars.clone(), input_values)
            .await?;

        let screen = DevCardScreen::new(steps.live_region());
        let watch = watch_dev_deployments_until_ctrl_c(
            port,
            &deployment_name,
            &release_id,
            status_file.as_ref(),
            &screen,
            &steps,
            1,
        );
        #[cfg(unix)]
        tokio::select! {
            result = watch => result?,
            _ = terminate.recv() => {}
        }
        #[cfg(not(unix))]
        watch.await?;

        Ok::<(), alien_error::AlienError<ErrorData>>(())
    }
    .await;

    let result = match manager {
        Some(manager) => match (result, manager.shutdown().await) {
            (Ok(()), shutdown) => shutdown,
            (Err(error), Ok(())) => Err(error),
            (Err(error), Err(shutdown_error)) => Err(error).context(ErrorData::ServerStartFailed {
                reason: format!("Local manager shutdown also failed: {shutdown_error}"),
            }),
        },
        None => result,
    };

    if let Some(status_file) = &status_file {
        let status = match &result {
            Ok(()) => build_dev_status(port, alien_core::DevStatusState::ShuttingDown, None, None),
            Err(error) => build_dev_status(
                port,
                alien_core::DevStatusState::Error,
                None,
                Some(error.clone().into_generic()),
            ),
        };
        write_dev_status(status_file, &status)?;
    }

    result
}

async fn run_dev_server_only(port: u16, status_file: Option<PathBuf>) -> Result<()> {
    // Register before publishing readiness so a supervisor can signal immediately.
    #[cfg(unix)]
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .into_alien_error()
        .context(ErrorData::ServerStartFailed {
            reason: "Failed to listen for SIGINT".to_string(),
        })?;
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .into_alien_error()
        .context(ErrorData::ServerStartFailed {
            reason: "Failed to listen for SIGTERM".to_string(),
        })?;

    println!(
        "{}",
        contextual_heading(
            "Local Development",
            "server",
            &[("on", &format!("http://localhost:{port}"))],
        )
    );
    if let Some(status_file) = &status_file {
        write_dev_status(
            status_file,
            &build_dev_status(port, alien_core::DevStatusState::Initializing, None, None),
        )?;
    }
    let manager = commands::start_owned_dev_server(port).await?;
    let result = async {
        if let Some(status_file) = &status_file {
            write_dev_status(
                status_file,
                &build_dev_status(port, alien_core::DevStatusState::Ready, None, None),
            )?;
        }

        println!("{}", success_line("Local manager ready."));
        println!(
            "{} {}",
            dim_label("Manager"),
            accent(&format!("http://localhost:{port}"))
        );
        println!(
            "{} run {} for the full local app flow.",
            dim_label("Next"),
            command("alien dev")
        );

        #[cfg(unix)]
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
        #[cfg(not(unix))]
        let signal_result = tokio::signal::ctrl_c().await.into_alien_error().context(
            ErrorData::ServerStartFailed {
                reason: "Failed to wait for Ctrl+C".to_string(),
            },
        );

        #[cfg(not(unix))]
        signal_result?;
        Ok::<(), alien_error::AlienError<ErrorData>>(())
    }
    .await;
    match (result, manager.shutdown().await) {
        (Ok(()), shutdown) => shutdown?,
        (Err(error), Ok(())) => return Err(error),
        (Err(error), Err(shutdown_error)) => {
            return Err(error).context(ErrorData::ServerStartFailed {
                reason: format!("Local manager shutdown also failed: {shutdown_error}"),
            })
        }
    }

    if let Some(status_file) = &status_file {
        write_dev_status(
            status_file,
            &build_dev_status(port, alien_core::DevStatusState::ShuttingDown, None, None),
        )?;
    }

    Ok(())
}

fn deployment_error_message(error: &serde_json::Value) -> Option<String> {
    // For DEPLOYMENT_FAILED errors, extract per-resource root causes
    // instead of the generic "Deployment failed: N resource error(s)..." summary.
    if error.get("code").and_then(|v| v.as_str()) == Some("DEPLOYMENT_FAILED") {
        let details = ui::failed_resources_from_context(error.get("context"));
        if !details.is_empty() {
            return Some(details.join("; "));
        }
    }

    error
        .get("message")
        .and_then(|value| value.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| error.as_str().map(ToOwned::to_owned))
}

async fn watch_dev_deployments_until_ctrl_c(
    port: u16,
    primary_deployment_name: &str,
    initial_release_id: &str,
    status_file: Option<&PathBuf>,
    screen: &DevCardScreen,
    steps: &FixedSteps,
    deploy_step: usize,
) -> Result<()> {
    let mut deploy_step_completed = false;
    let mut last_printed_statuses: std::collections::HashMap<String, alien_core::DeploymentStatus> =
        std::collections::HashMap::new();
    let mut printed_ready_resources: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut printed_non_tty_footer = false;
    let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        tokio::select! {
            result = &mut ctrl_c => {
                result.into_alien_error().context(ErrorData::ServerStartFailed {
                    reason: "Failed to wait for Ctrl+C".to_string(),
                })?;
                return Ok(());
            }
            _ = interval.tick() => {
                let states = fetch_all_dev_deployment_live_states(port).await?;
                let Some(primary_state) = states
                    .iter()
                    .find(|state| state.deployment_name == primary_deployment_name)
                else {
                    continue;
                };

                // A resumed manager may still report the previously installed release.
                // Startup is ready only after this session's release actually converges.
                if primary_state.retry_requested
                    || (!deploy_step_completed
                        && primary_state.status == alien_core::DeploymentStatus::Running
                        && primary_state.current_release_id.as_deref() != Some(initial_release_id))
                {
                    if let Some(status_file) = status_file {
                        write_dev_status(status_file, &build_dev_status(port,
                            alien_core::DevStatusState::Initializing, None, None))?;
                    }
                    continue;
                }

                // Update status file (unchanged — machine-readable contract)
                if let Some(status_file) = status_file {
                    let snapshot = commands::DevDeploymentSnapshot {
                        deployment_id: primary_state.deployment_id.clone(),
                        deployment_name: primary_state.deployment_name.clone(),
                        status: primary_state.status,
                        commands_url: format!("http://localhost:{port}"),
                        resources: primary_state.resources.clone(),
                    };
                    let dev_status_state = if primary_state.status == alien_core::DeploymentStatus::Running {
                        alien_core::DevStatusState::Ready
                    } else {
                        alien_core::DevStatusState::Initializing
                    };
                    write_dev_status(
                        status_file,
                        &build_dev_status(port, dev_status_state, Some(&snapshot), None),
                    )?;
                }

                // Complete the deploy step on first ready
                if !deploy_step_completed && primary_state.status == alien_core::DeploymentStatus::Running {
                    deploy_step_completed = true;
                    steps.complete(deploy_step, None::<String>);
                    if !screen.is_enabled() {
                        eprintln!("done");
                    }
                }

                // Mark deploy step as failed if deployment failed
                if !deploy_step_completed && primary_state.status.is_failed() {
                    deploy_step_completed = true;
                    let error_msg = primary_state.error.as_ref().and_then(deployment_error_message);
                    steps.fail(deploy_step, error_msg.clone());
                    if !screen.is_enabled() {
                        match error_msg {
                            Some(msg) => eprintln!("failed ({msg})"),
                            None => eprintln!("failed"),
                        }
                    }
                }

                // Only render cards after the deploy step is done — avoids
                // overlapping with the FixedSteps spinner.
                if deploy_step_completed {
                    let cards = build_deployment_cards(&states);

                    if screen.is_enabled() {
                        screen.update(&cards);
                    } else {
                        print_deployment_log_updates(
                            &states,
                            &mut last_printed_statuses,
                            &mut printed_ready_resources,
                        );
                        if !printed_non_tty_footer
                            && states
                                .iter()
                                .any(|state| state.status == alien_core::DeploymentStatus::Running)
                        {
                            print_dev_actions_footer_non_tty();
                            printed_non_tty_footer = true;
                        }
                    }
                }
            }
        }
    }
}

fn build_deployment_cards(states: &[commands::DevDeploymentLiveState]) -> Vec<DevDeploymentCard> {
    states
        .iter()
        .map(|state| {
            let mut resource_names = std::collections::BTreeSet::new();
            resource_names.extend(state.resources.keys().cloned());
            if let Some(stack_state) = &state.stack_state {
                resource_names.extend(stack_state.resources.keys().cloned());
            }

            let mut resources: Vec<DevResourceEntry> = resource_names
                .into_iter()
                .map(|name| {
                    let public_resource = state.resources.get(&name);
                    let stack_resource = state
                        .stack_state
                        .as_ref()
                        .and_then(|stack| stack.resources.get(&name));
                    DevResourceEntry {
                        name: name.clone(),
                        url: Some(format_dev_resource_value(
                            &name,
                            public_resource,
                            stack_resource,
                        )),
                    }
                })
                .collect();
            resources.sort_by(|a, b| a.name.cmp(&b.name));

            let error = state.error.as_ref().and_then(deployment_error_message);

            DevDeploymentCard {
                name: state.deployment_name.clone(),
                status: state.status,
                platform: Some(Platform::Local),
                resources,
                error,
            }
        })
        .collect()
}

fn format_dev_resource_value(
    resource_name: &str,
    public_resource: Option<&alien_core::DevResourceInfo>,
    stack_resource: Option<&alien_core::StackResourceState>,
) -> String {
    if let Some(public_resource) = public_resource {
        if resource_name == "worker" && is_local_private_url(&public_resource.url) {
            return "running (private)".to_string();
        }
        return public_resource.url.clone();
    }

    let Some(stack_resource) = stack_resource else {
        return "running".to_string();
    };

    let resource_type = stack_resource.resource_type.to_ascii_lowercase();
    match (resource_type.as_str(), stack_resource.status) {
        ("storage", alien_core::ResourceStatus::Running) => "local filesystem".to_string(),
        (_, alien_core::ResourceStatus::Running) => "running (private)".to_string(),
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

/// Non-TTY: print one line per deployment state transition. Print full resource
/// listing on initial ready, then just status changes afterward.
fn print_deployment_log_updates(
    states: &[commands::DevDeploymentLiveState],
    last_printed: &mut std::collections::HashMap<String, alien_core::DeploymentStatus>,
    printed_ready_resources: &mut std::collections::HashSet<String>,
) {
    for state in states {
        let prev = last_printed.get(&state.deployment_name).copied();
        let changed = prev.map_or(true, |prev| prev != state.status);

        if !changed {
            continue;
        }

        last_printed.insert(state.deployment_name.clone(), state.status);

        if state.status == alien_core::DeploymentStatus::Running
            && printed_ready_resources.insert(state.deployment_name.clone())
        {
            // First time this deployment is ready — print full resource listing
            println!(
                "{}: {}",
                state.deployment_name,
                format_deployment_status(state.status)
            );
            let mut resource_names = std::collections::BTreeSet::new();
            resource_names.extend(state.resources.keys().cloned());
            if let Some(stack_state) = &state.stack_state {
                resource_names.extend(stack_state.resources.keys().cloned());
            }
            for name in resource_names {
                let public_resource = state.resources.get(&name);
                let stack_resource = state
                    .stack_state
                    .as_ref()
                    .and_then(|stack| stack.resources.get(&name));
                println!(
                    "  {}: {}",
                    name,
                    format_dev_resource_value(&name, public_resource, stack_resource)
                );
            }
        } else if state.status.is_failed() {
            let error = state.error.as_ref().and_then(deployment_error_message);
            match error {
                Some(msg) => println!(
                    "{}: {} ({})",
                    state.deployment_name,
                    format_deployment_status(state.status),
                    msg
                ),
                None => println!(
                    "{}: {}",
                    state.deployment_name,
                    format_deployment_status(state.status)
                ),
            }
        } else {
            println!(
                "{}: {}",
                state.deployment_name,
                format_deployment_status(state.status)
            );
        }
    }
}

fn print_dev_actions_footer_non_tty() {
    println!();
    println!(
        "{} {} {}  {} {} {}  {} {} {}",
        command("alien dev release"),
        dim_label("→"),
        dim_label("push changes"),
        command("alien dev deploy"),
        dim_label("→"),
        dim_label("new deployment"),
        dim_label("Ctrl+C"),
        dim_label("→"),
        dim_label("stop")
    );
}

pub async fn run_cli(cli: Cli) -> Result<()> {
    let wants_json_output = cli.wants_json_output();
    let ui_command = match &cli.command {
        Some(Commands::Build(_)) => Some(UiCommandKind::Build),
        Some(Commands::Release(_)) => Some(UiCommandKind::Release),
        _ => None,
    };

    if let Some(dir) = &cli.dir {
        env::set_current_dir(dir)
            .into_alien_error()
            .context(ErrorData::FileOperationFailed {
                operation: "change directory".to_string(),
                file_path: dir.clone(),
                reason: "Failed to change to specified directory".to_string(),
            })?;
    }

    setup_tracing();

    // Handle init command early — it doesn't need execution context
    if let Some(Commands::Init(args)) = cli.command {
        return init_task(args).await;
    }

    // Handle serve command early — it starts a standalone manager and doesn't
    // need the CLI execution context.
    if let Some(Commands::Serve(args)) = cli.command {
        return serve_task(args).await;
    }

    // Handle render command early — it only reads local stack files and writes
    // artifacts; it does not need auth or a manager connection.
    if let Some(Commands::Render(args)) = cli.command {
        return render_task(args).await;
    }

    // Extensions build and test locally, with no manager or account.
    if let Some(Commands::Extensions(args)) = cli.command {
        return extensions_task(args).await;
    }
    // Expanding an alien.toml only reads local files.
    if let Some(Commands::Stack(args)) = cli.command {
        return stack_task(args);
    }

    // Upgrades do not need a project or authentication context.
    if let Some(Commands::Upgrade(args)) = cli.command {
        return upgrade_task(args).await;
    }

    // Handle local operations subcommands (init/check/test/permissions/docs/
    // package) early — they need no manager URL, platform account, or
    // execution context at all. Falls through to normal context resolution
    // for the platform-only subcommands (publish/list/invoke), which
    // `local_operations_task` reports by returning `None`.
    if let Some(Commands::Operations(args)) = &cli.command {
        if let Some(result) = local_operations_task(args).await {
            return result;
        }
    }

    // Handle dev command early — it creates its own execution context.
    if let Some(Commands::Dev(dev_cmd)) = cli.command {
        return handle_dev_command(dev_cmd).await;
    }

    // Config validation is an offline operation. Route it before execution-context
    // resolution so inherited manager settings, missing credentials, and builds
    // without the platform feature cannot turn local validation into an auth error.
    if let Some(Commands::Deploy(args)) = &cli.command {
        if args.validate_only {
            return validate_deploy_config(args);
        }
    }

    // Reported before credentials are resolved, so a missing auth setting can't mask it.
    if let Some(Commands::Vault(args)) = &cli.command {
        args.deployment()?;
    }

    // Connecting to a manager you run doesn't need an execution context.
    #[cfg(feature = "platform")]
    if let Some(Commands::Platform(PlatformCommand::Login(args))) = &cli.command {
        if let Some(url) = &args.manager {
            return login_to_manager(url, args.token.clone()).await;
        }
        // Signing in to alien.dev replaces a saved manager.
        manager_profile::clear()?;
    }
    #[cfg(feature = "platform")]
    if let Some(Commands::Platform(PlatformCommand::Logout(_))) = &cli.command {
        if manager_profile::clear()? {
            println!("{}", ui::success_line("Disconnected from your manager."));
        }
    }

    let saved_manager = if env::var("ALIEN_MANAGER_URL").is_ok() {
        None
    } else {
        manager_profile::load()?
    };
    let ctx = if let Some(profile) = saved_manager {
        ExecutionMode::Standalone {
            server_url: profile.url,
            api_key: cli.api_key.clone().unwrap_or(profile.api_key),
        }
    } else if let Ok(server_url) = env::var("ALIEN_MANAGER_URL") {
        let api_key = cli
            .api_key
            .clone()
            .or_else(|| env::var("ALIEN_API_KEY").ok())
            .ok_or_else(|| {
                AlienError::new(ErrorData::ConfigurationError {
                    message: "Set ALIEN_API_KEY along with ALIEN_MANAGER_URL, or run `alien login --manager <url>`.".to_string(),
                })
            })?;

        ExecutionMode::Standalone {
            server_url,
            api_key,
        }
    } else {
        #[cfg(feature = "platform")]
        {
            ExecutionMode::Platform {
                base_url: cli
                    .base_url
                    .clone()
                    .unwrap_or_else(|| "https://api.alien.dev".to_string()),
                api_key: cli.api_key.clone(),
                no_browser: cli.no_browser,
                workspace: cli.workspace.clone().and_then(normalize_workspace_name),
                project: cli.project.clone().and_then(non_blank),
            }
        }
        #[cfg(not(feature = "platform"))]
        {
            return Err(AlienError::new(ErrorData::ConfigurationError {
                message: "No manager configured. Run `alien login --manager <url>`, or set ALIEN_MANAGER_URL and ALIEN_API_KEY.".to_string(),
            }));
        }
    };

    let run = || async {
        match cli.command {
            None => {
                let current_dir = get_current_dir()?;
                print_cli_banner(&current_dir);
                let mut command = Cli::command();
                command.print_long_help().into_alien_error().context(
                    ErrorData::FileOperationFailed {
                        operation: "write".to_string(),
                        file_path: "stdout".to_string(),
                        reason: "Failed to print CLI help".to_string(),
                    },
                )?;
                println!();
            }
            Some(Commands::Init(_)) => unreachable!("handled before ctx resolution"),
            Some(Commands::Serve(_)) => unreachable!("handled before ctx resolution"),
            Some(Commands::Render(_)) => unreachable!("handled before ctx resolution"),
            Some(Commands::Extensions(_)) => unreachable!("handled before ctx resolution"),
            Some(Commands::Stack(_)) => unreachable!("handled before ctx resolution"),
            Some(Commands::Upgrade(_)) => unreachable!("handled before ctx resolution"),
            Some(Commands::Devices(args)) => devices_task(args, ctx).await?,
            Some(Commands::Approve(args)) => approve_task(args, ctx).await?,
            Some(Commands::Build(args)) => build_command(args).await?,
            Some(Commands::Release(args)) => release_command(args, ctx).await?,
            Some(Commands::Onboard(args)) => onboard_task(args, ctx).await?,
            Some(Commands::Deployments(args)) => deployments_task(args, ctx).await?,
            Some(Commands::Status(args)) => status_task(args, ctx).await?,
            Some(Commands::Logs(args)) => logs_task(args, ctx).await?,
            Some(Commands::Releases(args)) => releases_task(args, ctx).await?,
            Some(Commands::Deploy(args)) => deploy_task(args, ctx).await?,
            Some(Commands::Destroy(args)) => destroy_task(args, ctx).await?,
            Some(Commands::Vault(args)) => vault_remote_task(args, ctx).await?,
            Some(Commands::Tokens(args)) => commands::tokens_task(args, ctx).await?,
            Some(Commands::Commands(args)) => commands_task(args, ctx).await?,
            Some(Commands::Debug(args)) => debug_task(args, ctx).await?,
            Some(Commands::Dev(dev_cmd)) => handle_dev_command(dev_cmd).await?,
            Some(Commands::Whoami(args)) => whoami_task(args, ctx).await?,
            #[cfg(feature = "platform")]
            Some(Commands::Platform(command)) => match command {
                PlatformCommand::Login(args) => login_task(args, ctx).await?,
                PlatformCommand::Logout(args) => logout_task(args).await?,
                PlatformCommand::Workspaces(args) => workspace_task(args, ctx).await?,
                PlatformCommand::Projects(args) => project_task(args, ctx).await?,
                PlatformCommand::Link(args) => link_task(args, ctx).await?,
                PlatformCommand::Unlink(args) => unlink_task(args).await?,
            },
            #[cfg(feature = "platform")]
            Some(Commands::Managers(args)) => managers_task(args, ctx).await?,
            Some(Commands::Operations(args)) => operations_task(args, ctx).await?,
            #[cfg(feature = "platform")]
            Some(Commands::AccessRequests(args)) => access_requests_task(args, ctx).await?,
            #[cfg(feature = "platform")]
            Some(Commands::Packages(args)) => packages_task(args, ctx).await?,
            #[cfg(feature = "platform")]
            Some(Commands::DeploymentGroups(args)) => customers_task(args, ctx).await?,
            #[cfg(feature = "platform")]
            Some(Commands::Domains(args)) => domains_task(args, ctx).await?,
            #[cfg(feature = "platform")]
            Some(Commands::ApiKeys(args)) => api_keys_task(args, ctx).await?,
            #[cfg(feature = "platform")]
            Some(Commands::Examples(args)) => examples_task(args, ctx)?,
            #[cfg(feature = "platform")]
            Some(Commands::Usage(args)) => usage_task(args, ctx).await?,
        }

        Ok(())
    };

    if let Some(event_bus) = event_bus_for_command(ui_command, wants_json_output) {
        event_bus.run(run).await
    } else {
        run().await
    }
}

/// Selects the process-wide TLS provider: aws-lc-rs, which prefers hybrid key exchange.
/// Idempotent; the binary calls this before any TLS client is built.
pub fn install_tls_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}
