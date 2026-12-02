use crate::error::{ErrorData, Result};
use crate::execution_context::ExecutionMode;
use crate::output::{can_prompt, print_json, prompt_line, prompt_text};
use crate::ui::{accent, command, contextual_heading, dim_label, success_line, FixedSteps};
use alien_cli_common::SetupItem;
use alien_core::{
    deployer_secret_value_refusal, is_deployer_secret_input, Platform, Stack, StackInputDefinition,
    StackInputKind, StackInputProvider,
};
use alien_error::{AlienError, Context, IntoAlienError};
use alien_platform_api::types::CreateSetupLinkRequestAllowedItem;
use clap::Parser;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::str::FromStr;

#[derive(Parser, Debug, Clone)]
#[command(
    about = "Onboard a customer and get the setup command to send them",
    long_about = "Create a deployment group for a customer and print what their admin runs to set up the deployment: a setup link, a Helm install command for Kubernetes, or a CLI command."
)]
pub struct OnboardArgs {
    /// Customer name
    #[arg(value_name = "NAME")]
    pub name: Option<String>,

    /// Stable customer identifier used by your application. Defaults to a URL-safe form of NAME.
    #[arg(long)]
    pub external_id: Option<String>,

    /// Customer infrastructure to include in the setup link
    #[arg(
        long = "setup-items",
        value_delimiter = ',',
        default_value = "application"
    )]
    pub setup_items: Vec<SetupItem>,

    /// Email address (jane@acme.com) or domain (@acme.com) that may open the setup link. Repeat for each.
    /// The link asks for the person's email and a code sent to it.
    /// Platform setup links only. Asked for in a terminal; required with --json or outside a
    /// terminal, unless --airgapped.
    #[arg(
        long = "allow",
        value_name = "EMAIL|@DOMAIN",
        value_parser = parse_allowed_entry,
        conflicts_with = "airgapped"
    )]
    pub allowed: Vec<CreateSetupLinkRequestAllowedItem>,

    /// HTTPS destination when the customer leaves or finishes setup (maximum 2048 characters).
    #[arg(long, value_parser = parse_setup_link_url, conflicts_with = "airgapped")]
    pub return_url: Option<String>,

    /// HTTPS destination for expired or unavailable links. Must authenticate the user before minting a new link.
    #[arg(long, value_parser = parse_setup_link_url, conflicts_with = "airgapped")]
    pub refresh_url: Option<String>,

    /// Maximum number of deployments for this customer
    #[arg(long, default_value = "100")]
    pub max_deployments: u64,

    /// Output in JSON format (for scripting)
    #[arg(long)]
    pub json: bool,

    /// Plain environment variables for deployments created from this link (KEY=VALUE or KEY=VALUE:target1,target2)
    #[arg(long = "env")]
    pub env_vars: Vec<String>,

    /// Secret environment variables for deployments created from this link (KEY=VALUE or KEY=VALUE:target1,target2)
    #[arg(long = "secret")]
    pub secret_vars: Vec<String>,

    /// Stack input value provided before creating the deployment link (id=value)
    #[arg(long = "input")]
    pub input_values: Vec<String>,

    /// Secret stack input value provided before creating the deployment link (id=value)
    #[arg(long = "secret-input")]
    pub secret_input_values: Vec<String>,

    /// Platforms this deployment link can create deployments for (comma-separated). Defaults to every platform in the active release.
    #[arg(long = "platforms", alias = "platform", value_delimiter = ',')]
    pub platforms: Vec<String>,

    /// Public subdomain to reserve for deployments created from this link.
    #[arg(long)]
    pub subdomain: Option<String>,

    /// The environment can't reach your manager: register its deployment now.
    /// The site keeps it up to date with `alien-deploy sync`.
    #[arg(long)]
    pub airgapped: bool,
}

fn parse_setup_link_url(value: &str) -> std::result::Result<String, String> {
    if value.encode_utf16().count() > 2048 {
        return Err("URL must be at most 2048 characters".to_string());
    }
    let url = url::Url::parse(value).map_err(|_| "Enter a valid HTTPS URL".to_string())?;
    if url.scheme() != "https" || url.host_str().is_none() {
        return Err("URL must use HTTPS".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URL must not contain embedded credentials".to_string());
    }
    Ok(value.to_string())
}

// Entries are case-insensitive; the API stores them lowercased.
fn parse_allowed_entry(
    value: &str,
) -> std::result::Result<CreateSetupLinkRequestAllowedItem, String> {
    let value = value.to_lowercase();
    // The generated parser's pattern error quotes its regex. Check the spec's
    // maxLength (254) here so that reason stays readable, and give every other
    // refusal a plain message.
    if value.chars().count() > 254 {
        return Err("Enter an email address or domain of at most 254 characters".to_string());
    }
    value
        .parse()
        .map_err(|_| "Enter an email address (jane@acme.com) or a domain (@acme.com)".to_string())
}

/// Parses one answer to the "who can open the link" prompt: entries separated by spaces, commas
/// or semicolons, each an email address or an @domain.
fn parse_allowed_answer(
    answer: &str,
) -> std::result::Result<Vec<CreateSetupLinkRequestAllowedItem>, String> {
    let entries = answer
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .filter(|entry| !entry.is_empty())
        .map(|entry| parse_allowed_entry(entry).map_err(|reason| format!("{entry}: {reason}")))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if entries.is_empty() {
        return Err(
            "Enter at least one email address (jane@acme.com) or domain (@acme.com)".to_string(),
        );
    }
    Ok(entries)
}

/// Asks who may open the setup link until the answer holds only valid entries. There is no
/// default: the list decides who can open the link.
fn prompt_allowed() -> Result<Vec<CreateSetupLinkRequestAllowedItem>> {
    loop {
        let Some(answer) = prompt_line("Who can open the link (emails or @domains)", None)? else {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "allow".to_string(),
                message: "Input ended before anyone was named. Pass --allow with each email or domain that may open the setup link.".to_string(),
            }));
        };
        match parse_allowed_answer(&answer) {
            Ok(entries) => return Ok(entries),
            Err(reason) => eprintln!("{reason}"),
        }
    }
}

pub async fn onboard_task(args: OnboardArgs, ctx: ExecutionMode) -> Result<()> {
    let name = if let Some(ref name) = args.name {
        name.clone()
    } else if args.json || !can_prompt() {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message:
                "Customer name is required in non-interactive mode. Pass `alien onboard <name>`."
                    .to_string(),
        }));
    } else {
        prompt_text("Customer name", None)?
    };

    match ctx {
        #[cfg(feature = "platform")]
        ExecutionMode::Platform { .. } => onboard_platform(args, ctx, name).await,
        _ => onboard_standalone(args, ctx, name).await,
    }
}

/// Platform mode: use Platform API directly to get deployment link.
#[cfg(feature = "platform")]
async fn onboard_platform(mut args: OnboardArgs, ctx: ExecutionMode, name: String) -> Result<()> {
    use alien_platform_api::SdkResultExt;

    if args.allowed.is_empty() && !args.airgapped {
        if args.json || !can_prompt() {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "allow".to_string(),
                message: "Required with --json or outside a terminal: pass --allow with each email (jane@acme.com) or domain (@acme.com) that may open the setup link, or --airgapped for an environment that can't reach your manager.".to_string(),
            }));
        }
        args.allowed = prompt_allowed()?;
    }

    let cli_variables = crate::parse_env_and_secret_vars(&args.env_vars, &args.secret_vars)?;
    let setup_environment_variables = platform_setup_environment_variables(&cli_variables)?;

    let (project_id, _project_link) = ctx.resolve_project(None, !args.json).await?;
    let workspace = ctx.resolve_platform_workspace_context(!args.json).await?;
    let client = ctx.sdk_client().await?;
    let available_setup =
        fetch_available_setup(&client, workspace.query.as_deref(), &project_id).await?;
    validate_setup_items(&args.setup_items, &available_setup.items)?;
    let includes_application = args.setup_items.contains(&SetupItem::Application);
    let release_inputs = if includes_application {
        fetch_active_release_stack_inputs(&client, workspace.query.as_deref(), &project_id).await?
    } else {
        ActiveReleaseStackInputs {
            supported_platforms: available_setup.supported_platforms,
            inputs_by_platform: Vec::new(),
        }
    };
    let selected_platforms = select_onboard_platforms(
        &args.platforms,
        &release_inputs.supported_platforms,
        args.json,
    )?;
    if args.airgapped && selected_platforms != [Platform::Kubernetes] {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "platforms".to_string(),
            message: "Air-gapped environments run on Kubernetes: pass --platforms kubernetes"
                .to_string(),
        }));
    }
    let developer_inputs = developer_inputs_for_platforms(&release_inputs, &selected_platforms);
    let input_args = airgapped_or_group_inputs(&args, &release_inputs, &selected_platforms)?;
    let stack_input_values = collect_stack_input_values(
        &developer_inputs,
        &input_args.group_inputs,
        &input_args.group_secret_inputs,
        &selected_platforms,
        args.json,
    )?;
    let public_subdomain = args
        .subdomain
        .as_deref()
        .map(validate_public_subdomain)
        .transpose()?;
    let deployment_group_name = customer_environment_name(&name);
    let external_id = args
        .external_id
        .clone()
        .unwrap_or_else(|| deployment_group_name.clone());

    if !args.json {
        let platforms_label = selected_platforms
            .iter()
            .map(|platform| platform.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "{}",
            contextual_heading("Onboarding", &name, &[("platforms", &platforms_label)])
        );
        print_required_developer_inputs(&developer_inputs);
    }
    let steps = if args.json {
        None
    } else {
        let steps = FixedSteps::new(&["Prepare customer environment", "Generate setup link"]);
        steps.activate(0, Some(name.clone()));
        Some(steps)
    };

    // Ensure the Project + external ID Deployment Group and issue its setup
    // token through one retry-safe API operation. A retry reuses the same
    // customer environment instead of creating duplicate groups.
    let mut create_setup_link = client.create_setup_link();
    if let Some(workspace_query) = workspace.query.as_deref() {
        let workspace_param =
            alien_platform_api::types::CreateSetupLinkWorkspace::try_from(workspace_query)
                .map_err(|e| {
                    AlienError::new(ErrorData::ValidationError {
                        field: "workspace".to_string(),
                        message: format!("Invalid workspace: {}", e),
                    })
                })?;
        create_setup_link = create_setup_link.workspace(&workspace_param);
    }

    let held_plan = held_values_plan(&cli_variables, &developer_inputs, &stack_input_values)?;
    let setup_link_body = alien_platform_api::types::CreateSetupLinkRequest {
            deployment_setup_config: Some(platform_onboard_deployment_setup_config(
                setup_environment_variables,
                &selected_platforms,
                public_subdomain.as_deref(),
                &name,
                includes_application,
            )?),
            return_url: args.return_url.clone(),
            refresh_url: args.refresh_url.clone(),
            allowed: args.allowed.clone(),
            description: None,
            entry_point: None,
            expires_at: None,
            external_id: external_id.clone().try_into().map_err(|e| {
                AlienError::new(ErrorData::ValidationError {
                    field: "external-id".to_string(),
                    message: format!("{}", e),
                })
            })?,
            input_values: Some(stack_input_values),
            max_deployments: std::num::NonZeroU64::new(args.max_deployments)
                .unwrap_or(std::num::NonZeroU64::new(100).unwrap()),
            recovery_deployment_group_id: None,
            name: deployment_group_name.try_into().map_err(|e| {
                AlienError::new(ErrorData::ValidationError {
                    field: "name".to_string(),
                    message: format!("{}", e),
                })
            })?,
            project: project_id.clone().try_into().map_err(|e| {
                AlienError::new(ErrorData::ValidationError {
                    field: "project".to_string(),
                    message: format!("{}", e),
                })
            })?,
            setup_items: Some(
                args.setup_items
                    .iter()
                    .map(|item| Ok(alien_platform_api::types::DeploymentSetupItemSelection {
                    item: match item {
                        SetupItem::Application => alien_platform_api::types::DeploymentSetupItemSelectionItem::Deployment,
                        SetupItem::Models => alien_platform_api::types::DeploymentSetupItemSelectionItem::Models,
                        SetupItem::Keys => alien_platform_api::types::DeploymentSetupItemSelectionItem::Keys,
                        SetupItem::Storage => alien_platform_api::types::DeploymentSetupItemSelectionItem::Bucket,
                        SetupItem::Registry => alien_platform_api::types::DeploymentSetupItemSelectionItem::Registry,
                        SetupItem::Sandbox => {
                            return Err(AlienError::new(ErrorData::ValidationError {
                                field: "setup-item".to_string(),
                                message: "The platform no longer offers remote sandbox configuration."
                                    .to_string(),
                            }))
                        }
                    },
                    provider_allowlist: Vec::new(),
                    release_channel: None,
                    required: true,
                    }))
                    .collect::<Result<Vec<_>>>()?
                    .into(),
            ),
    };

    let held_response = match held_plan {
        Some(plan) => {
            create_setup_link_with_held_values(
                &client,
                &workspace.name,
                &setup_link_body,
                &plan,
                &selected_platforms,
            )
            .await?
        }
        None => None,
    };
    let response = match held_response {
        Some(response) => response,
        None => create_setup_link
            .body(setup_link_body)
            .send()
            .await
            .into_sdk_error()
            .context(ErrorData::ApiRequestFailed {
                message: "Failed to create customer setup link".to_string(),
                url: None,
            })?
            .into_inner(),
    };

    let deployment_group_id = response.deployment_group.id.clone();

    if args.airgapped {
        drop(steps);
        let group_name = customer_environment_name(&name);
        let (manager_url, signing_key, cli_name) =
            airgapped_manager(&ctx.base_url(), &response.token).await?;
        return register_airgapped(
            &args,
            &manager_url,
            &manager_url,
            &name,
            &group_name,
            &response.token,
            &signing_key,
            Some(&cli_name),
            input_args.deployment_values,
        )
        .await;
    }

    if let Some(steps) = &steps {
        steps.complete(0, Some(deployment_group_id.clone()));
        steps.activate(1, Some("Generating deployment link".to_string()));
    }

    let deployment_link = response.deployment_link.clone();
    let allowed = args
        .allowed
        .iter()
        .map(|entry| entry.as_str())
        .collect::<Vec<_>>();

    if args.json {
        print_json(&serde_json::json!({
            "deploymentGroupId": deployment_group_id,
            "name": name,
            "externalId": external_id,
            "deploymentLink": deployment_link,
            "allowed": allowed,
            "expiresAt": response.expires_at,
            "setupItems": args.setup_items.iter().map(|item| item.cli_name()).collect::<Vec<_>>(),
            "readiness": "setup_pending",
            "nextAction": "Share deploymentLink with the customer's admin. It asks for an email that matches allowed and a code sent to that address. Then run `alien deployments ls` to check readiness.",
            "maxDeployments": args.max_deployments,
            "platforms": selected_platforms.iter().map(|platform| platform.as_str()).collect::<Vec<_>>(),
            "subdomain": public_subdomain,
        }))?;
        return Ok(());
    }

    if let Some(steps) = &steps {
        steps.complete(1, Some("Deployment link ready".to_string()));
    }
    drop(steps);

    println!("{}", success_line("Ready to deploy."));
    println!("{} {}", dim_label("Customer"), name);
    println!();
    println!(
        "{}",
        dim_label("Share this link with the customer's admin:")
    );
    println!("  {}", accent(&deployment_link));
    println!(
        "{}",
        dim_label("It asks for their email and a code sent to it. It opens for:")
    );
    println!("  {}", allowed.join(", "));
    println!(
        "{} {}",
        dim_label("Expires"),
        response.expires_at.format("%Y-%m-%d %H:%M UTC")
    );
    println!();
    println!(
        "{} {}",
        dim_label("Next"),
        command("wait for customer setup, then run alien deployments ls")
    );

    Ok(())
}

struct ActiveReleaseStackInputs {
    supported_platforms: Vec<Platform>,
    inputs_by_platform: Vec<(Platform, Vec<StackInputDefinition>)>,
}

#[cfg(feature = "platform")]
struct AvailableSetup {
    items: Vec<SetupItem>,
    supported_platforms: Vec<Platform>,
}

#[cfg(feature = "platform")]
async fn fetch_available_setup(
    client: &alien_platform_api::Client,
    workspace_query: Option<&str>,
    project_id: &str,
) -> Result<AvailableSetup> {
    use alien_platform_api::types::DeploymentLinkSetupResponseSetupItemsItem;
    use alien_platform_api::SdkResultExt;

    let mut request = client
        .get_project_deployment_link_setup()
        .id_or_name(project_id);
    if let Some(workspace_query) = workspace_query {
        request = request.workspace(workspace_query);
    }
    let setup = request
        .send()
        .await
        .into_sdk_error()
        .context(ErrorData::ApiRequestFailed {
            message: "Failed to fetch available customer infrastructure".to_string(),
            url: None,
        })?;

    let items = setup
        .setup_items
        .iter()
        .map(|item| match item {
            DeploymentLinkSetupResponseSetupItemsItem::Deployment => SetupItem::Application,
            DeploymentLinkSetupResponseSetupItemsItem::Models => SetupItem::Models,
            DeploymentLinkSetupResponseSetupItemsItem::Keys => SetupItem::Keys,
            DeploymentLinkSetupResponseSetupItemsItem::Bucket => SetupItem::Storage,
            DeploymentLinkSetupResponseSetupItemsItem::Registry => SetupItem::Registry,
        })
        .collect();
    let supported_platforms = setup
        .supported_platforms
        .iter()
        .map(|platform| Platform::from_str(&platform.to_string()))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|message| {
            AlienError::new(ErrorData::ValidationError {
                field: "project.setup".to_string(),
                message,
            })
        })?;
    Ok(AvailableSetup {
        items,
        supported_platforms,
    })
}

#[cfg(feature = "platform")]
fn validate_setup_items(requested: &[SetupItem], available: &[SetupItem]) -> Result<()> {
    if requested.is_empty() {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "setup-items".to_string(),
            message: "Select at least one of application, models, keys, storage, or registry."
                .to_string(),
        }));
    }
    for item in requested {
        if !available.contains(item) {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "setup-items".to_string(),
                message: format!(
                    "{} is not configured for this Project. Configure it in the Dashboard before creating the setup link.",
                    item.cli_name()
                ),
            }));
        }
    }
    Ok(())
}

#[cfg(feature = "platform")]
fn platform_onboard_deployment_setup_config(
    environment_variables: Vec<alien_platform_api::types::EnvironmentVariableConfig>,
    platforms: &[Platform],
    public_subdomain: Option<&str>,
    customer_name: &str,
    includes_application: bool,
) -> Result<alien_platform_api::types::DeploymentSetupConfigInput> {
    use alien_platform_api::types;

    let public_subdomain = public_subdomain
        .map(|value| {
            value
                .parse::<types::DeploymentSetupConfigInputPublicSubdomain>()
                .map_err(|error| {
                    AlienError::new(ErrorData::ValidationError {
                        field: "subdomain".to_string(),
                        message: format!("Invalid public subdomain '{value}': {error}"),
                    })
                })
        })
        .transpose()?;

    let allowed_platforms = if platforms.is_empty() {
        vec![
            types::DeploymentSetupConfigInputPolicyAllowedPlatformsItem::Aws,
            types::DeploymentSetupConfigInputPolicyAllowedPlatformsItem::Gcp,
            types::DeploymentSetupConfigInputPolicyAllowedPlatformsItem::Azure,
            types::DeploymentSetupConfigInputPolicyAllowedPlatformsItem::Kubernetes,
            types::DeploymentSetupConfigInputPolicyAllowedPlatformsItem::Machines,
            types::DeploymentSetupConfigInputPolicyAllowedPlatformsItem::Local,
        ]
    } else {
        platforms
            .iter()
            .map(platform_to_setup_policy_platform)
            .collect::<Result<Vec<_>>>()
            .expect("selected onboarding platforms are validated before setup config creation")
    };

    let mut metadata = serde_json::Map::new();
    metadata.insert(
        "customerName".to_string(),
        serde_json::Value::String(customer_name.to_string()),
    );

    Ok(types::DeploymentSetupConfigInput {
        metadata: Some(types::DeploymentSetupMetadata(metadata)),
        public_subdomain,
        validated_release_selection: None,
        policy: Some(types::DeploymentSetupConfigInputPolicy {
            configuration_profile: None,
            allow_release_pinning: None,
            allowed_ai_providers: Vec::new(),
            allowed_platforms,
            allowed_kubernetes_base_platforms: vec![
                types::DeploymentSetupConfigInputPolicyAllowedKubernetesBasePlatformsItem::Aws,
                types::DeploymentSetupConfigInputPolicyAllowedKubernetesBasePlatformsItem::Gcp,
                types::DeploymentSetupConfigInputPolicyAllowedKubernetesBasePlatformsItem::Azure,
                types::DeploymentSetupConfigInputPolicyAllowedKubernetesBasePlatformsItem::OnPrem,
            ],
            allowed_kubernetes_cluster_sources: vec![
                types::KubernetesClusterSource::Create,
                types::KubernetesClusterSource::Existing,
            ],
            allowed_setup_methods: vec![
                types::DeploymentSetupMethod::Cloudformation,
                types::DeploymentSetupMethod::GoogleOauth,
                types::DeploymentSetupMethod::Terraform,
                types::DeploymentSetupMethod::Helm,
                types::DeploymentSetupMethod::Cli,
                types::DeploymentSetupMethod::Manual,
            ],
            stack_settings: Some(types::DeploymentSetupStackSettingsPolicy {
                allow_custom_registry: Some(true),
                allow_external_bindings: Some(true),
                allowed_deployment_models: vec![
                    types::DeploymentSetupStackSettingsPolicyAllowedDeploymentModelsItem::Push,
                    types::DeploymentSetupStackSettingsPolicyAllowedDeploymentModelsItem::Pull,
                    types::DeploymentSetupStackSettingsPolicyAllowedDeploymentModelsItem::Airgapped,
                ],
                // A link with only capabilities installs a built-in package that registers no
                // network, telemetry off, approval-required updates and heartbeats on. Allowing
                // any other mode lets the setup request one that package does not accept.
                allowed_heartbeats_modes: if includes_application {
                    vec![
                        types::DeploymentSetupStackSettingsPolicyAllowedHeartbeatsModesItem::On,
                        types::DeploymentSetupStackSettingsPolicyAllowedHeartbeatsModesItem::Off,
                    ]
                } else {
                    vec![types::DeploymentSetupStackSettingsPolicyAllowedHeartbeatsModesItem::On]
                },
                allowed_network_modes: if includes_application {
                    vec![
                        types::DeploymentSetupStackSettingsPolicyAllowedNetworkModesItem::None,
                        types::DeploymentSetupStackSettingsPolicyAllowedNetworkModesItem::Create,
                        types::DeploymentSetupStackSettingsPolicyAllowedNetworkModesItem::Default,
                        types::DeploymentSetupStackSettingsPolicyAllowedNetworkModesItem::Byo,
                    ]
                } else {
                    vec![types::DeploymentSetupStackSettingsPolicyAllowedNetworkModesItem::None]
                },
                allowed_telemetry_modes: if includes_application {
                    vec![
                        types::DeploymentSetupStackSettingsPolicyAllowedTelemetryModesItem::Off,
                        types::DeploymentSetupStackSettingsPolicyAllowedTelemetryModesItem::Auto,
                        types::DeploymentSetupStackSettingsPolicyAllowedTelemetryModesItem::ApprovalRequired,
                    ]
                } else {
                    vec![types::DeploymentSetupStackSettingsPolicyAllowedTelemetryModesItem::Off]
                },
                allowed_updates_modes: if includes_application {
                    vec![
                        types::DeploymentSetupStackSettingsPolicyAllowedUpdatesModesItem::Auto,
                        types::DeploymentSetupStackSettingsPolicyAllowedUpdatesModesItem::ApprovalRequired,
                    ]
                } else {
                    vec![types::DeploymentSetupStackSettingsPolicyAllowedUpdatesModesItem::ApprovalRequired]
                },
                defaults: None,
            }),
        }),
        environment_variables,
    })
}

#[cfg(feature = "platform")]
fn validate_public_subdomain(value: &str) -> Result<String> {
    let valid = !value.is_empty()
        && value.len() <= 63
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');

    if valid {
        Ok(value.to_string())
    } else {
        Err(AlienError::new(ErrorData::ValidationError {
            field: "subdomain".to_string(),
            message: "Subdomain must be 1-63 characters of lowercase letters, numbers, or hyphens, and cannot start or end with a hyphen.".to_string(),
        }))
    }
}

#[cfg(feature = "platform")]
fn platform_to_setup_policy_platform(
    platform: &Platform,
) -> Result<alien_platform_api::types::DeploymentSetupConfigInputPolicyAllowedPlatformsItem> {
    use alien_platform_api::types::DeploymentSetupConfigInputPolicyAllowedPlatformsItem;

    match platform {
        Platform::Aws => Ok(DeploymentSetupConfigInputPolicyAllowedPlatformsItem::Aws),
        Platform::Gcp => Ok(DeploymentSetupConfigInputPolicyAllowedPlatformsItem::Gcp),
        Platform::Azure => Ok(DeploymentSetupConfigInputPolicyAllowedPlatformsItem::Azure),
        Platform::Kubernetes => Ok(DeploymentSetupConfigInputPolicyAllowedPlatformsItem::Kubernetes),
        Platform::Machines => Ok(DeploymentSetupConfigInputPolicyAllowedPlatformsItem::Machines),
        Platform::Local => Ok(DeploymentSetupConfigInputPolicyAllowedPlatformsItem::Local),
        Platform::Test => Err(AlienError::new(ErrorData::ValidationError {
            field: "platforms".to_string(),
            message: "`test` is not a deployment-link platform. Use aws, gcp, azure, kubernetes, machines, or local.".to_string(),
        })),
    }
}

#[cfg(feature = "platform")]
async fn fetch_active_release_stack_inputs(
    client: &alien_platform_api::Client,
    workspace_query: Option<&str>,
    project_id: &str,
) -> Result<ActiveReleaseStackInputs> {
    use alien_platform_api::SdkResultExt;

    let mut request = client.list_releases();
    if let Some(workspace_query) = workspace_query {
        request = request.workspace(workspace_query);
    }

    let releases = request
        .project(project_id)
        .limit(std::num::NonZeroU64::new(1).expect("1 is non-zero"))
        .send()
        .await
        .into_sdk_error()
        .context(ErrorData::ApiRequestFailed {
            message: "Failed to fetch active release stack inputs".to_string(),
            url: None,
        })?;

    let Some(release) = releases.items.first() else {
        return Ok(ActiveReleaseStackInputs {
            supported_platforms: Vec::new(),
            inputs_by_platform: Vec::new(),
        });
    };

    let Some(stack_by_platform) = release.stack.as_ref() else {
        return Ok(ActiveReleaseStackInputs {
            supported_platforms: Vec::new(),
            inputs_by_platform: Vec::new(),
        });
    };

    let stack_values = [
        (Platform::Aws, stack_by_platform.aws.as_ref()),
        (Platform::Gcp, stack_by_platform.gcp.as_ref()),
        (Platform::Azure, stack_by_platform.azure.as_ref()),
        (Platform::Kubernetes, stack_by_platform.kubernetes.as_ref()),
        (Platform::Machines, stack_by_platform.machines.as_ref()),
        (Platform::Local, stack_by_platform.local.as_ref()),
    ];
    active_release_stack_inputs_from_values(&stack_values)
}

fn active_release_stack_inputs_from_values(
    stack_values: &[(Platform, Option<&serde_json::Value>)],
) -> Result<ActiveReleaseStackInputs> {
    let mut inputs_by_platform = Vec::new();
    for (platform, stack_value) in stack_values
        .iter()
        .filter_map(|(platform, stack)| stack.map(|stack_value| (platform, stack_value)))
    {
        let stack: Stack = serde_json::from_value(stack_value.clone()).map_err(|error| {
            AlienError::new(ErrorData::ValidationError {
                field: "release.stack".to_string(),
                message: format!("Failed to parse release stack input metadata: {error}"),
            })
        })?;
        inputs_by_platform.push((platform.clone(), stack.inputs));
    }

    Ok(ActiveReleaseStackInputs {
        supported_platforms: inputs_by_platform
            .iter()
            .map(|(platform, _)| platform.clone())
            .collect(),
        inputs_by_platform,
    })
}

fn select_onboard_platforms(
    requested: &[String],
    supported: &[Platform],
    json: bool,
) -> Result<Vec<Platform>> {
    if requested.is_empty() && supported.is_empty() {
        return Ok(Vec::new());
    }

    let default = supported
        .iter()
        .map(|platform| platform.as_str())
        .collect::<Vec<_>>()
        .join(",");

    let raw_platforms = if !requested.is_empty() {
        requested.to_vec()
    } else if !json && can_prompt() && supported.len() > 1 {
        prompt_text("Platforms", Some(&default))?
            .split(',')
            .map(str::trim)
            .filter(|platform| !platform.is_empty())
            .map(ToString::to_string)
            .collect()
    } else {
        supported
            .iter()
            .map(|platform| platform.as_str().to_string())
            .collect()
    };

    let mut selected = Vec::new();
    for raw in raw_platforms {
        let platform = Platform::from_str(&raw).map_err(|message| {
            AlienError::new(ErrorData::ValidationError {
                field: "platforms".to_string(),
                message,
            })
        })?;
        platform_to_setup_policy_platform(&platform)?;
        if !supported.is_empty() && !supported.contains(&platform) {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "platforms".to_string(),
                message: format!(
                    "Platform '{}' is not in the active release. Available platforms: {}.",
                    platform.as_str(),
                    supported
                        .iter()
                        .map(|platform| platform.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            }));
        }
        if !selected.contains(&platform) {
            selected.push(platform);
        }
    }

    if selected.is_empty() {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "platforms".to_string(),
            message: "Select at least one platform for the deployment link.".to_string(),
        }));
    }

    Ok(selected)
}

fn developer_inputs_for_platforms(
    release_inputs: &ActiveReleaseStackInputs,
    platforms: &[Platform],
) -> Vec<StackInputDefinition> {
    inputs_for_platforms(release_inputs, platforms, |input| {
        input.provided_by.contains(&StackInputProvider::Developer)
    })
}

/// Inputs only the deployer answers. A connected install answers them on its
/// setup page; an air-gapped site has none, so onboarding answers them.
fn deployer_only_inputs_for_platforms(
    release_inputs: &ActiveReleaseStackInputs,
    platforms: &[Platform],
) -> Vec<StackInputDefinition> {
    inputs_for_platforms(release_inputs, platforms, |input| {
        input.provided_by.contains(&StackInputProvider::Deployer)
            && !input.provided_by.contains(&StackInputProvider::Developer)
    })
}

fn inputs_for_platforms(
    release_inputs: &ActiveReleaseStackInputs,
    platforms: &[Platform],
    include: impl Fn(&StackInputDefinition) -> bool,
) -> Vec<StackInputDefinition> {
    let selected = if platforms.is_empty() {
        &release_inputs.supported_platforms
    } else {
        platforms
    };
    let mut inputs_by_id = HashMap::new();
    for (platform, inputs) in &release_inputs.inputs_by_platform {
        if !selected.contains(platform) {
            continue;
        }
        for input in inputs {
            if !include(input) && !input.controls_input(inputs, &include) {
                continue;
            }
            if input
                .platforms
                .as_ref()
                .is_some_and(|input_platforms| !input_platforms.contains(platform))
                && !input.controls_input(inputs, &include)
            {
                continue;
            }
            inputs_by_id
                .entry(input.id.clone())
                .or_insert(input.clone());
        }
    }
    let mut inputs = inputs_by_id.into_values().collect::<Vec<_>>();
    inputs.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));
    inputs
}

/// `--input` / `--secret-input` for an air-gapped site, split by who answers
/// each input: deployer inputs register with the site's deployment, the rest
/// stay with its deployment group like any other link.
#[derive(Debug, Default, PartialEq)]
struct AirgappedInputArgs {
    group_inputs: Vec<String>,
    group_secret_inputs: Vec<String>,
    deployment_values: serde_json::Map<String, serde_json::Value>,
}

fn split_airgapped_inputs(
    platforms: &[Platform],
    deployer_inputs: &[StackInputDefinition],
    input_values: &[String],
    secret_input_values: &[String],
    json: bool,
) -> Result<AirgappedInputArgs> {
    let mut split = AirgappedInputArgs::default();
    let mut raw_values = HashMap::new();
    for (arg, flag) in input_values.iter().map(|arg| (arg, "--input")).chain(
        secret_input_values
            .iter()
            .map(|arg| (arg, "--secret-input")),
    ) {
        let (id, value) = parse_stack_input_arg(arg, flag)?;
        let is_deployer_only = deployer_inputs.iter().any(|input| {
            input.id == id
                && input.provided_by.contains(&StackInputProvider::Deployer)
                && !input.provided_by.contains(&StackInputProvider::Developer)
        });
        if !is_deployer_only {
            if flag == "--input" {
                split.group_inputs.push(arg.clone());
            } else {
                split.group_secret_inputs.push(arg.clone());
            }
        }
        raw_values.insert(id, value);
    }
    let mut ordered: Vec<_> = deployer_inputs
        .iter()
        .filter(|input| {
            input.provided_by.contains(&StackInputProvider::Deployer)
                && !input.provided_by.contains(&StackInputProvider::Developer)
        })
        .collect();
    ordered.sort_by_key(|input| input.when.is_some());
    for input in ordered {
        if !raw_input_applies(input, deployer_inputs, &raw_values, platforms) {
            continue;
        }
        if is_deployer_secret_input(input) {
            if raw_values.contains_key(&input.id) {
                return Err(AlienError::new(ErrorData::ValidationError {
                    field: "input".to_string(),
                    message: deployer_secret_value_refusal(&input.label),
                }));
            }
            continue;
        }
        if !raw_values.contains_key(&input.id)
            && input.required
            && input.default.is_none()
            && !input.is_generated()
        {
            if json || !can_prompt() {
                return Err(AlienError::new(ErrorData::ValidationError {
                    field: "input".into(),
                    message: format!("Missing deployer input: {}. An air-gapped site has no setup page to answer it: pass --input {}=...", input.label, input.id),
                }));
            }
            raw_values.insert(
                input.id.clone(),
                prompt_text(&input.label, input.placeholder.as_deref())?,
            );
        }
        if let Some(value) = raw_values.get(&input.id) {
            split
                .deployment_values
                .insert(input.id.clone(), stack_input_json_value(input, value)?);
        }
    }
    Ok(split)
}

fn airgapped_or_group_inputs(
    args: &OnboardArgs,
    release_inputs: &ActiveReleaseStackInputs,
    selected_platforms: &[Platform],
) -> Result<AirgappedInputArgs> {
    if !args.airgapped {
        return Ok(AirgappedInputArgs {
            group_inputs: args.input_values.clone(),
            group_secret_inputs: args.secret_input_values.clone(),
            deployment_values: serde_json::Map::new(),
        });
    }
    split_airgapped_inputs(
        selected_platforms,
        &deployer_only_inputs_for_platforms(release_inputs, selected_platforms),
        &args.input_values,
        &args.secret_input_values,
        args.json,
    )
}

/// The value as the manager's `/v1/initialize` takes it: plain JSON, the same
/// shape a Helm install's `inputValues` carries.
fn stack_input_json_value(input: &StackInputDefinition, value: &str) -> Result<serde_json::Value> {
    serde_json::to_value(parse_stack_input_value(input, value)?)
        .into_alien_error()
        .context(ErrorData::ValidationError {
            field: input.id.clone(),
            message: format!("{} could not be encoded", input.label),
        })
}

fn collect_stack_input_values(
    inputs: &[StackInputDefinition],
    input_values: &[String],
    secret_input_values: &[String],
    selected_platforms: &[Platform],
    json: bool,
) -> Result<alien_platform_api::types::StackInputValuesRequest> {
    use alien_platform_api::types;

    let mut raw_values = HashMap::<String, String>::new();
    for input in input_values {
        let (id, value) = parse_stack_input_arg(input, "--input")?;
        raw_values.insert(id, value);
    }
    for input in secret_input_values {
        let (id, value) = parse_stack_input_arg(input, "--secret-input")?;
        raw_values.insert(id, value);
    }

    for id in raw_values.keys() {
        let Some(input) = inputs.iter().find(|input| {
            input.id == *id && input.provided_by.contains(&StackInputProvider::Developer)
        }) else {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "input".to_string(),
                message: format!("Unknown or unavailable developer stack input '{id}'."),
            }));
        };
        if let Some(input_platforms) = &input.platforms {
            if let Some(unavailable_platform) = selected_platforms
                .iter()
                .find(|platform| !input_platforms.contains(platform))
            {
                return Err(AlienError::new(ErrorData::ValidationError {
                    field: "input".to_string(),
                    message: format!(
                        "Developer stack input '{}' is not available for platform '{}'. Create a separate deployment link or narrow this link with --platforms {}.",
                        id,
                        unavailable_platform.as_str(),
                        input_platforms
                            .iter()
                            .map(|platform| platform.as_str())
                            .collect::<Vec<_>>()
                            .join(",")
                    ),
                }));
            }
        }
    }

    // Alien generates a value for generated inputs when none is passed. A
    // secret the deployer may also provide is optional here: without a
    // developer value, the deployer writes it into their own secret store.
    let mut ordered: Vec<_> = inputs
        .iter()
        .filter(|input| input.provided_by.contains(&StackInputProvider::Developer))
        .collect();
    ordered.sort_by_key(|input| input.when.is_some());
    for input in &ordered {
        if !input.required
            || input.default.is_some()
            || input.is_generated()
            || is_deployer_secret_input(input)
            || !raw_input_applies(input, inputs, &raw_values, selected_platforms)
        {
            continue;
        }
        if !raw_values.contains_key(&input.id) {
            if json || !can_prompt() {
                return Err(AlienError::new(ErrorData::ValidationError {
                    field: "input".to_string(),
                    message: format!(
                        "Missing developer input: {}. Pass {} {}=...{}",
                        input.label,
                        if matches!(input.kind, StackInputKind::Secret) {
                            "--secret-input"
                        } else {
                            "--input"
                        },
                        input.id,
                        narrowing_hint(input, selected_platforms)
                    ),
                }));
            }
            let value = prompt_text(&input.label, input.placeholder.as_deref())?;
            raw_values.insert(input.id.clone(), value);
        }
    }

    let mut values = HashMap::<String, types::StackInputValueRequest>::new();
    for input in ordered {
        if !raw_input_applies(input, inputs, &raw_values, selected_platforms) {
            continue;
        }
        let Some(value) = raw_values.get(&input.id) else {
            continue;
        };
        values.insert(input.id.clone(), parse_stack_input_value(input, value)?);
    }

    Ok(types::StackInputValuesRequest(values))
}

fn raw_input_applies(
    input: &StackInputDefinition,
    inputs: &[StackInputDefinition],
    raw_values: &HashMap<String, String>,
    platforms: &[Platform],
) -> bool {
    let values = raw_values
        .iter()
        .map(|(id, value)| (id.clone(), serde_json::Value::String(value.clone())))
        .collect();
    platforms
        .iter()
        .any(|platform| input.applies(inputs, &values, *platform))
}

fn narrowing_hint(input: &StackInputDefinition, selected_platforms: &[Platform]) -> String {
    let Some(input_platforms) = &input.platforms else {
        return ".".to_string();
    };
    let alternatives = selected_platforms
        .iter()
        .filter(|platform| !input_platforms.contains(platform))
        .map(|platform| platform.as_str())
        .collect::<Vec<_>>();
    if alternatives.is_empty() {
        ".".to_string()
    } else {
        format!(
            ", or narrow the link with --platforms {}.",
            alternatives.join(",")
        )
    }
}

fn parse_stack_input_arg(input: &str, flag: &str) -> Result<(String, String)> {
    let Some((id, value)) = input.split_once('=') else {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: flag.trim_start_matches("--").to_string(),
            message: format!("Invalid {flag} format: '{input}'. Use id=value"),
        }));
    };
    if id.trim().is_empty() {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: flag.trim_start_matches("--").to_string(),
            message: format!("Invalid {flag} format: input id is required"),
        }));
    }
    Ok((id.trim().to_string(), value.to_string()))
}

fn parse_stack_input_value(
    input: &StackInputDefinition,
    value: &str,
) -> Result<alien_platform_api::types::StackInputValueRequest> {
    use alien_platform_api::types;

    match input.kind {
        StackInputKind::String | StackInputKind::Secret | StackInputKind::Enum => {
            validate_string_stack_input(input, value)?;
            Ok(types::StackInputValueRequest::Variant0(value.to_string()))
        }
        StackInputKind::Number => {
            let number = value.parse::<f64>().map_err(|_| {
                AlienError::new(ErrorData::ValidationError {
                    field: input.id.clone(),
                    message: format!("{} must be a number.", input.label),
                })
            })?;
            Ok(types::StackInputValueRequest::Variant1(number))
        }
        StackInputKind::Integer => {
            let number = value.parse::<i64>().map_err(|_| {
                AlienError::new(ErrorData::ValidationError {
                    field: input.id.clone(),
                    message: format!("{} must be a whole number.", input.label),
                })
            })?;
            Ok(types::StackInputValueRequest::Variant1(number as f64))
        }
        StackInputKind::Boolean => {
            let parsed = value.parse::<bool>().map_err(|_| {
                AlienError::new(ErrorData::ValidationError {
                    field: input.id.clone(),
                    message: format!("{} must be true or false.", input.label),
                })
            })?;
            Ok(types::StackInputValueRequest::Variant2(parsed))
        }
        StackInputKind::StringList => {
            let values = value
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            Ok(types::StackInputValueRequest::Variant3(values))
        }
    }
}

fn validate_string_stack_input(input: &StackInputDefinition, value: &str) -> Result<()> {
    if let Some(validation) = &input.validation {
        if let Some(values) = &validation.values {
            if !values.iter().any(|candidate| candidate == value) {
                return Err(AlienError::new(ErrorData::ValidationError {
                    field: input.id.clone(),
                    message: format!("{} must be one of: {}.", input.label, values.join(", ")),
                }));
            }
        }
        if let Some(min) = validation.min_length {
            if value.len() < min as usize {
                return Err(AlienError::new(ErrorData::ValidationError {
                    field: input.id.clone(),
                    message: format!("{} is too short.", input.label),
                }));
            }
        }
        if let Some(max) = validation.max_length {
            if value.len() > max as usize {
                return Err(AlienError::new(ErrorData::ValidationError {
                    field: input.id.clone(),
                    message: format!("{} is too long.", input.label),
                }));
            }
        }
    }
    Ok(())
}

fn print_required_developer_inputs(inputs: &[StackInputDefinition]) {
    let required = inputs
        .iter()
        .filter(|input| {
            input.when.is_none() && input.provided_by.contains(&StackInputProvider::Developer)
        })
        .filter(|input| input.required && !input.is_generated() && !is_deployer_secret_input(input))
        .collect::<Vec<_>>();
    if required.is_empty() {
        return;
    }

    println!("{}", dim_label("Required developer inputs"));
    for input in required {
        let kind = if matches!(input.kind, StackInputKind::Secret) {
            "secret"
        } else {
            "plain"
        };
        println!("  {}  required  {}", input.label, kind);
    }
    println!();
}

/// The answers of a setup link that go to the manager that will deploy it, not
/// to the platform: every environment variable and every secret input.
#[cfg(feature = "platform")]
struct HeldValuesPlan {
    writes: Vec<super::value_access::ValueWrite>,
    /// Targets of environment variables; the manager stores the value, not where it goes.
    targets: HashMap<String, Vec<String>>,
    /// Secret input ids, which leave the request's `inputValues`.
    secret_input_ids: Vec<String>,
}

/// What a link holds in its manager, or `None` when it carries no secret (plain
/// variables and plain inputs stay with the platform, as before).
#[cfg(feature = "platform")]
fn held_values_plan(
    variables: &[super::CliEnvVar],
    developer_inputs: &[StackInputDefinition],
    stack_input_values: &alien_platform_api::types::StackInputValuesRequest,
) -> Result<Option<HeldValuesPlan>> {
    use alien_manager_api::types::ValueKind;

    let secret_input_ids: Vec<String> = developer_inputs
        .iter()
        .filter(|input| matches!(input.kind, StackInputKind::Secret))
        .filter(|input| stack_input_values.0.contains_key(&input.id))
        .map(|input| input.id.clone())
        .collect();
    if !variables.iter().any(|variable| variable.is_secret) && secret_input_ids.is_empty() {
        return Ok(None);
    }
    let mut plan = HeldValuesPlan {
        writes: Vec::new(),
        targets: HashMap::new(),
        secret_input_ids,
    };
    for variable in variables {
        let slot = format!("env:{}", variable.name);
        if let Some(targets) = &variable.target_resources {
            plan.targets.insert(slot.clone(), targets.clone());
        }
        plan.writes.push(super::value_access::ValueWrite {
            slot,
            kind: if variable.is_secret {
                ValueKind::Secret
            } else {
                ValueKind::Plain
            },
            value: variable.value.clone(),
        });
    }
    for id in &plan.secret_input_ids {
        let value = serde_json::to_string(&stack_input_values.0[id])
            .into_alien_error()
            .context(ErrorData::JsonError {
                operation: "serialize".to_string(),
                reason: "stack input value".to_string(),
            })?;
        plan.writes.push(super::value_access::ValueWrite {
            slot: format!("input:{id}"),
            kind: ValueKind::Secret,
            value,
        });
    }
    Ok(Some(plan))
}

/// Creates the link in the order the platform asks for when the manager holds
/// its values: reserve the group, reserve the link and write the answers to the
/// manager, then activate the link with what the manager reported. The platform
/// never receives a value. `None` means the platform or its manager does not
/// store setup values, and the caller creates the link the older way.
#[cfg(feature = "platform")]
async fn create_setup_link_with_held_values(
    client: &alien_platform_api::Client,
    workspace: &str,
    request: &alien_platform_api::types::CreateSetupLinkRequest,
    plan: &HeldValuesPlan,
    platforms: &[Platform],
) -> Result<Option<alien_platform_api::types::CreateSetupLinkResponse>> {
    use super::value_access::platform_json;
    use serde_json::{json, Value};

    let mut body =
        serde_json::to_value(request)
            .into_alien_error()
            .context(ErrorData::JsonError {
                operation: "serialize".to_string(),
                reason: "setup link request".to_string(),
            })?;
    let object = body.as_object_mut().ok_or_else(|| {
        AlienError::new(ErrorData::ValidationError {
            field: "request".to_string(),
            message: "the setup link request is not an object".to_string(),
        })
    })?;
    let group_request = json!({
        "externalId": object.get("externalId"),
        "name": object.get("name"),
        "project": object.get("project"),
        "maxDeployments": object.get("maxDeployments"),
    });
    // The group is reserved before the link: a link belongs to one. A retry finds the same group.
    let group = platform_json(
        client,
        reqwest::Method::PUT,
        "/v1/deployment-groups/by-external-id",
        workspace,
        Some(&group_request),
        "Failed to prepare the customer environment",
    )
    .await?;
    let group_id = group
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            AlienError::new(ErrorData::ApiRequestFailed {
                message: "the customer environment answer has no id".to_string(),
                url: None,
            })
        })?
        .to_string();

    let platform_names: Vec<String> = platforms
        .iter()
        .map(|platform| platform.as_str().to_string())
        .collect();
    let Some(pending) = super::value_access::store_setup_link_values(
        client,
        workspace,
        &group_id,
        &plan.writes,
        &plan.targets,
        &platform_names,
        None,
    )
    .await?
    else {
        return Ok(None);
    };

    for key in [
        "externalId",
        "name",
        "project",
        "maxDeployments",
        "recoveryDeploymentGroupId",
    ] {
        object.remove(key);
    }
    // Plain answers stay with the platform (it reads them); secrets are only in the manager.
    if let Some(Value::Object(inputs)) = object.get_mut("inputValues") {
        for id in &plan.secret_input_ids {
            inputs.remove(id);
        }
    }
    // Environment variables are in the manager too; the activation refuses them in the body.
    if let Some(Value::Object(config)) = object.get_mut("deploymentSetupConfig") {
        config.insert("environmentVariables".to_string(), json!([]));
    }
    object.insert("valueSlots".to_string(), Value::Array(pending.value_slots));
    let activated = platform_json(
        client,
        reqwest::Method::POST,
        &format!(
            "/v1/deployment-groups/{group_id}/tokens/{}/activate",
            pending.link_id
        ),
        workspace,
        Some(&body),
        "Failed to activate the customer setup link",
    )
    .await?;
    let mut answer = activated;
    answer["deploymentGroup"] = group;
    serde_json::from_value(answer)
        .map(Some)
        .into_alien_error()
        .context(ErrorData::JsonError {
            operation: "parse".to_string(),
            reason: "the activated setup link".to_string(),
        })
}

#[cfg(feature = "platform")]
fn platform_setup_environment_variables(
    variables: &[super::CliEnvVar],
) -> Result<Vec<alien_platform_api::types::EnvironmentVariableConfig>> {
    use alien_platform_api::types;

    variables
        .iter()
        .map(|variable| {
            let target_resources = variable
                .target_resources
                .as_ref()
                .map(|targets| {
                    targets
                        .iter()
                        .map(|target| {
                            types::EnvironmentVariableConfigTargetResourcesItem::try_from(
                                target.clone(),
                            )
                            .into_alien_error()
                            .context(ErrorData::ValidationError {
                                field: if variable.is_secret {
                                    "secret".to_string()
                                } else {
                                    "env".to_string()
                                },
                                message: format!(
                                    "Invalid target resource pattern in {}: '{}'. Must match pattern ^[a-zA-Z0-9_-]+(\\*)?$",
                                    if variable.is_secret { "--secret" } else { "--env" },
                                    target
                                ),
                            })
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?;

            Ok(types::EnvironmentVariableConfig {
                name: types::EnvironmentVariableConfigName::try_from(variable.name.clone())
                    .into_alien_error()
                    .context(ErrorData::ValidationError {
                        field: if variable.is_secret {
                            "secret".to_string()
                        } else {
                            "env".to_string()
                        },
                        message: format!(
                            "Invalid variable name in {}: '{}'. Must match pattern ^[A-Z_][A-Z0-9_]*$",
                            if variable.is_secret { "--secret" } else { "--env" },
                            variable.name
                        ),
                    })?,
                value: types::EnvironmentVariableConfigValue::try_from(variable.value.clone())
                    .into_alien_error()
                    .context(ErrorData::ValidationError {
                        field: if variable.is_secret {
                            "secret".to_string()
                        } else {
                            "env".to_string()
                        },
                        message: format!(
                            "Invalid variable value for {} '{}'. Must not exceed 10000 characters",
                            if variable.is_secret { "--secret" } else { "--env" },
                            variable.name
                        ),
                    })?,
                type_: if variable.is_secret {
                    types::EnvironmentVariableType::Secret
                } else {
                    types::EnvironmentVariableType::Plain
                },
                target_resources,
            })
        })
        .collect()
}

/// Self-hosted and local managers: create the deployment group on the
/// manager and print the setup command for each selected platform.
async fn onboard_standalone(args: OnboardArgs, ctx: ExecutionMode, name: String) -> Result<()> {
    if !args.allowed.is_empty() || args.return_url.is_some() || args.refresh_url.is_some() {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: "--allow, --return-url and --refresh-url require a platform setup link. Run `alien login` and link a project first.".to_string(),
        }));
    }
    use alien_manager_api::types::{
        CreateDeploymentGroupRequest, EnvironmentVariable, EnvironmentVariableType,
    };
    use alien_manager_api::SdkResultExt;

    let (project_id, _project_link) = ctx.resolve_project(None, !args.json).await?;
    let mgr = ctx.resolve_manager(&project_id, "local").await?;

    // Developer inputs come from the latest release, like a setup link.
    let latest = mgr
        .client
        .get_latest_release()
        .send()
        .await
        .into_sdk_error()
        .await
        .context(ErrorData::ApiRequestFailed {
            message: "Failed to fetch the latest release. Run `alien release` first.".to_string(),
            url: None,
        })?;
    let stack_by_platform = serde_json::to_value(&latest.stack)
        .into_alien_error()
        .context(ErrorData::JsonError {
            operation: "serialize".to_string(),
            reason: "release stacks".to_string(),
        })?;
    let stack_values: Vec<(Platform, Option<&serde_json::Value>)> = [
        Platform::Aws,
        Platform::Gcp,
        Platform::Azure,
        Platform::Kubernetes,
        Platform::Machines,
        Platform::Local,
    ]
    .into_iter()
    .map(|platform| {
        let value = stack_by_platform
            .get(platform.as_str())
            .filter(|value| !value.is_null());
        (platform, value)
    })
    .collect();
    let release_inputs = active_release_stack_inputs_from_values(&stack_values)?;
    let selected_platforms = select_onboard_platforms(
        &args.platforms,
        &release_inputs.supported_platforms,
        args.json,
    )?;
    let developer_inputs = developer_inputs_for_platforms(&release_inputs, &selected_platforms);
    let input_args = airgapped_or_group_inputs(&args, &release_inputs, &selected_platforms)?;
    let input_values = collect_stack_input_values(
        &developer_inputs,
        &input_args.group_inputs,
        &input_args.group_secret_inputs,
        &selected_platforms,
        args.json,
    )?;
    let environment_variables =
        crate::parse_env_and_secret_vars(&args.env_vars, &args.secret_vars)?
            .into_iter()
            .map(|variable| EnvironmentVariable {
                name: variable.name,
                value: variable.value,
                type_: if variable.is_secret {
                    EnvironmentVariableType::Secret
                } else {
                    EnvironmentVariableType::Plain
                },
                target_resources: variable.target_resources,
            })
            .collect::<Vec<_>>();
    let manager = fetch_manager_info(&mgr).await?;

    if !args.json {
        let platforms_label = selected_platforms
            .iter()
            .map(|platform| platform.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "{}",
            contextual_heading("Onboarding", &name, &[("platforms", &platforms_label)])
        );
        print_required_developer_inputs(&developer_inputs);
    }
    let steps = if args.json {
        None
    } else {
        let steps = FixedSteps::new(&["Create deployment group", "Generate deployment token"]);
        steps.activate(0, Some(name.clone()));
        Some(steps)
    };

    let deployment_group_name = customer_environment_name(&name);
    let input_values = match serde_json::to_value(&input_values)
        .into_alien_error()
        .context(ErrorData::JsonError {
            operation: "serialize".to_string(),
            reason: "stack input values".to_string(),
        })? {
        serde_json::Value::Object(values) => values,
        other => {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "input".to_string(),
                message: format!("stack input values must be an object, got {other}"),
            }))
        }
    };
    let response = mgr
        .client
        .create_deployment_group()
        .body(CreateDeploymentGroupRequest {
            name: deployment_group_name.clone(),
            max_deployments: Some(args.max_deployments as i64),
            input_values,
            environment_variables,
        })
        .send()
        .await
        .into_sdk_error()
        .await
        .context(ErrorData::ApiRequestFailed {
            message: "Failed to create deployment group".to_string(),
            url: None,
        })?;
    let deployment_group_id = response.id.clone();

    if let Some(steps) = &steps {
        steps.complete(0, Some(deployment_group_id.clone()));
        steps.activate(1, Some("Creating deployment token".to_string()));
    }

    let token = mgr
        .client
        .create_deployment_group_token()
        .id(&deployment_group_id)
        .send()
        .await
        .into_sdk_error()
        .await
        .context(ErrorData::ApiRequestFailed {
            message: "Failed to create deployment group token".to_string(),
            url: None,
        })?
        .token
        .clone();

    if args.airgapped {
        let signing_key = manager.bundle_signing_key.clone().ok_or_else(|| {
            AlienError::new(ErrorData::ConfigurationError {
                message: "This manager doesn't sign air-gapped bundles".to_string(),
            })
        })?;
        return register_airgapped(
            &args,
            &mgr.manager_url,
            &manager.url,
            &name,
            &deployment_group_name,
            &token,
            &signing_key,
            None,
            input_args.deployment_values,
        )
        .await;
    }

    let kubernetes_stack = stack_values
        .iter()
        .find(|(platform, _)| *platform == Platform::Kubernetes)
        .and_then(|(_, value)| *value)
        .filter(|_| selected_platforms.contains(&Platform::Kubernetes))
        .map(|value| serde_json::from_value::<Stack>(value.clone()))
        .transpose()
        .into_alien_error()
        .context(ErrorData::JsonError {
            operation: "parse".to_string(),
            reason: "release Kubernetes stack".to_string(),
        })?;
    let helm = kubernetes_stack
        .as_ref()
        .filter(|_| manager.capabilities.charts)
        .map(|stack| {
            HelmInstall::new(
                stack,
                &manager.url,
                &manager.registry_host,
                &deployment_group_name,
            )
        });
    let cli_platforms: Vec<&str> = selected_platforms
        .iter()
        .filter(|platform| **platform != Platform::Kubernetes || helm.is_none())
        .map(|platform| platform.as_str())
        .collect();

    if args.json {
        print_json(&serde_json::json!({
            "deploymentGroupId": deployment_group_id,
            "name": name,
            "token": token,
            "maxDeployments": args.max_deployments,
            "managerUrl": manager.url,
            "platforms": selected_platforms.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
            "helm": helm.as_ref().map(|helm| serde_json::json!({
                "chart": helm.chart,
                "release": helm.release,
                "namespace": helm.release,
                "command": helm.command(),
                "values": helm.values_example(),
            })),
        }))?;
        return Ok(());
    }

    if let Some(steps) = &steps {
        steps.complete(1, Some("Deployment token ready".to_string()));
    }
    drop(steps);

    println!("{}", success_line("Ready to deploy."));
    println!("{} {}", dim_label("Customer"), name);
    println!("{} {}", dim_label("Token"), accent(&token));

    if let Some(helm) = &helm {
        if helm.needs_https() {
            println!();
            println!(
                "{} {} is served over plain HTTP. Helm and Kubernetes nodes pull charts and images over HTTPS, so put the manager behind TLS before a customer installs.",
                dim_label("Warning"),
                manager.url
            );
        }
        println!();
        println!("{}", dim_label("Send to the customer's Kubernetes admin:"));
        println!();
        for line in helm.command().lines() {
            println!("  {line}");
        }
        println!();
        println!(
            "{}",
            dim_label("values.yaml connects the environment's own infrastructure:")
        );
        println!();
        for line in helm.values_example().lines() {
            println!("  {line}");
        }
    }
    if !cli_platforms.is_empty() {
        println!();
        println!("{}", dim_label("Send to the customer's cloud admin:"));
        println!("  curl -fsSL {}/install | sh -s -- deploy \\", manager.url);
        println!("    --token {} \\", token);
        println!("    --name <deployment-name> \\");
        println!("    --platform <{}> \\", cli_platforms.join("|"));
        println!("    --manager-url {}", manager.url);
    }
    println!();
    println!(
        "{} {}",
        dim_label("Next"),
        command("wait for customer setup, then run alien deployments ls")
    );

    Ok(())
}

/// Register the deployment for an environment that can't reach the manager,
/// the way its Operator would on first contact.
/// The manager the project's Kubernetes deployments use, and its bundle key,
/// as the new customer's setup token sees them.
#[cfg(feature = "platform")]
async fn airgapped_manager(
    platform_url: &str,
    group_token: &str,
) -> Result<(String, String, String)> {
    let failed =
        |message: String| AlienError::new(ErrorData::ApiRequestFailed { message, url: None });
    let get = |url: String| async move {
        let response = crate::http_client::client()?
            .get(&url)
            .bearer_auth(group_token)
            .send()
            .await
            .into_alien_error()
            .context(ErrorData::ApiRequestFailed {
                message: format!("GET {url}"),
                url: None,
            })?;
        let status = response.status();
        let body: serde_json::Value =
            response
                .json()
                .await
                .into_alien_error()
                .context(ErrorData::ApiRequestFailed {
                    message: format!("reading {url}"),
                    url: None,
                })?;
        if !status.is_success() {
            return Err(failed(format!(
                "{url} returned {status}: {}",
                body["message"].as_str().unwrap_or("no message")
            )));
        }
        Ok(body)
    };
    let info = get(format!(
        "{}/v1/deployment-info?platform=kubernetes",
        platform_url.trim_end_matches('/')
    ))
    .await?;
    let manager_url = info["installContext"]["targets"]["kubernetes"]["managerUrl"]
        .as_str()
        .ok_or_else(|| failed("The project has no manager for Kubernetes deployments".to_string()))?
        .trim_end_matches('/')
        .to_string();
    let manager = get(format!("{manager_url}/v1/manager")).await?;
    let signing_key = manager["bundleSigningKey"]
        .as_str()
        .ok_or_else(|| failed(format!("{manager_url} doesn't sign air-gapped bundles")))?
        .to_string();
    let cli_name = info["packages"]["cli"]["commandName"]
        .as_str()
        .ok_or_else(|| {
            failed("The project needs a branded deploy CLI for air-gapped delivery".to_string())
        })?
        .to_string();
    Ok((manager_url, signing_key, cli_name))
}

async fn register_airgapped(
    args: &OnboardArgs,
    manager_url: &str,
    public_manager_url: &str,
    name: &str,
    group_name: &str,
    group_token: &str,
    signing_key: &str,
    cli_name: Option<&str>,
    input_values: serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let response = crate::http_client::client()?
        .post(format!(
            "{}/v1/initialize",
            manager_url.trim_end_matches('/')
        ))
        .bearer_auth(group_token)
        // The site installs the project's Helm chart, so it registers as the
        // chart's Operator does: the `deployment` setup item, set up with Helm.
        // Without them the platform can't pick the setup or tell who owns the
        // cluster.
        .json(&serde_json::json!({
            "name": group_name,
            "platform": "kubernetes",
            "initialDesiredRelease": "active",
            "setupItem": "deployment",
            "setupMethod": "helm",
            "stackSettings": { "deploymentModel": "pull", "airgapped": true },
            "inputValues": input_values,
        }))
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ApiRequestFailed {
            message: "Failed to register the air-gapped deployment".to_string(),
            url: None,
        })?;
    if !response.status().is_success() {
        return Err(AlienError::new(ErrorData::ApiRequestFailed {
            message: format!(
                "Registering the air-gapped deployment failed ({}): {}",
                response.status(),
                response.text().await.unwrap_or_default()
            ),
            url: None,
        }));
    }
    let registered: serde_json::Value =
        response
            .json()
            .await
            .into_alien_error()
            .context(ErrorData::ApiRequestFailed {
                message: "Failed to read the registration".to_string(),
                url: None,
            })?;
    let deployment_id = registered["deploymentId"].as_str().unwrap_or_default();
    // The site's token: `alien-deploy sync` uses it to download updates and
    // send reports, and it can do nothing else.
    let site_token = registered["token"].as_str().ok_or_else(|| {
        AlienError::new(ErrorData::ApiRequestFailed {
            message: "The manager registered the deployment but returned no token".to_string(),
            url: None,
        })
    })?;
    let start = match cli_name {
        Some(name) => format!("{name} sync --token {site_token}"),
        None => format!("alien-deploy sync --token {site_token} --manager {public_manager_url}"),
    };
    if args.json {
        return print_json(&serde_json::json!({
            "name": name,
            "deploymentId": deployment_id,
            "reference": format!("{group_name}/{group_name}"),
            "airgapped": true,
            "token": site_token,
            "managerUrl": public_manager_url,
            "bundleSigningKey": signing_key,
            "command": start,
        }));
    }
    println!(
        "{}",
        success_line(&format!("Registered {name} for air-gapped updates."))
    );
    println!();
    println!("{}", dim_label(&format!("Send {name}'s admin:")));
    println!(
        "  {} {}   {}",
        dim_label("Token"),
        accent(site_token),
        dim_label("keep on the online machine only")
    );
    println!(
        "  {} {}   {}",
        dim_label("Key  "),
        accent(signing_key),
        dim_label("confirm it with them by phone or email")
    );
    println!("  {} {}", dim_label("Start"), command(&start));
    println!();
    println!(
        "{}",
        dim_label("They run `alien-deploy sync` on both sides of the gap. Every `alien release` reaches the site on its next sync.")
    );
    Ok(())
}

/// Manager identity as deployments see it (`GET /v1/manager`).
struct ManagerInfo {
    url: String,
    registry_host: String,
    capabilities: ManagerCapabilities,
    /// Public key air-gapped sites verify bundles with.
    bundle_signing_key: Option<String>,
}

struct ManagerCapabilities {
    charts: bool,
}

async fn fetch_manager_info(mgr: &crate::execution_context::ManagerContext) -> Result<ManagerInfo> {
    use alien_manager_api::SdkResultExt;

    let info = mgr
        .client
        .manager_info()
        .send()
        .await
        .into_sdk_error()
        .await
        .context(ErrorData::ApiRequestFailed {
            message: "Failed to read manager information".to_string(),
            url: None,
        })?;
    Ok(ManagerInfo {
        url: info.url.trim_end_matches('/').to_string(),
        registry_host: info.registry_host.clone(),
        capabilities: ManagerCapabilities {
            charts: info.capabilities.charts,
        },
        bundle_signing_key: info.bundle_signing_key.clone(),
    })
}

/// The Helm command a customer's Kubernetes admin runs once.
struct HelmInstall {
    chart: String,
    /// The manager is served over plain HTTP.
    plain_http: bool,
    release: String,
    customer: String,
    infrastructure: Vec<(String, String)>,
    /// A container of the stack has a public endpoint, so the install needs an
    /// exposure choice.
    public_endpoints: bool,
    /// The stack has a sandbox, so the install names the cluster's sandboxed RuntimeClass.
    sandbox: bool,
}

impl HelmInstall {
    fn new(stack: &Stack, manager_url: &str, registry_host: &str, customer: &str) -> Self {
        let infrastructure = stack
            .resources()
            .filter(|(_, entry)| {
                matches!(
                    entry.config.resource_type().as_ref(),
                    "storage"
                        | "kv"
                        | "queue"
                        | "vault"
                        | "postgres"
                        | "redis"
                        | "artifact-registry"
                        | "ai"
                )
            })
            .map(|(id, entry)| {
                (
                    id.clone(),
                    entry.config.resource_type().as_ref().to_string(),
                )
            })
            .collect();
        Self {
            chart: format!("oci://{registry_host}/charts/{}", stack.id()),
            plain_http: manager_url.starts_with("http://"),
            release: stack.id().to_string(),
            customer: customer.to_string(),
            infrastructure,
            public_endpoints: stack.resources().any(|(_, entry)| {
                entry
                    .config
                    .downcast_ref::<alien_core::Container>()
                    .is_some_and(|container| !container.public_endpoints.is_empty())
            }),
            sandbox: stack
                .resources()
                .any(|(_, entry)| entry.config.resource_type().as_ref() == "sandbox"),
        }
    }

    fn registry(&self) -> &str {
        self.chart
            .trim_start_matches("oci://")
            .split('/')
            .next()
            .unwrap_or_default()
    }

    /// Helm reaches plain-HTTP registries only on the local machine; anywhere
    /// else it (and every Kubernetes node) needs the manager behind HTTPS.
    fn needs_https(&self) -> bool {
        let host = self
            .registry()
            .rsplit_once(':')
            .map_or(self.registry(), |(host, _)| host);
        self.plain_http && !matches!(host, "localhost" | "127.0.0.1")
    }

    /// The commands for the customer's admin. The token is read once with
    /// `read -s` and piped into Helm, so it stays out of shell history and
    /// process arguments.
    fn command(&self) -> String {
        let (login_flags, install_flags) = if self.plain_http {
            (" --insecure", " --plain-http")
        } else {
            ("", "")
        };
        let values = if self.values_example().is_empty() {
            ""
        } else {
            " \\\n  --values values.yaml"
        };
        format!(
            "read -rs ALIEN_TOKEN  # paste {customer}'s token, then Enter\n\
             printf '%s' \"$ALIEN_TOKEN\" | helm registry login {registry}{login_flags} --username {customer} --password-stdin\n\n\
             printf 'management:\\n  token: %s\\n' \"$ALIEN_TOKEN\" | \\\n\
             helm install {release} {chart}{install_flags} \\\n  \
             --namespace {release} --create-namespace --timeout 15m \\\n  \
             --set management.name={customer}{values} \\\n  \
             --values -",
            registry = self.registry(),
            release = self.release,
            chart = self.chart,
            customer = self.customer,
        )
    }

    fn values_example(&self) -> String {
        let mut yaml = String::new();
        if self.sandbox {
            // Argo CD renders without cluster access, so the chart cannot pick the class from
            // the Kubernetes version there; naming it also keeps Helm and GitOps renders equal.
            yaml.push_str(
                "sandbox:\n  # The sandboxed RuntimeClass of this cluster: isolated-sandbox on EKS,\n  \
                 # gvisor on GKE, the cluster's Kata RuntimeClass on AKS or on-premises.\n  \
                 runtimeClassName: <runtime-class>\n",
            );
        }
        if self.public_endpoints {
            yaml.push_str(
                "stackSettings:\n  kubernetes:\n    exposure:\n      \
                 # disabled: no public routes. custom: your hostname and certificate.\n      \
                 # generated: an Alien hostname (needs a managed certificate mode).\n      \
                 mode: custom\n      domain: <app.example.com>\n      route:\n        \
                 routeApi: ingress\n        ingressClassName: <ingress-class>\n      \
                 certificate:\n        mode: tlsSecretRef\n        secretName: <tls-secret>\n",
            );
        }
        if self.infrastructure.is_empty() {
            return yaml;
        }
        yaml.push_str("infrastructure:\n");
        for (id, resource_type) in &self.infrastructure {
            match resource_type.as_str() {
                "storage" => yaml.push_str(&format!(
                    "  {id}:\n    type: storage\n    service: s3\n    bucketName: <bucket>\n    # S3-compatible stores (MinIO, Ceph, ...): endpoint and keys.\n    # Omit them to use the pod's AWS identity with Amazon S3.\n    endpoint: https://<s3-endpoint>\n    accessKeyId: <access-key-id>\n    secretAccessKey: <secret-access-key>\n"
                )),
                "kv" => yaml.push_str(&format!(
                    "  {id}:\n    type: kv\n    service: redis\n    connectionUrl: redis://<host>:6379\n"
                )),
                "postgres" => yaml.push_str(&format!(
                    "  # Your own database. To have the chart run one instead, remove this entry and set\n  # postgres.{id}.enabled: true (see the chart README).\n  {id}:\n    type: postgres\n    service: external\n    host: <host>\n    port: 5432\n    database: <database>\n    username: <user>\n    password:\n      secretRef:\n        name: <existing-secret>\n        key: password\n    sslMode: verify-full\n"
                )),
                other => yaml.push_str(&format!(
                    // The binding type is snake_case: `artifact-registry` is `artifact_registry`.
                    "  {id}:\n    type: {}\n    # See `helm show values` for this resource's fields.\n",
                    other.replace('-', "_")
                )),
            }
        }
        yaml
    }
}

/// Turn a customer-facing name into the stable internal Deployment Group name.
///
/// The CLI intentionally accepts friendly names such as `Acme Corp`. Platform
/// Deployment Group names are URL-safe identifiers, so exposing that storage
/// constraint in the command's primary argument would make onboarding needlessly
/// awkward. The explicit `--external-id` remains untouched.
fn customer_environment_name(display_name: &str) -> String {
    let mut name = display_name
        .trim()
        .to_ascii_lowercase()
        .chars()
        .fold(String::new(), |mut value, character| {
            if character.is_ascii_alphanumeric() {
                value.push(character);
            } else if !value.ends_with('-') {
                value.push('-');
            }
            value
        })
        .trim_matches('-')
        .chars()
        .take(100)
        .collect::<String>()
        .trim_end_matches('-')
        .to_string();

    if name.is_empty() {
        let digest = Sha256::digest(display_name.as_bytes());
        name = format!("customer-{}", hex::encode(&digest[..6]));
    } else if name.len() == 1 {
        name.push_str("-customer");
    } else if name.starts_with("dg-") || name.starts_with("dg_") {
        name = format!("customer-{name}");
        name.truncate(100);
        name = name.trim_end_matches('-').to_string();
    }

    name
}

#[cfg(all(test, feature = "platform"))]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_who_can_open_the_link_from_one_answer() {
        let entries = parse_allowed_answer(" Jane@Acme.com, @acme.com;ops@partner.io ")
            .expect("valid answer");
        let entries: Vec<&str> = entries.iter().map(|entry| entry.as_str()).collect();
        assert_eq!(entries, ["jane@acme.com", "@acme.com", "ops@partner.io"]);

        let refused = parse_allowed_answer("jane@acme.com bob@acme").unwrap_err();
        assert!(refused.starts_with("bob@acme: "), "{refused}");
        assert!(parse_allowed_answer("  ").is_err());
    }

    fn input(id: &str, kind: StackInputKind, required: bool) -> StackInputDefinition {
        StackInputDefinition {
            id: id.to_string(),
            kind,
            when: None,
            provided_by: vec![StackInputProvider::Developer],
            required,
            label: "Control plane API key".to_string(),
            description: "API key issued by the control plane.".to_string(),
            placeholder: None,
            default: None,
            platforms: None,
            validation: None,
            generate: None,
            env: vec![],
        }
    }

    fn deployer_input(id: &str, kind: StackInputKind, required: bool) -> StackInputDefinition {
        StackInputDefinition {
            when: None,
            provided_by: vec![StackInputProvider::Deployer],
            label: format!("Deployer {id}"),
            ..input(id, kind, required)
        }
    }

    #[test]
    fn airgapped_deployer_inputs_register_with_the_deployment_as_plain_json() {
        let deployer = [
            deployer_input("siteLabel", StackInputKind::String, true),
            deployer_input("replicas", StackInputKind::Integer, false),
        ];
        let split = split_airgapped_inputs(
            &[Platform::Aws],
            &deployer,
            &[
                "siteLabel=plant-7".to_string(),
                "replicas=3".to_string(),
                "apiKey=k".to_string(),
            ],
            &["token=t".to_string()],
            true,
        )
        .expect("split");

        // `/v1/initialize` validates these raw values; a tagged enum would fail it.
        assert_eq!(
            serde_json::Value::Object(split.deployment_values),
            json!({ "siteLabel": "plant-7", "replicas": 3.0 })
        );
        assert_eq!(split.group_inputs, vec!["apiKey=k".to_string()]);
        assert_eq!(split.group_secret_inputs, vec!["token=t".to_string()]);
    }

    #[test]
    fn airgapped_onboarding_requires_deployer_inputs_up_front() {
        let deployer = [deployer_input("siteLabel", StackInputKind::String, true)];
        let error = split_airgapped_inputs(&[Platform::Aws], &deployer, &[], &[], true)
            .expect_err("a required deployer input has no other place to be answered");
        assert!(
            error.message.contains("--input siteLabel="),
            "{}",
            error.message
        );
    }

    #[test]
    fn airgapped_onboarding_refuses_deployer_secret_values() {
        let deployer = [deployer_input("dbPassword", StackInputKind::Secret, true)];
        let error = split_airgapped_inputs(
            &[Platform::Aws],
            &deployer,
            &[],
            &["dbPassword=hunter2".to_string()],
            true,
        )
        .expect_err("deployer secrets never pass through Alien");
        assert!(
            error.message.contains("deployer secret"),
            "{}",
            error.message
        );
        // Without a value it is not required here: the site writes it into its own store.
        let split =
            split_airgapped_inputs(&[Platform::Aws], &deployer, &[], &[], true).expect("split");
        assert!(split.deployment_values.is_empty());
    }

    fn platform_input(
        id: &str,
        kind: StackInputKind,
        required: bool,
        platforms: Vec<Platform>,
    ) -> StackInputDefinition {
        StackInputDefinition {
            platforms: Some(platforms),
            ..input(id, kind, required)
        }
    }

    #[test]
    fn helm_command_follows_the_manager_scheme() {
        let stack: Stack = serde_json::from_value(minimal_stack()).unwrap();

        let https = HelmInstall::new(&stack, "https://m.example.com", "m.example.com", "c1");
        let command = https.command();
        assert!(!https.needs_https());
        assert!(
            command.contains("helm registry login m.example.com --username c1 --password-stdin")
        );
        assert!(
            command.contains("helm install test-stack oci://m.example.com/charts/test-stack \\")
        );
        assert!(command.contains("--set management.name=c1"));
        // The setup check hook may take several minutes on slow nodes; Helm's default is 5.
        assert!(command.contains("--timeout 15m"));
        assert!(command.ends_with("--values -"));
        assert!(!command.contains("--plain-http"));
        assert!(
            !command.contains("ax_dg_"),
            "the token must not appear in the commands"
        );

        let local = HelmInstall::new(&stack, "http://localhost:5050", "localhost:5050", "c1");
        let command = local.command();
        assert!(!local.needs_https());
        assert!(command.contains("helm registry login localhost:5050 --insecure --username c1"));
        assert!(command.contains("oci://localhost:5050/charts/test-stack --plain-http \\"));

        let remote = HelmInstall::new(&stack, "http://m.example.com", "m.example.com", "c1");
        assert!(remote.needs_https());
    }

    #[test]
    fn helm_command_runs_in_a_shell() {
        // The generated commands must install with the token from stdin.
        let stack: Stack = serde_json::from_value(minimal_stack()).unwrap();
        let command =
            HelmInstall::new(&stack, "https://m.example.com", "m.example.com", "c1").command();
        let install = command
            .split("\n\n")
            .nth(1)
            .expect("login and install are separate paragraphs");
        let values = install
            .split(" | ")
            .next()
            .expect("the install reads values from printf");
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("ALIEN_TOKEN=ax_dg_secret; {values}"))
            .output()
            .expect("sh runs");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "management:\n  token: ax_dg_secret\n"
        );
    }

    #[test]
    fn helm_values_example_covers_exposure_and_every_binding() {
        use alien_core::{
            Container, ContainerCode, ExposeProtocol, Postgres, PublicEndpoint, Redis,
            ResourceLifecycle, ResourceSpec, Storage,
        };
        let stack = Stack::new("coding-agent".to_string())
            .add(
                Container::new("api".to_string())
                    .cluster("compute".to_string())
                    .code(ContainerCode::Image {
                        image: "api:latest".to_string(),
                    })
                    .cpu(ResourceSpec {
                        min: "1".to_string(),
                        desired: "1".to_string(),
                    })
                    .memory(ResourceSpec {
                        min: "1Gi".to_string(),
                        desired: "1Gi".to_string(),
                    })
                    .port(8080)
                    .public_endpoint(PublicEndpoint {
                        name: "public".to_string(),
                        port: 8080,
                        protocol: ExposeProtocol::Http,
                        host_label: None,
                        wildcard_subdomains: false,
                    })
                    .permissions("default".to_string())
                    .build(),
                ResourceLifecycle::Live,
            )
            .add(
                Storage::new("data".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .add(
                Postgres::new("metadata".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .add(
                Redis::new("cache".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .add(
                alien_core::ArtifactRegistry::new("registry".to_string()).build(),
                ResourceLifecycle::Frozen,
            )
            .build();
        let install = HelmInstall::new(&stack, "https://m.example.com", "m.example.com", "c1");
        let values: serde_yaml::Value =
            serde_yaml::from_str(&install.values_example()).expect("the example is valid YAML");

        assert_eq!(
            values["stackSettings"]["kubernetes"]["exposure"]["mode"],
            "custom"
        );
        assert_eq!(values["infrastructure"]["data"]["type"], "storage");
        assert_eq!(values["infrastructure"]["metadata"]["type"], "postgres");
        assert_eq!(values["infrastructure"]["metadata"]["service"], "external");
        assert_eq!(values["infrastructure"]["cache"]["type"], "redis");
        // The binding type is snake_case.
        assert_eq!(
            values["infrastructure"]["registry"]["type"],
            "artifact_registry"
        );
        assert!(install.command().contains("--values values.yaml"));

        // A stack with no public endpoint and no bindings has nothing to fill in.
        let plain: Stack = serde_json::from_value(minimal_stack()).unwrap();
        let plain = HelmInstall::new(&plain, "https://m.example.com", "m.example.com", "c1");
        assert!(plain.values_example().is_empty());
        assert!(!plain.command().contains("--values values.yaml"));
    }

    fn minimal_stack() -> serde_json::Value {
        json!({
            "id": "test-stack",
            "resources": {},
            "inputs": []
        })
    }

    #[test]
    fn active_release_stack_inputs_include_machines_platform() {
        let machines_stack = minimal_stack();
        let stack_values = [(Platform::Machines, Some(&machines_stack))];

        let inputs = active_release_stack_inputs_from_values(&stack_values).unwrap();

        assert_eq!(inputs.supported_platforms, vec![Platform::Machines]);
    }

    #[test]
    fn select_onboard_platforms_accepts_machines_when_supported() {
        let requested = vec!["machines".to_string()];
        let supported = vec![Platform::Machines];

        let selected = select_onboard_platforms(&requested, &supported, true).unwrap();

        assert_eq!(selected, vec![Platform::Machines]);
    }

    #[test]
    fn setup_link_urls_accept_https_and_reject_unsafe_destinations() {
        let args = OnboardArgs::try_parse_from([
            "onboard",
            "acme",
            "--return-url",
            "https://example.com/complete",
            "--refresh-url",
            "https://example.com/refresh",
        ])
        .unwrap();
        assert_eq!(
            args.return_url.as_deref(),
            Some("https://example.com/complete")
        );
        assert_eq!(
            args.refresh_url.as_deref(),
            Some("https://example.com/refresh")
        );
        for flag in ["--return-url", "--refresh-url"] {
            for value in [
                "http://example.com",
                "javascript:alert(1)",
                "//example.com",
                "https://user:password@example.com",
                "",
            ] {
                assert!(OnboardArgs::try_parse_from(["onboard", "acme", flag, value]).is_err());
            }
            let boundary = format!("https://example.com/{}", "a".repeat(2028));
            assert!(OnboardArgs::try_parse_from(["onboard", "acme", flag, &boundary]).is_ok());
            assert!(OnboardArgs::try_parse_from([
                "onboard",
                "acme",
                flag,
                &format!("{boundary}a")
            ])
            .is_err());
            assert!(OnboardArgs::try_parse_from([
                "onboard",
                "acme",
                flag,
                "https://example.com",
                "--airgapped"
            ])
            .is_err());
        }
    }

    #[test]
    fn allow_entry_errors_name_the_problem_without_the_pattern() {
        let long = format!("{}@acme.com", "a".repeat(246));
        assert_eq!(
            parse_allowed_entry(&long).unwrap_err(),
            "Enter an email address or domain of at most 254 characters"
        );
        assert_eq!(
            parse_allowed_entry("jane").unwrap_err(),
            "Enter an email address (jane@acme.com) or a domain (@acme.com)"
        );
    }

    #[test]
    fn allow_is_repeatable_lowercased_and_refuses_anything_but_emails_and_domains() {
        let args = OnboardArgs::try_parse_from([
            "onboard",
            "acme",
            "--allow",
            "Jane@Acme.com",
            "--allow",
            "@Example.co.uk",
        ])
        .unwrap();
        assert_eq!(
            args.allowed
                .iter()
                .map(|entry| entry.as_str())
                .collect::<Vec<_>>(),
            ["jane@acme.com", "@example.co.uk"]
        );
        for value in [
            "",
            "acme.com",
            "jane@",
            "@acme",
            "@acme.c",
            "@-acme.com",
            "jane doe@acme.com",
            "jane,bob@acme.com",
            "jane@acme.com@acme.com",
        ] {
            assert!(
                OnboardArgs::try_parse_from(["onboard", "acme", "--allow", value]).is_err(),
                "{value:?} should be refused"
            );
        }
        let too_long = format!("{}@acme.com", "a".repeat(246));
        assert!(OnboardArgs::try_parse_from(["onboard", "acme", "--allow", &too_long]).is_err());
        assert!(OnboardArgs::try_parse_from([
            "onboard",
            "acme",
            "--allow",
            "@acme.com",
            "--airgapped"
        ])
        .is_err());
    }

    #[tokio::test]
    async fn standalone_rejects_setup_link_options_before_contacting_manager() {
        let manager = httpmock::MockServer::start_async().await;
        let requests = manager
            .mock_async(|_, then| {
                then.status(500);
            })
            .await;
        for (flag, value) in [
            ("--return-url", "https://example.com/complete"),
            ("--refresh-url", "https://example.com/complete"),
            ("--allow", "@acme.com"),
        ] {
            let args = OnboardArgs::try_parse_from(["onboard", "acme", flag, value]).unwrap();
            let error = onboard_standalone(
                args,
                ExecutionMode::Standalone {
                    server_url: manager.base_url(),
                    api_key: "test-key".to_string(),
                },
                "acme".to_string(),
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains("require a platform setup link"));
        }
        requests.assert_hits_async(0).await;
    }

    #[test]
    fn setup_link_url_length_matches_utf16_server_validation() {
        let boundary = format!("https://example.com/{}", "😀".repeat(1014));
        assert!(parse_setup_link_url(&boundary).is_ok());
        assert!(parse_setup_link_url(&format!("{boundary}a")).is_err());
    }

    #[test]
    fn setup_items_default_to_application_and_accept_composition() {
        let default = OnboardArgs::try_parse_from(["onboard", "customer"]).unwrap();
        assert_eq!(default.setup_items, vec![SetupItem::Application]);

        let composed = OnboardArgs::try_parse_from([
            "onboard",
            "customer",
            "--setup-items",
            "models,keys,storage,registry",
        ])
        .unwrap();
        assert_eq!(
            composed.setup_items,
            vec![
                SetupItem::Models,
                SetupItem::Keys,
                SetupItem::Storage,
                SetupItem::Registry,
            ]
        );
    }

    #[test]
    fn setup_item_names_are_stable_for_json_output() {
        assert_eq!(
            [
                SetupItem::Application,
                SetupItem::Models,
                SetupItem::Keys,
                SetupItem::Storage,
                SetupItem::Registry,
            ]
            .iter()
            .map(|item| item.cli_name())
            .collect::<Vec<_>>(),
            ["application", "models", "keys", "storage", "registry"]
        );
    }

    #[test]
    fn customer_names_become_safe_internal_environment_names() {
        assert_eq!(customer_environment_name("Acme Corp"), "acme-corp");
        assert_eq!(customer_environment_name("  A  "), "a-customer");
        assert_eq!(customer_environment_name("dg-admin"), "customer-dg-admin");
        assert_eq!(
            customer_environment_name("客户"),
            customer_environment_name("客户")
        );
        assert!(customer_environment_name("客户").starts_with("customer-"));
    }

    #[test]
    fn setup_portal_keeps_the_customer_facing_name() {
        let config = platform_onboard_deployment_setup_config(
            Vec::new(),
            &[Platform::Aws],
            None,
            "Acme Corp",
            true,
        )
        .expect("setup config should be valid");

        assert_eq!(
            config
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.0.get("customerName")),
            Some(&serde_json::Value::String("Acme Corp".to_string()))
        );
    }

    #[test]
    fn a_capability_only_link_allows_the_settings_its_package_registers() {
        use alien_platform_api::types::{
            DeploymentSetupStackSettingsPolicyAllowedHeartbeatsModesItem as Heartbeats,
            DeploymentSetupStackSettingsPolicyAllowedNetworkModesItem as Network,
            DeploymentSetupStackSettingsPolicyAllowedTelemetryModesItem as Telemetry,
            DeploymentSetupStackSettingsPolicyAllowedUpdatesModesItem as Updates,
        };

        let config = platform_onboard_deployment_setup_config(
            Vec::new(),
            &[Platform::Aws],
            None,
            "Acme Corp",
            false,
        )
        .expect("setup config should be valid");
        let stack = config
            .policy
            .and_then(|policy| policy.stack_settings)
            .expect("the link carries a stack-settings policy");

        // Allowing a mode the built-in capability package does not register lets the setup
        // request it, and that setup cannot complete.
        assert_eq!(stack.allowed_telemetry_modes, vec![Telemetry::Off]);
        assert_eq!(stack.allowed_network_modes, vec![Network::None]);
        assert_eq!(stack.allowed_updates_modes, vec![Updates::ApprovalRequired]);
        assert_eq!(stack.allowed_heartbeats_modes, vec![Heartbeats::On]);
    }

    #[test]
    fn setup_items_must_be_configured_for_the_project() {
        let err = validate_setup_items(&[SetupItem::Models, SetupItem::Keys], &[SetupItem::Models])
            .expect_err("an unavailable setup item must fail before link creation");

        assert!(err.to_string().contains("keys is not configured"));
    }

    #[test]
    fn parse_stack_input_arg_requires_id_value() {
        let parsed = parse_stack_input_arg("serviceToken=secret", "--secret-input")
            .expect("valid input should parse");
        assert_eq!(parsed, ("serviceToken".to_string(), "secret".to_string()));

        let err = parse_stack_input_arg("serviceToken", "--secret-input")
            .expect_err("missing equals should fail");
        assert!(err.to_string().contains("Invalid --secret-input format"));
    }

    #[test]
    fn off_platform_controller_is_not_prompted_for_a_false_condition() {
        let mut dependent = input("count", StackInputKind::Integer, true);
        dependent.when = Some(alien_core::StackInputCondition {
            input: "enabled".into(),
            equals: false,
        });
        let mut controller = input("enabled", StackInputKind::Boolean, true);
        controller.platforms = Some(vec![Platform::Gcp]);
        let values = collect_stack_input_values(
            &[dependent, controller],
            &["count=3".into()],
            &[],
            &[Platform::Aws],
            true,
        )
        .expect("an excluded controller must not be prompted");
        assert_eq!(values.0.len(), 1);
        assert!(values.0.contains_key("count"));
    }

    #[test]
    fn developer_conditions_ignore_inactive_invalid_values() {
        let mut dependent = input("count", StackInputKind::Integer, true);
        dependent.when = Some(alien_core::StackInputCondition {
            input: "enabled".into(),
            equals: true,
        });
        let mut toggle = input("enabled", StackInputKind::Boolean, true);
        toggle.default = Some(alien_core::StackInputDefaultValue::Boolean(false));
        let inputs = [dependent, toggle];
        let values = collect_stack_input_values(
            &inputs,
            &["count=invalid".into()],
            &[],
            &[Platform::Aws],
            true,
        )
        .unwrap();
        assert!(values.0.is_empty());
        let error = collect_stack_input_values(
            &inputs,
            &["enabled=true".into()],
            &[],
            &[Platform::Aws],
            true,
        )
        .unwrap_err();
        assert!(error.message.contains("count"));
    }

    #[test]
    fn collect_stack_input_values_rejects_missing_required_in_json_mode() {
        let err = collect_stack_input_values(
            &[input("serviceToken", StackInputKind::Secret, true)],
            &[],
            &[],
            &[Platform::Aws],
            true,
        )
        .expect_err("missing required input should fail");

        assert!(err.to_string().contains("Missing developer input"));
        assert!(err.to_string().contains("--secret-input serviceToken=..."));
    }

    #[test]
    fn generated_inputs_are_not_required_but_can_be_overridden() {
        let generated = StackInputDefinition {
            generate: Some(alien_core::StackInputGenerate { length: 64 }),
            ..input("signingKey", StackInputKind::Secret, true)
        };

        let values = collect_stack_input_values(
            std::slice::from_ref(&generated),
            &[],
            &[],
            &[Platform::Aws],
            true,
        )
        .expect("a generated input needs no value");
        assert!(values.is_empty(), "Alien generates the value later");

        let values = collect_stack_input_values(
            &[generated],
            &[],
            &["signingKey=0123456789abcdef0123".to_string()],
            &[Platform::Aws],
            true,
        )
        .expect("an explicit value overrides generation");
        assert_eq!(values.len(), 1);
    }

    #[test]
    fn collect_stack_input_values_parses_typed_values() {
        let values = collect_stack_input_values(
            &[
                input("region", StackInputKind::String, true),
                input("replicas", StackInputKind::Integer, true),
                input("enabled", StackInputKind::Boolean, true),
            ],
            &[
                "region=us-east-1".to_string(),
                "replicas=3".to_string(),
                "enabled=true".to_string(),
            ],
            &[],
            &[Platform::Aws],
            true,
        )
        .expect("typed values should parse");

        assert_eq!(values.len(), 3);
    }

    #[test]
    fn a_secret_the_deployer_may_provide_is_optional_for_the_developer() {
        let mut shared = input("apiKey", StackInputKind::Secret, true);
        shared.provided_by = vec![StackInputProvider::Developer, StackInputProvider::Deployer];

        let values =
            collect_stack_input_values(&[shared.clone()], &[], &[], &[Platform::Aws], true)
                .expect("the deployer writes it into their secret store instead");
        assert!(values.is_empty());

        // A developer value still takes today's path.
        let values = collect_stack_input_values(
            &[shared],
            &[],
            &["apiKey=developer-value".to_string()],
            &[Platform::Aws],
            true,
        )
        .expect("developer value");
        assert_eq!(values.len(), 1);
    }

    #[test]
    fn missing_platform_scoped_input_suggests_narrowing() {
        let err = collect_stack_input_values(
            &[platform_input(
                "localAccessToken",
                StackInputKind::Secret,
                true,
                vec![Platform::Local],
            )],
            &[],
            &[],
            &[Platform::Aws, Platform::Local],
            true,
        )
        .expect_err("missing required local input should fail");

        assert!(err
            .to_string()
            .contains("--secret-input localAccessToken=..."));
        assert!(err.to_string().contains("--platforms aws"));
    }

    #[test]
    fn provided_platform_scoped_input_rejects_mixed_platform_link() {
        let err = collect_stack_input_values(
            &[platform_input(
                "localAccessToken",
                StackInputKind::Secret,
                true,
                vec![Platform::Local],
            )],
            &[],
            &["localAccessToken=local-test-token".to_string()],
            &[Platform::Aws, Platform::Local],
            true,
        )
        .expect_err("local-only input should fail for mixed platform link");

        assert!(err.to_string().contains("not available for platform 'aws'"));
        assert!(err.to_string().contains("separate deployment link"));
        assert!(err.to_string().contains("--platforms local"));
    }

    #[cfg(feature = "platform")]
    mod held_setup_values {
        use super::*;
        use axum::extract::State;
        use axum::http::{Method, StatusCode, Uri};
        use axum::response::IntoResponse;
        use serde_json::Value;
        use std::sync::{Arc, Mutex};

        const CANARY: &str = "canary-8c41-not-a-real-secret";

        fn variable(name: &str, value: &str, is_secret: bool) -> crate::commands::CliEnvVar {
            crate::commands::CliEnvVar {
                name: name.to_string(),
                value: value.to_string(),
                is_secret,
                target_resources: is_secret.then(|| vec!["worker".to_string()]),
            }
        }

        fn secret_input(id: &str) -> StackInputDefinition {
            input(id, StackInputKind::Secret, false)
        }

        fn values(pairs: &[(&str, &str)]) -> alien_platform_api::types::StackInputValuesRequest {
            serde_json::from_value(json!(pairs
                .iter()
                .map(|(id, value)| (id.to_string(), json!(value)))
                .collect::<HashMap<_, _>>()))
            .expect("input values")
        }

        #[test]
        fn a_link_without_a_secret_keeps_everything_with_the_platform() {
            let plan = held_values_plan(&[variable("PLAIN", "x", false)], &[], &values(&[]))
                .expect("a plan");
            assert!(plan.is_none());
        }

        #[test]
        fn a_secret_moves_every_variable_and_secret_input_to_the_manager() {
            let plan = held_values_plan(
                &[
                    variable("PLAIN", "x", false),
                    variable("TOKEN", CANARY, true),
                ],
                &[secret_input("api_key")],
                &values(&[("api_key", CANARY)]),
            )
            .expect("a plan")
            .expect("held");
            let slots: Vec<_> = plan.writes.iter().map(|w| w.slot.as_str()).collect();
            assert_eq!(slots, ["env:PLAIN", "env:TOKEN", "input:api_key"]);
            assert_eq!(plan.secret_input_ids, ["api_key"]);
            assert_eq!(plan.targets["env:TOKEN"], ["worker"]);
            assert!(!plan.targets.contains_key("env:PLAIN"));
            assert!(!format!("{plan_writes:?}", plan_writes = plan.writes).contains(CANARY));
        }

        #[derive(Clone, Default)]
        struct Recorded {
            requests: Arc<Mutex<Vec<(String, String, String)>>>,
            pending_status: Arc<Mutex<Option<(u16, String)>>>,
            base: Arc<Mutex<String>>,
        }

        async fn handler(
            State(state): State<Recorded>,
            method: Method,
            uri: Uri,
            body: String,
        ) -> axum::response::Response {
            let path = uri.path().to_string();
            state
                .requests
                .lock()
                .unwrap()
                .push((method.to_string(), path.clone(), body.clone()));
            let group = json!({
                "id": "dg_r27ict8c7vcgsumpj90ackf7bnwt", "name": "acme", "externalId": "acme",
                "accessApprover": "customer", "maxDeployments": 100,
                "projectId": "prj_0c29fq4a2yjb7kx3smwdgxlcxd7f",
                "workspaceId": "ws_It13CUaGEhLLAB87simX07Xb", "createdAt": "2026-01-01T00:00:00Z",
            });
            if path.ends_with("/by-external-id") {
                return axum::Json(group).into_response();
            }
            if path.ends_with("/pending-tokens") {
                if let Some((status, text)) = state.pending_status.lock().unwrap().clone() {
                    return (StatusCode::from_u16(status).unwrap(), text).into_response();
                }
                return axum::Json(json!({
                    "managerUrl": state.base.lock().unwrap().clone(),
                    "token": "value-token", "scope": "link:slk_1",
                    "expiresAt": "2099-01-01T00:00:00Z", "linkId": "slk_1",
                    "pendingExpiresAt": "2099-01-01T00:00:00Z",
                }))
                .into_response();
            }
            if path.starts_with("/v1/values/") && method == Method::PUT {
                let request: Value = serde_json::from_str(&body).unwrap();
                let slots: Vec<Value> = request["values"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| json!({"slot": v["slot"], "kind": v["kind"], "digest": "d1g3st", "updatedAt": "2026-01-01T00:00:00Z"}))
                    .collect();
                return axum::Json(json!({ "slots": slots })).into_response();
            }
            if path.ends_with("/activate") {
                return axum::Json(json!({
                    "token": "ax_dgt_x", "deploymentLink": "https://link.example/x",
                    "expiresAt": "2099-01-01T00:00:00Z",
                }))
                .into_response();
            }
            (StatusCode::NOT_FOUND, "404 Not Found").into_response()
        }

        async fn start(state: Recorded) -> alien_platform_api::Client {
            let app = axum::Router::new()
                .fallback(axum::routing::any(handler))
                .with_state(state.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            *state.base.lock().unwrap() = url.clone();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            alien_platform_api::Client::new(&url)
        }

        fn request_for_test() -> alien_platform_api::types::CreateSetupLinkRequest {
            serde_json::from_value(json!({
                "project": "prj_0c29fq4a2yjb7kx3smwdgxlcxd7f",
                "externalId": "acme", "name": "acme", "maxDeployments": 100,
                "allowed": ["jane@acme.com"],
                "deploymentSetupConfig": {
                    "environmentVariables": [
                        {"name": "TOKEN", "value": CANARY, "type": "secret"}
                    ]
                },
                "inputValues": {
                    "api_key": CANARY,
                    "region": "eu"
                },
            }))
            .expect("a setup link request")
        }

        fn plan() -> HeldValuesPlan {
            held_values_plan(
                &[variable("TOKEN", CANARY, true)],
                &[secret_input("api_key")],
                &values(&[("api_key", CANARY), ("region", "eu")]),
            )
            .unwrap()
            .unwrap()
        }

        #[tokio::test]
        async fn the_platform_never_receives_a_secret_and_the_manager_holds_it_under_the_link() {
            let state = Recorded::default();
            let client = start(state.clone()).await;
            let response = create_setup_link_with_held_values(
                &client,
                "acme",
                &request_for_test(),
                &plan(),
                &[Platform::Aws],
            )
            .await
            .expect("created")
            .expect("held");
            assert_eq!(response.deployment_link, "https://link.example/x");

            let requests = state.requests.lock().unwrap().clone();
            for (method, path, body) in &requests {
                if path.starts_with("/v1/values/") {
                    continue;
                }
                assert!(
                    !body.contains(CANARY),
                    "{method} {path} carried the secret: {body}"
                );
            }
            let put = requests
                .iter()
                .find(|(m, p, _)| m == "PUT" && p.starts_with("/v1/values/"))
                .expect("the values went to the manager");
            assert_eq!(put.1, "/v1/values/link:slk_1");
            assert!(put.2.contains(CANARY));

            let pending: Value = serde_json::from_str(
                &requests
                    .iter()
                    .find(|(_, p, _)| p.ends_with("/pending-tokens"))
                    .unwrap()
                    .2,
            )
            .unwrap();
            assert_eq!(pending["slots"], json!(["env:TOKEN", "input:api_key"]));
            assert_eq!(pending["platforms"], json!(["aws"]));

            let activate: Value = serde_json::from_str(
                &requests
                    .iter()
                    .find(|(_, p, _)| p.ends_with("/activate"))
                    .unwrap()
                    .2,
            )
            .unwrap();
            assert_eq!(
                activate["deploymentSetupConfig"]["environmentVariables"],
                json!([])
            );
            assert!(activate["inputValues"].get("api_key").is_none());
            assert_eq!(activate["inputValues"]["region"], "eu");
            assert!(activate.get("name").is_none() && activate.get("externalId").is_none());
            let slots = activate["valueSlots"].as_array().unwrap();
            assert_eq!(slots.len(), 2);
            assert_eq!(slots[0]["slot"], "env:TOKEN");
            assert_eq!(slots[0]["targetResources"], json!(["worker"]));
            assert_eq!(slots[1]["digest"], "d1g3st");
        }

        #[tokio::test]
        async fn a_platform_without_the_pending_route_selects_the_older_path() {
            let state = Recorded::default();
            *state.pending_status.lock().unwrap() = Some((404, "404 Not Found".to_string()));
            let client = start(state.clone()).await;
            let response = create_setup_link_with_held_values(
                &client,
                "acme",
                &request_for_test(),
                &plan(),
                &[Platform::Aws],
            )
            .await
            .expect("no error");
            assert!(response.is_none());
            let requests = state.requests.lock().unwrap().clone();
            assert!(!requests.iter().any(|(_, p, _)| p.ends_with("/activate")));
            assert!(!requests
                .iter()
                .any(|(_, p, _)| p.starts_with("/v1/values/")));
        }

        #[tokio::test]
        async fn a_manager_without_setup_values_selects_the_older_path() {
            let state = Recorded::default();
            *state.pending_status.lock().unwrap() = Some((
                409,
                json!({"code": "SETUP_VALUES_NOT_SERVED_BY_MANAGER", "message": "no"}).to_string(),
            ));
            let client = start(state.clone()).await;
            let response = create_setup_link_with_held_values(
                &client,
                "acme",
                &request_for_test(),
                &plan(),
                &[Platform::Aws],
            )
            .await
            .expect("no error");
            assert!(response.is_none());
        }

        #[tokio::test]
        async fn any_other_refusal_never_falls_back_to_sending_the_secret_to_the_platform() {
            let state = Recorded::default();
            *state.pending_status.lock().unwrap() = Some((
                503,
                json!({"code": "VALUES_MANAGER_UNAVAILABLE", "message": "down"}).to_string(),
            ));
            let client = start(state.clone()).await;
            let result = create_setup_link_with_held_values(
                &client,
                "acme",
                &request_for_test(),
                &plan(),
                &[Platform::Aws],
            )
            .await;
            assert!(result.is_err());
        }
    }
}
